//! `remoteops-autopilot-server` 独立无头 CLI 入口。
//!
//! 支持 JSON 配置文件（兼容单 `model` 与多 `models` 模型池、支持 Markdown/目录/结构化背景库）
//! + CLI/环境变量覆盖，自动执行启动恢复，并支持 `Ctrl-C` 优雅退出。

use std::{collections::HashSet, path::PathBuf, sync::Arc, time::Duration};

use clap::Parser;
use remoteops_ai::{AiClient, AiClientConfig, AiProtocol};
use remoteops_application::{ControllerKind, RelayClient, RelayClientConfig};
use remoteops_autopilot_core::{
    AutopilotEngine, CircuitBreakerLimits, ContextProvider, ContextSourceId, ModelCapabilities,
    ModelDataScope, ModelProfileId, ModelProvider, Notifier, RemoteExecutor, SystemClock,
    TicketCatalog, TicketStore,
};
use remoteops_autopilot_notify::{
    DispatcherConfig, NotificationDispatcher, NotificationRegistry, OutboundSecurityPolicy,
    OutboxNotifier,
};
use remoteops_autopilot_remoteops::{
    AttachmentLoader, ModelPricing, RemoteOpsExecutor, RemoteOpsExecutorConfig,
    RemoteOpsModelProvider, RemoteOpsModelProviderConfig,
};
use remoteops_autopilot_server::{
    AppState, ContextRegistry, ContextSourceConfig, ContextSourceKind, DirectoryContextLimits,
    DirectoryContextProvider, DiskAttachmentStore, MarkdownContextProvider, ModelCatalogEntry,
    ModelServerConfig, NotificationsConfig, ResolvedModelPool, ServerConfig,
    StructuredContextProvider, WebAssets, build_router_with_web_assets,
};
use remoteops_autopilot_sqlite::SqliteTicketStore;
use remoteops_autopilot_worker::{
    AutopilotWorker, BlockingTicketStoreAdapter, UnavailableRemoteExecutor, WorkerConfig,
};
use remoteops_domain::{ControllerInstanceId, ControllerOwnerId};

