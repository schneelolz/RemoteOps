//! `remoteops-autopilot-server` 独立无头 CLI 入口。
//!
//! 支持 JSON 配置文件 + CLI/环境变量覆盖，自动执行启动恢复，并支持 `Ctrl-C` 优雅退出。

use std::{collections::HashSet, path::PathBuf, sync::Arc, time::Duration};

use clap::Parser;
use remoteops_ai::{AiClient, AiClientConfig, AiProtocol};
use remoteops_application::{ControllerKind, RelayClient, RelayClientConfig};
use remoteops_autopilot_core::{
    AutopilotEngine, CircuitBreakerLimits, ContextSourceId, ModelCapabilities, ModelDataScope,
    ModelProfileId, ModelProvider, RemoteExecutor, SystemClock, TicketCatalog, TicketStore,
};
use remoteops_autopilot_remoteops::{
    AttachmentLoader, ModelPricing, RemoteOpsExecutor, RemoteOpsModelProvider,
    RemoteOpsModelProviderConfig,
};
use remoteops_autopilot_server::{
    AppState, ContextRegistry, DiskAttachmentStore, MarkdownContextProvider, ModelServerConfig,
    ServerConfig, build_router,
};
use remoteops_autopilot_sqlite::SqliteTicketStore;
use remoteops_autopilot_worker::{
    AutopilotWorker, BlockingTicketStoreAdapter, UnavailableRemoteExecutor, WorkerConfig,
};
use remoteops_domain::{ControllerInstanceId, ControllerOwnerId, PermissionMode};

/// `RemoteOps` Autopilot 无头服务端命令行参数。
#[derive(Debug, Parser)]
#[command(name = "remoteops-autopilot-server")]
#[command(about = "RemoteOps Autopilot M2-B 无头 HTTP/SSE 最小只读闭环服务端")]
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
    /// Bearer API Token（长度至少 16 字节）。
    #[arg(long, env = "AUTOPILOT_API_TOKEN")]
    api_token: Option<String>,
    /// `OpenAI` 兼容模型 API 基础地址。
    #[arg(long, env = "AUTOPILOT_MODEL_BASE_URL")]
    model_base_url: Option<String>,
    /// 模型名称。
    #[arg(long, env = "AUTOPILOT_MODEL_NAME")]
    model_name: Option<String>,
    /// 模型 API Key。
    #[arg(long, env = "AUTOPILOT_MODEL_API_KEY")]
    model_api_key: Option<String>,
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

    let sqlite = Arc::new(
        SqliteTicketStore::open(&cfg.db_path).map_err(|err| format!("打开 SQLite 失败：{err}"))?,
    );
    let store_adapter = Arc::new(BlockingTicketStoreAdapter::new(sqlite));
    let attachments = Arc::new(
        DiskAttachmentStore::open(&cfg.attachments_dir)
            .map_err(|err| format!("初始化附件目录失败：{err}"))?,
    );

    let (remote, relay_configured): (Arc<dyn RemoteExecutor>, bool) = if let Some(relay_cfg) =
        &cfg.relay
    {
        let client = connect_relay(relay_cfg).await?;
        (Arc::new(RemoteOpsExecutor::new(client)), true)
    } else {
        tracing::info!("未配置 RemoteOps Relay，自动启用离线只读模式（UnavailableRemoteExecutor）");
        (Arc::new(UnavailableRemoteExecutor::new()), false)
    };

    let clock: Arc<dyn remoteops_autopilot_core::Clock> = Arc::new(SystemClock);
    let engine = Arc::new(AutopilotEngine::new(
        Arc::clone(&store_adapter) as Arc<dyn TicketStore>,
        remote,
        Arc::clone(&clock),
        None,
    ));

    let default_profile_id =
        register_model_provider(&engine, &cfg.model, Arc::clone(&attachments))?;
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
    let mut registered_profiles = HashSet::new();
    registered_profiles.insert(default_profile_id.clone());

    let app_state = AppState {
        engine,
        store: Arc::clone(&store_adapter) as Arc<dyn TicketStore>,
        catalog: Arc::clone(&store_adapter) as Arc<dyn TicketCatalog>,
        worker: worker_handle.clone(),
        attachments,
        contexts: Arc::new(contexts),
        clock,
        auth,
        default_model_profile_id: default_profile_id,
        registered_model_profiles: Arc::new(registered_profiles),
        server_global_rules: AppState::default_readonly_global_rules(),
        default_circuit_breaker_limits: CircuitBreakerLimits::new(20, 300_000, 10_000_000),
        relay_configured,
    };

    let router = build_router(app_state);
    let listener = tokio::net::TcpListener::bind(listen_addr)
        .await
        .map_err(|err| format!("绑定监听地址 {listen_addr} 失败：{err}"))?;
    tracing::info!(%listen_addr, relay_configured, "remoteops-autopilot-server 已就绪");

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(|err| format!("HTTP 服务运行异常：{err}"))?;

    worker_runtime.shutdown().await;
    tracing::info!("remoteops-autopilot-server 已优雅退出");
    Ok(())
}