/// `RemoteOps` Autopilot 无头服务端命令行参数。
#[derive(Debug, Parser)]
#[command(name = "remoteops-autopilot-server")]
#[command(about = "RemoteOps Autopilot HTTP/SSE 服务端（内置官方移动端 Web Demo）")]
struct CliArgs {
    /// JSON 配置文件路径（可选；未指定时须通过 CLI/环境变量提供必填项）。
    #[arg(long, env = "AUTOPILOT_CONFIG")]
    config: Option<PathBuf>,
    /// `SQLite` 数据库路径。
    #[arg(long, env = "AUTOPILOT_DB_PATH")]
    db_path: Option<PathBuf>,
    /// 受保护本地附件目录路径。
    #[arg(long, env = "AUTOPILOT_ATTACHMENTS_DIR")]
    attachments_dir: Option<PathBuf>,
    /// HTTP 监听地址（默认 `127.0.0.1:8787`）。
    #[arg(long, env = "AUTOPILOT_LISTEN_ADDR")]
    listen_addr: Option<String>,
    /// 显式允许监听非回环地址（默认禁止）。
    #[arg(long, env = "AUTOPILOT_ALLOW_NON_LOOPBACK")]
    allow_non_loopback: bool,
    /// 显式开启受控审批写能力（默认关闭，仅只读）。
    #[arg(long, env = "AUTOPILOT_ALLOW_CONTROLLED_WRITES")]
    allow_controlled_writes: bool,
    /// Bearer API Token（长度至少 16 字节）。
    #[arg(long, env = "AUTOPILOT_API_TOKEN")]
    api_token: Option<String>,
    /// 单模型兼容参数：模型 API 基础地址。
    #[arg(long, env = "AUTOPILOT_MODEL_BASE_URL")]
    model_base_url: Option<String>,
    /// 单模型兼容参数：模型名称。
    #[arg(long, env = "AUTOPILOT_MODEL_NAME")]
    model_name: Option<String>,
    /// 单模型兼容参数：模型 API Key。
    #[arg(long, env = "AUTOPILOT_MODEL_API_KEY")]
    model_api_key: Option<String>,
    /// 可选静态前端目录覆盖路径（开发调试用，默认内嵌单二进制静态资源）。
    #[arg(long, env = "AUTOPILOT_WEB_DIR")]
    web_dir: Option<PathBuf>,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    if let Err(err) = run().await {
        tracing::error!(error = %err, "remoteops-autopilot-server 启动或运行失败");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let cli = CliArgs::parse();
    let cfg = load_effective_config(cli)?;
    let (listen_addr, auth) = cfg
        .validate_security_defaults()
        .map_err(|err| err.to_string())?;
    let web_assets = match &cfg.web_dir {
        Some(dir) => WebAssets::from_dir(dir).map_err(|err| err.to_string())?,
        None => WebAssets::embedded(),
    };
    let model_pool = cfg.resolve_models().map_err(|err| err.to_string())?;

    let sqlite = Arc::new(
        SqliteTicketStore::open(&cfg.db_path).map_err(|err| format!("打开 SQLite 失败：{err}"))?,
    );
    let store_adapter = Arc::new(BlockingTicketStoreAdapter::new(Arc::clone(&sqlite)));
    let attachments = Arc::new(
        DiskAttachmentStore::open(&cfg.attachments_dir)
            .map_err(|err| format!("初始化附件目录失败：{err}"))?,
    );

    let (remote, relay_configured) = init_remote_executor(&cfg).await?;

    let clock: Arc<dyn remoteops_autopilot_core::Clock> = Arc::new(SystemClock);
    let (notification_registry, notifier, wake_notify, dispatcher_config) =
        init_notifications(&cfg.notifications, &sqlite, &clock);

    let engine = Arc::new(AutopilotEngine::new(
        Arc::clone(&store_adapter) as Arc<dyn TicketStore>,
        remote,
        Arc::clone(&clock),
        Some(notifier),
    ));

    let (registered_profiles, model_catalog) =
        register_model_pool(&engine, &model_pool, &attachments)?;
    let contexts = register_context_sources(&engine, &cfg.context_sources)?;

    let worker = AutopilotWorker::new(
        Arc::clone(&engine),
        Arc::clone(&store_adapter) as Arc<dyn TicketStore>,
        Arc::clone(&store_adapter) as Arc<dyn TicketCatalog>,
        WorkerConfig::default(),
    );
    let worker_handle = worker.handle();

    let recovery_report = worker
        .run_startup_recovery()
        .await
        .map_err(|err| format!("启动恢复失败：{err}"))?;
    tracing::info!(
        scanned = recovery_report.scanned_tickets,
        recovered = recovery_report.recovered_tickets,
        unknown_actions = recovery_report.recovered_unknown_actions,
        remote_sessions = recovery_report.recovered_remote_sessions,
        scheduled = recovery_report.scheduled_running_tickets,
        "启动恢复完成"
    );

    let worker_runtime = worker.spawn();
    let dispatcher_runtime = NotificationDispatcher::new(
        Arc::clone(&sqlite),
        Arc::clone(&notification_registry),
        Arc::clone(&clock),
        wake_notify,
        dispatcher_config,
    )
    .spawn();

    let app_state = AppState {
        engine,
        store: Arc::clone(&store_adapter) as Arc<dyn TicketStore>,
        catalog: Arc::clone(&store_adapter) as Arc<dyn TicketCatalog>,
        worker: worker_handle.clone(),
        attachments,
        contexts: Arc::new(contexts),
        clock,
        auth,
        default_model_profile_id: model_pool.default_profile_id,
        default_reasoning_effort: model_pool.default_reasoning_effort,
        registered_model_profiles: Arc::new(registered_profiles),
        model_catalog: Arc::new(model_catalog),
        server_global_rules: AppState::default_readonly_global_rules(),
        default_circuit_breaker_limits: CircuitBreakerLimits::new(20, 300_000, 10_000_000),
        relay_configured,
        allow_controlled_writes: cfg.allow_controlled_writes,
        notification_store: Some(sqlite),
        notification_registry,
    };

    let router = build_router_with_web_assets(app_state, web_assets);
    let listener = tokio::net::TcpListener::bind(listen_addr)
        .await
        .map_err(|err| format!("绑定监听地址 {listen_addr} 失败：{err}"))?;
    tracing::info!(%listen_addr, relay_configured, "remoteops-autopilot-server 已就绪");

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(|err| format!("HTTP 服务运行异常：{err}"))?;

    worker_runtime.shutdown().await;
    dispatcher_runtime.shutdown().await;
    tracing::info!("remoteops-autopilot-server 已优雅退出");
    Ok(())
}

async fn init_remote_executor(
    cfg: &ServerConfig,
) -> Result<(Arc<dyn RemoteExecutor>, bool), String> {
    if let Some(relay_cfg) = &cfg.relay {
        let client = connect_relay(relay_cfg).await?;
        let executor = RemoteOpsExecutor::with_config(
            client,
            RemoteOpsExecutorConfig {
                allow_controlled_writes: cfg.allow_controlled_writes,
                ..RemoteOpsExecutorConfig::default()
            },
        );
        Ok((Arc::new(executor), true))
    } else {
        tracing::info!("未配置 RemoteOps Relay，自动启用离线只读模式（UnavailableRemoteExecutor）");
        Ok((Arc::new(UnavailableRemoteExecutor::new()), false))
    }
}

fn init_notifications(
    cfg: &NotificationsConfig,
    sqlite: &Arc<SqliteTicketStore>,
    clock: &Arc<dyn remoteops_autopilot_core::Clock>,
) -> (
    Arc<NotificationRegistry>,
    Arc<dyn Notifier>,
    Arc<tokio::sync::Notify>,
    DispatcherConfig,
) {
    let (registry, dispatcher_cfg) =
        cfg.build_registry_and_dispatcher(clock, OutboundSecurityPolicy::strict());
    let registry = Arc::new(registry);
    let (outbox_notifier, wake_notify) =
        OutboxNotifier::new(Arc::clone(sqlite), Arc::clone(&registry), Arc::clone(clock));
    (
        registry,
        Arc::new(outbox_notifier) as Arc<dyn Notifier>,
        wake_notify,
        dispatcher_cfg,
    )
}

fn load_effective_config(cli: CliArgs) -> Result<ServerConfig, String> {
    let mut cfg = match cli.config {
        Some(path) => ServerConfig::from_json_file(path).map_err(|err| err.to_string())?,
        None => ServerConfig {
            db_path: PathBuf::from("./data/autopilot.sqlite3"),
            attachments_dir: PathBuf::from("./data/attachments"),
            listen_addr: remoteops_autopilot_server::config::DEFAULT_LISTEN_ADDR.to_owned(),
            allow_non_loopback: false,
            allow_controlled_writes: false,
            api_token: String::new(),
            model: Some(ModelServerConfig {
                profile_id: "default".to_owned(),
                base_url: String::new(),
                model: String::new(),
                api_key: String::new(),
                protocol: AiProtocol::Auto,
                supports_vision: true,
                reasoning_efforts: Vec::new(),
                context_window_tokens: 128_000,
                data_scope: ModelDataScope::PrivateCloud,
                pricing: ModelPricing::default(),
                cache_creation_input_micros_per_million: None,
            }),
            models: Vec::new(),
            default_model_profile_id: None,
            default_reasoning_effort: None,
            relay: None,
            context_sources: Vec::new(),
            notifications: NotificationsConfig::default(),
            web_dir: None,
        },
    };

    if let Some(db_path) = cli.db_path {
        cfg.db_path = db_path;
    }
    if let Some(attachments_dir) = cli.attachments_dir {
        cfg.attachments_dir = attachments_dir;
    }
    if let Some(listen_addr) = cli.listen_addr {
        cfg.listen_addr = listen_addr;
    }
    if cli.allow_non_loopback {
        cfg.allow_non_loopback = true;
    }
    if cli.allow_controlled_writes {
        cfg.allow_controlled_writes = true;
    }
    if let Some(api_token) = cli.api_token {
        cfg.api_token = api_token;
    }
    if let Some(web_dir) = cli.web_dir {
        cfg.web_dir = Some(web_dir);
    }
    if cli.model_base_url.is_some() || cli.model_name.is_some() || cli.model_api_key.is_some() {
        let target = cfg.model.as_mut().ok_or_else(|| {
            "配置了多模型池 `models` 时不支持通过单模型 CLI 参数覆盖模型配置".to_owned()
        })?;
        if let Some(base_url) = cli.model_base_url {
            target.base_url = base_url;
        }
        if let Some(model) = cli.model_name {
            target.model = model;
        }
        if let Some(api_key) = cli.model_api_key {
            target.api_key = api_key;
        }
    }

    Ok(cfg)
}

fn register_model_pool(
    engine: &AutopilotEngine,
    pool: &ResolvedModelPool,
    attachments: &Arc<DiskAttachmentStore>,
) -> Result<(HashSet<ModelProfileId>, Vec<ModelCatalogEntry>), String> {
    let mut registered = HashSet::with_capacity(pool.models.len());
    let mut catalog = Vec::with_capacity(pool.models.len());

    for (profile_id, model_cfg) in &pool.models {
        let ai_client = Arc::new(
            AiClient::new(AiClientConfig {
                base_url: model_cfg.base_url.clone(),
                model: model_cfg.model.clone(),
                bearer_token: model_cfg.api_key.clone(),
                protocol: model_cfg.protocol,
            })
            .map_err(|err| format!("初始化模型 `{profile_id}` AI 客户端失败：{err}"))?,
        );
        let capabilities = ModelCapabilities {
            supports_vision: model_cfg.supports_vision,
            reasoning_efforts: model_cfg.reasoning_efforts.clone(),
            context_window_tokens: model_cfg.context_window_tokens,
            data_scope: model_cfg.data_scope,
        };
        let pricing = model_cfg.effective_pricing();
        let provider = Arc::new(RemoteOpsModelProvider::new(
            ai_client,
            RemoteOpsModelProviderConfig::new(profile_id.clone(), capabilities.clone(), pricing),
            Arc::clone(attachments) as Arc<dyn AttachmentLoader>,
        ));
        engine.register_model(provider as Arc<dyn ModelProvider>);
        registered.insert(profile_id.clone());

        let is_default = profile_id == &pool.default_profile_id;
        catalog.push(ModelCatalogEntry {
            profile_id: profile_id.clone(),
            model: model_cfg.model.clone(),
            protocol: model_cfg.protocol,
            capabilities,
            pricing,
            is_default,
            default_reasoning_effort: is_default
                .then_some(pool.default_reasoning_effort)
                .flatten(),
        });
    }

    Ok((registered, catalog))
}

fn register_context_sources(
    engine: &AutopilotEngine,
    configs: &[ContextSourceConfig],
) -> Result<ContextRegistry, String> {
    let mut registry = ContextRegistry::new();
    for item in configs {
        let source_id = ContextSourceId::new(&item.source_id)
            .map_err(|err| format!("无效背景来源 ID `{}`：{err}", item.source_id))?;

        let (descriptor, provider): (_, Arc<dyn ContextProvider>) = match item.kind {
            ContextSourceKind::Markdown => {
                let p = Arc::new(
                    MarkdownContextProvider::from_file(
                        source_id.clone(),
                        item.name.clone(),
                        item.description.clone(),
                        item.scope,
                        item.policy_rules.clone(),
                        &item.path,
                    )
                    .map_err(|err| format!("加载 Markdown 背景 `{source_id}` 失败：{err}"))?,
                );
                (p.descriptor().clone(), p)
            }
            ContextSourceKind::Directory => {
                let defaults = DirectoryContextLimits::default();
                let limits = DirectoryContextLimits {
                    max_files: item.max_files.unwrap_or(defaults.max_files),
                    max_file_bytes: item.max_file_bytes.unwrap_or(defaults.max_file_bytes),
                    max_total_bytes: item.max_total_bytes.unwrap_or(defaults.max_total_bytes),
                };
                let p = Arc::new(
                    DirectoryContextProvider::from_dir(
                        source_id.clone(),
                        item.name.clone(),
                        item.description.clone(),
                        item.scope,
                        item.policy_rules.clone(),
                        &item.path,
                        limits,
                    )
                    .map_err(|err| format!("加载目录背景 `{source_id}` 失败：{err}"))?,
                );
                (p.descriptor().clone(), p)
            }
            ContextSourceKind::Structured => {
                let p = Arc::new(
                    StructuredContextProvider::from_file(
                        source_id.clone(),
                        item.name.clone(),
                        item.description.clone(),
                        item.scope,
                        item.policy_rules.clone(),
                        &item.path,
                    )
                    .map_err(|err| format!("加载结构化背景 `{source_id}` 失败：{err}"))?,
                );
                (p.descriptor().clone(), p)
            }
        };

        if item.enabled {
            engine.register_context_provider(source_id, Arc::clone(&provider));
        }
        registry.register_with_metadata(item.kind, descriptor, item.enabled, provider);
    }
    Ok(registry)
}

async fn connect_relay(
    cfg: &remoteops_autopilot_server::RelayServerConfig,
) -> Result<Arc<RelayClient>, String> {
    let owner_id = match cfg.owner_id.as_deref() {
        Some(raw) => raw
            .parse::<ControllerOwnerId>()
            .map_err(|err| format!("无效 relay.owner_id：{err}"))?,
        None => ControllerOwnerId::new(),
    };
    let client = RelayClient::connect(
        RelayClientConfig {
            relay_address: cfg.relay_address.clone(),
            server_name: cfg.server_name.clone(),
            ca_certificate: cfg.ca_certificate.clone(),
            tls_fingerprint: cfg.tls_fingerprint.clone(),
            audit_log: None,
            controller_kind: ControllerKind::Ai,
            owner_id,
            permission_mode: cfg.permission_mode.to_domain_permission_mode(),
            authentication_token: cfg.authentication_token.clone(),
            reconnect_delay: Duration::from_secs(1),
        },
        ControllerInstanceId::new(),
    )
    .await
    .map_err(|err| format!("连接 Relay 失败：{err}"))?;
    client
        .wait_until_connected(Duration::from_secs(10))
        .await
        .map_err(|err| format!("等待 Relay 握手超时：{err}"))?;
    Ok(Arc::new(client))
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("收到 Ctrl-C 退出信号，开始优雅关闭");
}