fn load_effective_config(cli: CliArgs) -> Result<ServerConfig, String> {
    let mut cfg = match cli.config {
        Some(path) => ServerConfig::from_json_file(path).map_err(|err| err.to_string())?,
        None => ServerConfig {
            db_path: PathBuf::from("./data/autopilot.sqlite3"),
            attachments_dir: PathBuf::from("./data/attachments"),
            listen_addr: remoteops_autopilot_server::config::DEFAULT_LISTEN_ADDR.to_owned(),
            allow_non_loopback: false,
            api_token: String::new(),
            model: ModelServerConfig {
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
            },
            relay: None,
            context_sources: Vec::new(),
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
    if let Some(api_token) = cli.api_token {
        cfg.api_token = api_token;
    }
    if let Some(base_url) = cli.model_base_url {
        cfg.model.base_url = base_url;
    }
    if let Some(model) = cli.model_name {
        cfg.model.model = model;
    }
    if let Some(api_key) = cli.model_api_key {
        cfg.model.api_key = api_key;
    }

    Ok(cfg)
}

fn register_model_provider(
    engine: &AutopilotEngine,
    model_cfg: &ModelServerConfig,
    attachments: Arc<DiskAttachmentStore>,
) -> Result<ModelProfileId, String> {
    let profile_id = ModelProfileId::new(&model_cfg.profile_id)
        .map_err(|err| format!("无效模型档案 ID：{err}"))?;
    let ai_client = Arc::new(
        AiClient::new(AiClientConfig {
            base_url: model_cfg.base_url.clone(),
            model: model_cfg.model.clone(),
            bearer_token: model_cfg.api_key.clone(),
            protocol: model_cfg.protocol,
        })
        .map_err(|err| format!("初始化 AI 客户端失败：{err}"))?,
    );
    let provider = Arc::new(RemoteOpsModelProvider::new(
        ai_client,
        RemoteOpsModelProviderConfig::new(
            profile_id.clone(),
            ModelCapabilities {
                supports_vision: model_cfg.supports_vision,
                reasoning_efforts: model_cfg.reasoning_efforts.clone(),
                context_window_tokens: model_cfg.context_window_tokens,
                data_scope: model_cfg.data_scope,
            },
            model_cfg.pricing,
        ),
        attachments as Arc<dyn AttachmentLoader>,
    ));
    engine.register_model(provider as Arc<dyn ModelProvider>);
    Ok(profile_id)
}

fn register_context_sources(
    engine: &AutopilotEngine,
    configs: &[remoteops_autopilot_server::ContextSourceConfig],
) -> Result<ContextRegistry, String> {
    let mut registry = ContextRegistry::new();
    for item in configs {
        let source_id = ContextSourceId::new(&item.source_id)
            .map_err(|err| format!("无效背景来源 ID `{}`：{err}", item.source_id))?;
        let provider = Arc::new(
            MarkdownContextProvider::from_file(
                source_id.clone(),
                item.name.clone(),
                item.description.clone(),
                item.scope,
                item.policy_rules.clone(),
                &item.path,
            )
            .map_err(|err| format!("加载背景文件失败：{err}"))?,
        );
        if item.enabled {
            engine.register_context_provider(
                source_id.clone(),
                Arc::clone(&provider) as Arc<dyn remoteops_autopilot_core::ContextProvider>,
            );
        }
        registry.register(source_id, item.scope, item.enabled, provider);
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
            permission_mode: PermissionMode::ReadOnly,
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
