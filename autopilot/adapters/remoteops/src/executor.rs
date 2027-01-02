//! 基于真实 `RelayClient` 与 `ToolRuntime` 的 `RemoteExecutor` 适配器。

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use chrono::Utc;
use remoteops_application::{ApplicationError, RelayClient};
use remoteops_autopilot_core::{
    ActionExecutionContext, ActionKind, ControlConfirmation, DeviceId, ExecutionGrant,
    ExecutionGrantBasis, PairResult, RemoteAccessCode, RemoteActionRequest, RemoteActionResult,
    RemoteCapabilities, RemoteChannelKind, RemoteError, RemoteExecutor, RemoteInteractionState,
    SessionGeneration, SessionId, compute_action_fingerprint,
};
use remoteops_domain::{
    AccessCode, AgentInstanceId, Capability, ConnectionDescriptor, ConnectionState, DomainError,
    SessionRole, TargetContext,
};
use remoteops_protocol::{ControlBasis, ControlProof, ControllerControlMode, SessionControlState};
use remoteops_tool_runtime::{
    CONTROLLED_WRITE_TOOLS, READONLY_DIAGNOSTIC_TOOLS, RuntimeContext, ToolRuntime,
    ToolRuntimeError, WriteAuthorization, find_controlled_write_tool_descriptor,
    find_readonly_tool_descriptor,
};
use serde_json::{Map, Value};

/// `RemoteOpsExecutor` 可选调优配置。
#[derive(Clone, Debug)]
pub struct RemoteOpsExecutorConfig {
    /// 配对结果上报给核心引擎的通道类型（默认 `RemoteChannelKind::NativeAi`）。
    pub channel_kind: RemoteChannelKind,
    /// 工具运行时上下文配置（本机文件交换目录等）。
    pub runtime_context: RuntimeContext,
    /// 控制状态初始化轮询最长等待时间（默认复用 `ToolRuntime` 默认值）。
    pub control_state_settle_timeout: Duration,
    /// 控制状态初始化轮询间隔（默认复用 `ToolRuntime` 默认值）。
    pub control_state_poll_interval: Duration,
    /// 可选急停与释放控制命令本地超时上限（`None` 表示遵循底层 `RelayClient` 默认超时）。
    pub control_timeout: Option<Duration>,
    /// 是否显式开启受控后台写工具能力（默认 `false`，保持 fail-closed 只读安全默认）。
    pub allow_controlled_writes: bool,
}

impl Default for RemoteOpsExecutorConfig {
    fn default() -> Self {
        Self {
            channel_kind: RemoteChannelKind::NativeAi,
            runtime_context: RuntimeContext::default(),
            control_state_settle_timeout:
                remoteops_tool_runtime::DEFAULT_CONTROL_STATE_SETTLE_TIMEOUT,
            control_state_poll_interval:
                remoteops_tool_runtime::DEFAULT_CONTROL_STATE_POLL_INTERVAL,
            control_timeout: None,
            allow_controlled_writes: false,
        }
    }
}

// 本地追踪的活跃远端会话绑定事实。
#[derive(Clone, Debug)]
struct BoundSession {
    // 远端协议层不可变会话 UUID。
    remote_session_id: remoteops_domain::SessionId,
    // 配对确认的目标 Agent 实例标识。
    agent_instance_id: AgentInstanceId,
    // 配对及最近一次权威控制状态查询确认的控制端代际号。
    generation: SessionGeneration,
    // 配对成功（或显式刷新基线）时记录的权威控制状态修订号，用于写前漂移守卫。
    baseline_control_revision: u64,
}

/// 封装真实 `RelayClient` 与共享 `ToolRuntime` 的远端执行器适配器。
pub struct RemoteOpsExecutor {
    // 底层真实 Relay 连接客户端。
    relay: Arc<RelayClient>,
    // 协议无关的共享诊断与受控写工具运行时。
    runtime: ToolRuntime<RelayClient>,
    // 受保护的本地活跃会话绑定追踪表（SessionId -> BoundSession）。
    bindings: Mutex<HashMap<SessionId, BoundSession>>,
    // 上报给核心引擎的远端通道分类。
    channel_kind: RemoteChannelKind,
    // 可选控制命令（急停/释放）本地超时边界。
    control_timeout: Option<Duration>,
    // 是否允许在满足全部硬门禁与 ExecutionGrant 校验后执行受控后台写工具。
    allow_controlled_writes: bool,
}

impl RemoteOpsExecutor {
    /// 使用默认配置创建远端执行器适配器。
    #[must_use]
    pub fn new(relay: Arc<RelayClient>) -> Self {
        Self::with_config(relay, RemoteOpsExecutorConfig::default())
    }

    /// 使用显式配置创建远端执行器适配器。
    #[must_use]
    pub fn with_config(relay: Arc<RelayClient>, config: RemoteOpsExecutorConfig) -> Self {
        let runtime = ToolRuntime::new(relay.as_ref().clone(), config.runtime_context)
            .with_control_state_polling(
                config.control_state_settle_timeout,
                config.control_state_poll_interval,
            );
        Self {
            relay,
            runtime,
            bindings: Mutex::new(HashMap::new()),
            channel_kind: config.channel_kind,
            control_timeout: config.control_timeout,
            allow_controlled_writes: config.allow_controlled_writes,
        }
    }

    /// 返回当前本地活跃绑定表中的会话数量（供观测与测试核验）。
    #[must_use]
    pub fn active_binding_count(&self) -> usize {
        self.lock_bindings().len()
    }

    /// 显式刷新指定会话的权威控制状态基线修订号（用于人工或调用方重新核对控制状态后解除修订漂移拦截）。
    ///
    /// # Errors
    ///
    /// 当会话已失效、代际不匹配、现场权限仍在初始化或 Relay 查询失败时返回 [`RemoteError`]。
    pub async fn refresh_control_baseline(
        &self,
        session_id: &SessionId,
        session_generation: SessionGeneration,
    ) -> Result<u64, RemoteError> {
        let bound = self.lookup_binding(session_id, session_generation)?;
        let _conn = self.resolve_live_connection(session_id, &bound).await?;
        let state = self
            .fetch_authoritative_control_state(session_id, &bound, session_generation)
            .await?;
        if state.initialization_pending {
            return Err(RemoteError::PermissionDenied(
                "现场默认控制权限仍在初始化中，无法刷新控制状态基线".to_owned(),
            ));
        }
        if let Some(entry) = self.lock_bindings().get_mut(session_id) {
            entry.baseline_control_revision = state.revision;
        }
        Ok(state.revision)
    }

    fn lock_bindings(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, BoundSession>> {
        self.bindings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lookup_binding(
        &self,
        session_id: &SessionId,
        expected_generation: SessionGeneration,
    ) -> Result<BoundSession, RemoteError> {
        let guard = self.lock_bindings();
        let bound = guard.get(session_id).ok_or(RemoteError::SessionReplaced)?;
        if bound.generation != expected_generation {
            return Err(RemoteError::GenerationMismatch {
                expected: bound.generation,
                actual: expected_generation,
            });
        }
        Ok(bound.clone())
    }

    fn remove_binding(&self, session_id: &SessionId) {
        self.lock_bindings().remove(session_id);
    }

    fn update_tracked_generation(&self, session_id: &SessionId, generation: SessionGeneration) {
        if let Some(entry) = self.lock_bindings().get_mut(session_id) {
            entry.generation = generation;
        }
    }

    async fn resolve_live_connection(
        &self,
        session_id: &SessionId,
        bound: &BoundSession,
    ) -> Result<ConnectionDescriptor, RemoteError> {
        let Some(conn) = self
            .relay
            .list_connections()
            .await
            .into_iter()
            .find(|item| item.session_id == bound.remote_session_id)
        else {
            self.remove_binding(session_id);
            return Err(RemoteError::SessionReplaced);
        };
        if conn.state == ConnectionState::Closed
            || conn.agent_instance_id != bound.agent_instance_id
        {
            self.remove_binding(session_id);
            return Err(RemoteError::SessionReplaced);
        }
        if conn.state == ConnectionState::Offline {
            return Err(RemoteError::AgentOffline);
        }
        Ok(conn)
    }

    async fn fetch_authoritative_control_state(
        &self,
        session_id: &SessionId,
        bound: &BoundSession,
        expected_generation: SessionGeneration,
    ) -> Result<SessionControlState, RemoteError> {
        let state = self
            .relay
            .query_control_state(bound.remote_session_id)
            .await
            .map_err(|error| {
                let mapped = map_control_state_error(error);
                if matches!(mapped, RemoteError::SessionReplaced) {
                    self.remove_binding(session_id);
                }
                mapped
            })?;
        if state.session_id != bound.remote_session_id {
            self.remove_binding(session_id);
            return Err(RemoteError::SessionReplaced);
        }
        let actual_authoritative = SessionGeneration::new(state.controller_generation);
        if actual_authoritative != expected_generation {
            self.update_tracked_generation(session_id, actual_authoritative);
            return Err(RemoteError::GenerationMismatch {
                expected: actual_authoritative,
                actual: expected_generation,
            });
        }
        Ok(state)
    }

    async fn execute_readonly(
        &self,
        ctx: ActionExecutionContext,
        request: RemoteActionRequest,
    ) -> Result<RemoteActionResult, RemoteError> {
        let bound = self.lookup_binding(&ctx.session_id, ctx.session_generation)?;
        let actual_device = bound.agent_instance_id.to_string();
        if actual_device != ctx.target_device_id.as_str() {
            return Err(RemoteError::TargetMismatch {
                expected: ctx.target_device_id.as_str().to_owned(),
                actual: actual_device,
            });
        }

        let Some(descriptor) = find_readonly_tool_descriptor(&request.tool_name) else {
            return Err(RemoteError::PermissionDenied(format!(
                "工具 {} 不在允许的只读诊断/核对白名单内",
                request.tool_name
            )));
        };
        if !descriptor.safety.read_only {
            return Err(RemoteError::PermissionDenied(format!(
                "工具 {} 非只读工具，已拒绝执行",
                request.tool_name
            )));
        }

        let _conn = self
            .resolve_live_connection(&ctx.session_id, &bound)
            .await?;
        let _state = self
            .fetch_authoritative_control_state(&ctx.session_id, &bound, ctx.session_generation)
            .await?;

        let prepared_args = prepare_readonly_tool_arguments(
            &request.tool_name,
            request.arguments,
            bound.remote_session_id,
        )?;

        let invoke_future = self.runtime.invoke(&request.tool_name, prepared_args);
        let outcome = if let Some(timeout_ms) = request.timeout_ms {
            let duration = Duration::from_millis(timeout_ms.max(1));
            match tokio::time::timeout(duration, invoke_future).await {
                Ok(result) => result,
                Err(_) => {
                    return Err(RemoteError::TimeoutOutcomeUnknown {
                        reason: format!(
                            "远端工具 {} 执行超过超时预算 {timeout_ms} ms，远端执行状态未知",
                            request.tool_name
                        ),
                    });
                }
            }
        } else {
            invoke_future.await
        };

        let output = outcome.map_err(|error| {
            let mapped = map_tool_runtime_error(error);
            if matches!(mapped, RemoteError::SessionReplaced) {
                self.remove_binding(&ctx.session_id);
            }
            mapped
        })?;

        check_unknown_output(&output)?;
        let summary = summarize_tool_output(&request.tool_name, &output);
        Ok(RemoteActionResult {
            output,
            summary,
            attachments: Vec::new(),
        })
    }

    #[allow(clippy::too_many_lines)]
    async fn execute_controlled_write(
        &self,
        ctx: ActionExecutionContext,
        request: RemoteActionRequest,
        grant: Option<ExecutionGrant>,
    ) -> Result<RemoteActionResult, RemoteError> {
        // 门禁 1：显式开关 allow_controlled_writes 必须为 true（fail-closed 默认 false）。
        if !self.allow_controlled_writes {
            return Err(RemoteError::PermissionDenied(
                "当前远端执行器未开启受控后台写能力（allow_controlled_writes = false）".to_owned(),
            ));
        }

        // 门禁 2：工具名必须在 3 工具受控写白名单内，且 run_command 严禁携带持久 shell_id。
        if find_controlled_write_tool_descriptor(&request.tool_name).is_none() {
            return Err(RemoteError::PermissionDenied(format!(
                "工具 {} 不在 M3-B1 允许的受控后台写白名单内",
                request.tool_name
            )));
        }
        if request.tool_name == "run_command" && has_non_null_shell_id(&request.arguments) {
            return Err(RemoteError::PermissionDenied(
                "受控无头写入口严禁携带持久 shell_id".to_owned(),
            ));
        }

        // 门禁 3：必须携带一次性 ExecutionGrant（严禁无凭证或 FullAccess 放行）。
        let Some(grant) = grant else {
            return Err(RemoteError::PermissionDenied(
                "受控写操作缺少一次性 ExecutionGrant，已硬拒绝（不允许 FullAccess 直通）"
                    .to_owned(),
            ));
        };

        // 门禁 4：复核 ExecutionGrant 不变量、会话绑定、代际、有效期与动作参数指纹。
        grant.validate_invariants().map_err(|_| {
            RemoteError::PermissionDenied("ExecutionGrant 授权依据与外部审批引用不合法".to_owned())
        })?;
        if grant.session_id != ctx.session_id {
            return Err(RemoteError::PermissionDenied(
                "ExecutionGrant 绑定的会话 ID 与当前执行上下文不一致".to_owned(),
            ));
        }
        if grant.session_generation != ctx.session_generation {
            return Err(RemoteError::PermissionDenied(
                "ExecutionGrant 绑定的会话代际与当前执行上下文不一致".to_owned(),
            ));
        }
        if grant.expires_at <= Utc::now() {
            return Err(RemoteError::PermissionDenied(
                "ExecutionGrant 已过期，禁止执行写操作".to_owned(),
            ));
        }
        let actual_fingerprint =
            compute_action_fingerprint(request.kind, &request.tool_name, &request.arguments);
        if grant.action_fingerprint != actual_fingerprint {
            return Err(RemoteError::PermissionDenied(
                "ExecutionGrant 动作参数指纹与待执行参数不匹配，已拦截疑似篡改".to_owned(),
            ));
        }

        // 门禁 5：验证本地活跃绑定、目标设备匹配且连接在线。
        let bound = self.lookup_binding(&ctx.session_id, ctx.session_generation)?;
        let actual_device = bound.agent_instance_id.to_string();
        if actual_device != ctx.target_device_id.as_str() {
            return Err(RemoteError::TargetMismatch {
                expected: ctx.target_device_id.as_str().to_owned(),
                actual: actual_device,
            });
        }
        let _conn = self
            .resolve_live_connection(&ctx.session_id, &bound)
            .await?;

        // 门禁 6：实时重新拉取 Relay 权威 SessionControlState（绝不缓存旧 ControlProof）。
        let state = self
            .fetch_authoritative_control_state(&ctx.session_id, &bound, ctx.session_generation)
            .await?;
        if let Some(drift_reason) =
            detect_control_state_drift(&state, bound.baseline_control_revision)
        {
            return Err(RemoteError::PermissionDenied(drift_reason));
        }

        // 门禁 7：严格双轨映射（SingleApproval <-> StepByStep，ExternalApproval <-> ExternalApproval）。
        let authorization = match grant.basis {
            ExecutionGrantBasis::SingleApproval => {
                if grant.external_ref.is_some() {
                    return Err(RemoteError::PermissionDenied(
                        "SingleApproval 授权凭证严禁携带 external_ref".to_owned(),
                    ));
                }
                if state.mode != ControllerControlMode::StepByStep {
                    return Err(RemoteError::PermissionDenied(format!(
                        "SingleApproval 仅允许在 StepByStep 模式下执行，当前远端模式为 {:?}，已硬拒绝",
                        state.mode
                    )));
                }
                WriteAuthorization {
                    approval_id: None,
                    proof: Some(ControlProof {
                        state,
                        basis: ControlBasis::SingleApproval,
                    }),
                }
            }
            ExecutionGrantBasis::ExternalApproval => {
                let Some(raw_ref) = grant.external_ref.as_deref() else {
                    return Err(RemoteError::PermissionDenied(
                        "ExternalApproval 授权凭证缺少外部审批引用".to_owned(),
                    ));
                };
                let parsed_approval_id =
                    raw_ref
                        .parse::<remoteops_domain::ApprovalId>()
                        .map_err(|_| {
                            RemoteError::PermissionDenied(
                                "ExternalApproval 外部审批引用格式无效（须为合法 ApprovalId UUID）"
                                    .to_owned(),
                            )
                        })?;
                if state.mode != ControllerControlMode::ExternalApproval {
                    return Err(RemoteError::PermissionDenied(format!(
                        "ExternalApproval 仅允许在 ExternalApproval 模式下执行，当前远端模式为 {:?}，已硬拒绝",
                        state.mode
                    )));
                }
                WriteAuthorization {
                    approval_id: Some(parsed_approval_id),
                    proof: Some(ControlProof {
                        state,
                        basis: ControlBasis::ExternalApproval,
                    }),
                }
            }
        };

        let raw_command_for_redaction = if request.tool_name == "run_command" {
            request
                .arguments
                .get("command")
                .and_then(Value::as_str)
                .map(str::to_owned)
        } else {
            None
        };
        let raw_ref_for_redaction = grant.external_ref.as_deref();

        let prepared_args = prepare_controlled_write_arguments(
            &request.tool_name,
            request.arguments,
            bound.remote_session_id,
        )?;

        // 门禁 8：执行受控写操作并严格映射超时/未知/权限拒绝与脱敏输出。
        let invoke_future =
            self.runtime
                .invoke_controlled(&request.tool_name, prepared_args, authorization);
        let outcome = if let Some(timeout_ms) = request.timeout_ms {
            let duration = Duration::from_millis(timeout_ms.max(1));
            match tokio::time::timeout(duration, invoke_future).await {
                Ok(result) => result,
                Err(_) => {
                    return Err(RemoteError::TimeoutOutcomeUnknown {
                        reason: format!(
                            "受控写工具 {} 执行超过超时预算 {timeout_ms} ms，远端执行状态未知且禁止自动重放",
                            request.tool_name
                        ),
                    });
                }
            }
        } else {
            invoke_future.await
        };

        let mut output = outcome.map_err(|error| {
            let mapped = map_tool_runtime_error(error);
            if matches!(mapped, RemoteError::SessionReplaced) {
                self.remove_binding(&ctx.session_id);
            }
            redact_remote_error(
                mapped,
                raw_ref_for_redaction,
                raw_command_for_redaction.as_deref(),
            )
        })?;

        check_unknown_output(&output)?;
        sanitize_controlled_write_output(
            &mut output,
            raw_ref_for_redaction,
            raw_command_for_redaction.as_deref(),
        );
        let summary = summarize_controlled_write_output(&request.tool_name, &output);
        Ok(RemoteActionResult {
            output,
            summary,
            attachments: Vec::new(),
        })
    }
}

#[async_trait]
impl RemoteExecutor for RemoteOpsExecutor {
    fn validate_access_code(&self, code: &RemoteAccessCode) -> Result<(), RemoteError> {
        AccessCode::parse(code.expose_secret())
            .map(|_| ())
            .map_err(|_| {
                RemoteError::InvalidCode(
                    "控制码格式无效：仅支持 9 位数字/字母数字短码或 36 位 RFC4122 UUID v4 长授权码"
                        .to_owned(),
                )
            })
    }

    async fn pair(
        &self,
        code: &RemoteAccessCode,
        expected_target_id: Option<&str>,
    ) -> Result<PairResult, RemoteError> {
        let access_code = AccessCode::parse(code.expose_secret()).map_err(|_| {
            RemoteError::InvalidCode(
                "控制码格式无效：仅支持 9 位数字/字母数字短码或 36 位 RFC4122 UUID v4 长授权码"
                    .to_owned(),
            )
        })?;

        let expected_agent_id = match expected_target_id {
            Some(raw) => {
                let trimmed = raw.trim();
                let parsed = trimmed.parse::<AgentInstanceId>().map_err(|_| {
                    RemoteError::TargetMismatch {
                        expected: trimmed.to_owned(),
                        actual: "invalid_agent_instance_id".to_owned(),
                    }
                })?;
                Some(parsed)
            }
            None => None,
        };

        let descriptor = self
            .relay
            .pair_for_agent(access_code, expected_agent_id)
            .await
            .map_err(|error| map_pair_error(error, expected_target_id))?;

        if let Some(expected) = expected_agent_id
            && descriptor.agent_instance_id != expected
        {
            let _ = self.relay.release_binding(descriptor.session_id).await;
            return Err(RemoteError::TargetMismatch {
                expected: expected.to_string(),
                actual: descriptor.agent_instance_id.to_string(),
            });
        }

        // 严禁伪造或猜测代际：必须从 Relay 读取权威 SessionControlState.controller_generation。
        let control_state = match self
            .runtime
            .query_settled_control_state(descriptor.session_id)
            .await
        {
            Ok(state) => state,
            Err(error) => {
                let _ = self.relay.release_binding(descriptor.session_id).await;
                return Err(map_control_state_error(error));
            }
        };

        if control_state.session_id != descriptor.session_id
            || control_state.controller_generation == 0
        {
            let _ = self.relay.release_binding(descriptor.session_id).await;
            return Err(RemoteError::Transport(
                "Relay 返回的权威控制状态无效或缺少有效代际号，已拒绝建立绑定".to_owned(),
            ));
        }

        let core_session_id = SessionId::new(descriptor.session_id.to_string())
            .map_err(|err| RemoteError::Transport(format!("远端会话标识无效：{err}")))?;
        let target_device_id = DeviceId::new(descriptor.agent_instance_id.to_string())
            .map_err(|err| RemoteError::Transport(format!("远端目标设备标识无效：{err}")))?;
        let generation = SessionGeneration::new(control_state.controller_generation);

        self.lock_bindings().insert(
            core_session_id.clone(),
            BoundSession {
                remote_session_id: descriptor.session_id,
                agent_instance_id: descriptor.agent_instance_id,
                generation,
                baseline_control_revision: control_state.revision,
            },
        );

        Ok(PairResult {
            session_id: core_session_id,
            session_generation: generation,
            target_device_id,
            channel_kind: self.channel_kind.clone(),
            connected_at: Utc::now(),
        })
    }

    async fn capabilities(
        &self,
        session_id: &SessionId,
        session_generation: SessionGeneration,
    ) -> Result<RemoteCapabilities, RemoteError> {
        let bound = self.lookup_binding(session_id, session_generation)?;
        let conn = self.resolve_live_connection(session_id, &bound).await?;

        let supports_shell = conn.capabilities.contains(Capability::Cmd)
            || conn.capabilities.contains(Capability::WindowsPowerShell)
            || conn.capabilities.contains(Capability::PowerShell);
        let supports_file_transfer = conn.capabilities.contains(Capability::FileTransfer);
        let supports_gui_vision = conn.capabilities.contains(Capability::Visual)
            && conn
                .target_context
                .as_ref()
                .is_some_and(TargetContext::visual_allowed);

        let mut supported_tools: Vec<String> = READONLY_DIAGNOSTIC_TOOLS
            .iter()
            .map(|descriptor| descriptor.name.to_owned())
            .collect();
        if self.allow_controlled_writes {
            supported_tools.extend(
                CONTROLLED_WRITE_TOOLS
                    .iter()
                    .map(|descriptor| descriptor.name.to_owned()),
            );
        }

        Ok(RemoteCapabilities {
            supports_shell,
            supports_file_transfer,
            supports_gui_vision,
            // M3-B1 阶段继续严格关闭交互式 GUI 输入能力。
            supports_gui_input: false,
            supports_emergency_stop: true,
            supported_tools,
        })
    }

    async fn interaction_state(
        &self,
        session_id: &SessionId,
        session_generation: SessionGeneration,
    ) -> Result<RemoteInteractionState, RemoteError> {
        let bound = self.lookup_binding(session_id, session_generation)?;
        let conn = self.resolve_live_connection(session_id, &bound).await?;
        let state = self
            .fetch_authoritative_control_state(session_id, &bound, session_generation)
            .await?;

        Ok(RemoteInteractionState {
            gui_human_active: conn.role == SessionRole::HumanControl,
            external_state_drift: detect_control_state_drift(
                &state,
                bound.baseline_control_revision,
            ),
        })
    }

    async fn execute(
        &self,
        ctx: ActionExecutionContext,
        request: RemoteActionRequest,
    ) -> Result<RemoteActionResult, RemoteError> {
        // execute 入口保持严格只读收口，严禁绕过 ExecutionGrant 执行任何非只读动作。
        if request.kind != ActionKind::ReadOnly {
            return Err(RemoteError::PermissionDenied(format!(
                "execute 入口仅允许 ReadOnly 只读诊断动作，受控写必须携带 ExecutionGrant 调用 execute_authorized（已拒绝 {:?} 动作 {}）",
                request.kind, request.tool_name
            )));
        }
        self.execute_readonly(ctx, request).await
    }

    async fn execute_authorized(
        &self,
        ctx: ActionExecutionContext,
        request: RemoteActionRequest,
        grant: Option<ExecutionGrant>,
    ) -> Result<RemoteActionResult, RemoteError> {
        match request.kind {
            ActionKind::ReadOnly => self.execute_readonly(ctx, request).await,
            ActionKind::GuiInput => Err(RemoteError::PermissionDenied(format!(
                "M3-B1 阶段严格禁止 GuiInput 交互式桌面输入动作（已拒绝 {}）",
                request.tool_name
            ))),
            ActionKind::WriteBackground => self.execute_controlled_write(ctx, request, grant).await,
        }
    }

    async fn cancel(
        &self,
        ctx: &ActionExecutionContext,
    ) -> Result<ControlConfirmation, RemoteError> {
        // M2-A2 阶段通过原子 ToolRuntime::invoke 执行只读工具，尚未建立 action_id -> 原生 RequestId 映射；
        // 诚实返回 Uncertain，绝不伪造 Confirmed。
        Ok(ControlConfirmation::Uncertain {
            reason: format!(
                "当前适配器未持有动作 {} 对应的原生活跃 RequestId，无法确认远端取消结果",
                ctx.action_id
            ),
        })
    }

    async fn emergency_stop(
        &self,
        session_id: &SessionId,
        session_generation: SessionGeneration,
        reason: &str,
    ) -> Result<ControlConfirmation, RemoteError> {
        let bound = self.lookup_binding(session_id, session_generation)?;
        let target = bound.remote_session_id.to_string();
        let fut = self.relay.emergency_stop(&target);

        let result = match self.control_timeout {
            Some(limit) => match tokio::time::timeout(limit, fut).await {
                Ok(res) => res,
                Err(_) => {
                    return Ok(ControlConfirmation::Uncertain {
                        reason: format!(
                            "急停指令超过本地等待上限（{} ms），结果未知",
                            limit.as_millis()
                        ),
                    });
                }
            },
            None => fut.await,
        };

        match result {
            Ok(op) if op.response.error_code.is_none() => Ok(ControlConfirmation::Confirmed {
                confirmed_at: Utc::now(),
                detail: Some(format!("{}（触发原因：{reason}）", op.response.summary)),
            }),
            Ok(op) => Ok(ControlConfirmation::Uncertain {
                reason: format!(
                    "远端急停未获成功确认（error_code={}）：{}",
                    op.response.error_code.as_deref().unwrap_or("unknown"),
                    op.response.summary
                ),
            }),
            Err(error) => Ok(ControlConfirmation::Uncertain {
                reason: format!("发送急停指令失败或超时，无法确认远端是否已停止：{error}"),
            }),
        }
    }

    async fn release(
        &self,
        session_id: &SessionId,
        session_generation: SessionGeneration,
    ) -> Result<ControlConfirmation, RemoteError> {
        let bound = self.lookup_binding(session_id, session_generation)?;
        let fut = self.relay.release_binding(bound.remote_session_id);

        let result = match self.control_timeout {
            Some(limit) => match tokio::time::timeout(limit, fut).await {
                Ok(res) => res,
                Err(_) => {
                    return Ok(ControlConfirmation::Uncertain {
                        reason: format!(
                            "释放会话请求超过本地等待上限（{} ms），结果未知",
                            limit.as_millis()
                        ),
                    });
                }
            },
            None => fut.await,
        };

        match result {
            Ok(()) => {
                self.remove_binding(session_id);
                Ok(ControlConfirmation::Confirmed {
                    confirmed_at: Utc::now(),
                    detail: Some("Relay 已明确确认释放当前会话绑定".to_owned()),
                })
            }
            Err(error) => Ok(ControlConfirmation::Uncertain {
                reason: format!("释放远端会话未获 Relay 明确确认：{error}"),
            }),
        }
    }
}

fn detect_control_state_drift(
    state: &SessionControlState,
    baseline_revision: u64,
) -> Option<String> {
    if state.initialization_pending {
        return Some("现场默认控制权限仍在初始化中，尚未允许提交写操作".to_owned());
    }
    if state.mode == ControllerControlMode::ReadOnly {
        return Some(
            "远端会话当前处于只读模式（Desktop 人工已接管或现场已降权），已中止写操作".to_owned(),
        );
    }
    if state.revision != baseline_revision {
        return Some(format!(
            "远端控制状态修订号已发生外部变更（基准 {baseline_revision} -> 当前 {}），须重新确认后再执行写操作",
            state.revision
        ));
    }
    None
}

fn has_non_null_shell_id(arguments: &Value) -> bool {
    arguments
        .as_object()
        .and_then(|obj| obj.get("shell_id"))
        .is_some_and(|val| !val.is_null())
}

fn check_unknown_output(output: &Value) -> Result<(), RemoteError> {
    let output_status = output.get("status").and_then(Value::as_str);
    let output_summary = output.get("summary").and_then(Value::as_str).unwrap_or("");
    if output_status == Some("unknown")
        || output_summary.contains("[result_unknown]")
        || output_summary.contains("[remote_operation_timeout]")
    {
        let reason = if output_summary.trim().is_empty() {
            "远端执行超时或结果未知".to_owned()
        } else {
            output_summary.to_owned()
        };
        return Err(RemoteError::TimeoutOutcomeUnknown { reason });
    }
    Ok(())
}

fn prepare_controlled_write_arguments(
    tool_name: &str,
    arguments: Value,
    session_id: remoteops_domain::SessionId,
) -> Result<Value, RemoteError> {
    let Value::Object(mut obj) = arguments else {
        return Err(RemoteError::Transport(format!(
            "受控写工具 {tool_name} 的参数必须为 JSON 对象"
        )));
    };

    let bound_session_str = session_id.to_string();
    if let Some(provided) = obj.get("session_id").and_then(Value::as_str)
        && !provided.trim().is_empty()
        && provided.trim() != bound_session_str
    {
        return Err(RemoteError::PermissionDenied(format!(
            "受控写工具 {tool_name} 参数中的 session_id 与当前已绑定会话不一致，已拒绝跨会话调用"
        )));
    }
    if tool_name == "run_command" && obj.get("shell_id").is_some_and(|val| !val.is_null()) {
        return Err(RemoteError::PermissionDenied(
            "受控无头写入口严禁携带持久 shell_id".to_owned(),
        ));
    }
    obj.insert("session_id".to_owned(), Value::String(bound_session_str));
    Ok(Value::Object(obj))
}

fn redact_sensitive_text(
    input: &str,
    external_ref: Option<&str>,
    raw_command: Option<&str>,
) -> String {
    let mut text = input.to_owned();
    if let Some(secret_ref) = external_ref
        && !secret_ref.trim().is_empty()
    {
        text = text.replace(secret_ref, "[REDACTED]");
    }
    if let Some(cmd) = raw_command
        && !cmd.trim().is_empty()
    {
        text = text.replace(cmd, "[REDACTED_COMMAND]");
    }
    text
}

fn redact_remote_error(
    error: RemoteError,
    external_ref: Option<&str>,
    raw_command: Option<&str>,
) -> RemoteError {
    match error {
        RemoteError::PermissionDenied(msg) => {
            RemoteError::PermissionDenied(redact_sensitive_text(&msg, external_ref, raw_command))
        }
        RemoteError::TimeoutOutcomeUnknown { reason } => RemoteError::TimeoutOutcomeUnknown {
            reason: redact_sensitive_text(&reason, external_ref, raw_command),
        },
        RemoteError::Transport(msg) => {
            RemoteError::Transport(redact_sensitive_text(&msg, external_ref, raw_command))
        }
        other => other,
    }
}

fn sanitize_json_value(value: &mut Value, external_ref: Option<&str>, raw_command: Option<&str>) {
    match value {
        Value::String(text) => {
            *text = redact_sensitive_text(text, external_ref, raw_command);
        }
        Value::Array(items) => {
            for item in items {
                sanitize_json_value(item, external_ref, raw_command);
            }
        }
        Value::Object(map) => {
            for (key, val) in map.iter_mut() {
                if key == "approval_id" && !val.is_null() {
                    *val = Value::String("[REDACTED]".to_owned());
                } else {
                    sanitize_json_value(val, external_ref, raw_command);
                }
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn sanitize_controlled_write_output(
    output: &mut Value,
    external_ref: Option<&str>,
    raw_command: Option<&str>,
) {
    sanitize_json_value(output, external_ref, raw_command);
}

fn summarize_controlled_write_output(tool_name: &str, output: &Value) -> String {
    let status = output
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed");
    match output.get("exit_code").and_then(Value::as_i64) {
        Some(code) => format!("已执行受控写工具 {tool_name}（status={status}, exit_code={code}）"),
        None => format!("已执行受控写工具 {tool_name}（status={status}）"),
    }
}

fn prepare_readonly_tool_arguments(
    tool_name: &str,
    arguments: Value,
    session_id: remoteops_domain::SessionId,
) -> Result<Value, RemoteError> {
    if tool_name == "list_connections" {
        return Ok(Value::Object(Map::new()));
    }

    let mut obj = match arguments {
        Value::Null => Map::new(),
        Value::Object(map) => map,
        _ => {
            return Err(RemoteError::Transport(format!(
                "工具 {tool_name} 的参数必须为 JSON 对象"
            )));
        }
    };

    let bound_session_str = session_id.to_string();
    if let Some(provided) = obj.get("session_id").and_then(Value::as_str)
        && !provided.trim().is_empty()
        && provided.trim() != bound_session_str
    {
        return Err(RemoteError::PermissionDenied(format!(
            "工具 {tool_name} 参数中的 session_id 与当前已绑定会话不一致，已拒绝跨会话调用"
        )));
    }
    obj.insert("session_id".to_owned(), Value::String(bound_session_str));
    Ok(Value::Object(obj))
}

fn summarize_tool_output(tool_name: &str, output: &Value) -> String {
    if let Some(summary) = output
        .get("summary")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
    {
        return summary.to_owned();
    }
    if tool_name == "get_target_info"
        && let Some(hostname) = output.get("hostname").and_then(Value::as_str)
    {
        let os = output
            .get("operating_system")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        return format!("已获取目标主机 {hostname}（{os}）的实时信息");
    }
    if tool_name == "list_connections"
        && let Some(count) = output
            .get("connections")
            .and_then(Value::as_array)
            .map(Vec::len)
    {
        return format!("当前已配对连接数：{count}");
    }
    format!("已执行只读诊断工具 {tool_name}")
}

fn map_pair_error(error: ApplicationError, expected_target_id: Option<&str>) -> RemoteError {
    match error {
        ApplicationError::Domain(DomainError::InvalidPairingCode) => RemoteError::InvalidCode(
            "控制码格式无效：仅支持 9 位数字/字母数字短码或 36 位 RFC4122 UUID v4 长授权码"
                .to_owned(),
        ),
        ApplicationError::Remote { code, message } => {
            map_remote_pair_message(&code, &message, expected_target_id)
        }
        ApplicationError::PolicyDenied(reason) => RemoteError::PermissionDenied(reason),
        ApplicationError::Timeout => RemoteError::Transport("配对请求超时".to_owned()),
        ApplicationError::OperationTimedOut { request_id } => RemoteError::TimeoutOutcomeUnknown {
            reason: format!("配对请求 {request_id} 等待响应超时"),
        },
        other => RemoteError::Transport(other.to_string()),
    }
}

fn map_remote_pair_message(
    code: &str,
    message: &str,
    expected_target_id: Option<&str>,
) -> RemoteError {
    let lower_code = code.to_ascii_lowercase();
    let lower_msg = message.to_ascii_lowercase();

    if lower_code == "target_mismatch"
        || lower_msg.contains("target_mismatch")
        || message.contains("身份不匹配")
        || message.contains("目标不匹配")
        || message.contains("预期 Agent")
    {
        return RemoteError::TargetMismatch {
            expected: expected_target_id.unwrap_or("unknown").to_owned(),
            actual: message.to_owned(),
        };
    }
    if lower_code == "owner_conflict"
        || lower_code == "ownership_conflict"
        || lower_msg.contains("owner")
        || message.contains("归属冲突")
        || message.contains("其他 Controller Owner")
    {
        return RemoteError::OwnerConflict(message.to_owned());
    }
    if lower_code == "slot_occupied"
        || lower_msg.contains("slot")
        || message.contains("已有其他控制连接")
        || message.contains("重复占用多个通道")
        || message.contains("槽位")
    {
        return RemoteError::SlotOccupied(message.to_owned());
    }
    if lower_code == "agent_offline" || lower_msg.contains("offline") || message.contains("离线")
    {
        return RemoteError::AgentOffline;
    }
    if lower_code == "code_expired"
        || lower_code == "expired"
        || lower_msg.contains("expired")
        || message.contains("过期")
        || message.contains("已兑换")
        || message.contains("已撤销")
    {
        return RemoteError::CodeExpired;
    }
    if lower_code == "invalid_code"
        || message.contains("控制码不存在")
        || message.contains("控制码无效")
        || message.contains("控制码格式")
    {
        return RemoteError::InvalidCode("控制码不存在或已失效".to_owned());
    }
    if message.contains("已结束") && message.contains("其他会话") {
        return RemoteError::SessionReplaced;
    }

    RemoteError::Transport(format!("[{code}] {message}"))
}

fn map_control_state_error(error: ApplicationError) -> RemoteError {
    match error {
        ApplicationError::Domain(DomainError::ConnectionNotFound) => RemoteError::SessionReplaced,
        ApplicationError::Remote { code, message } => {
            let lower = code.to_ascii_lowercase();
            if lower == "connection_removed"
                || lower == "connection_closed"
                || message.contains("会话不存在")
                || message.contains("会话已结束")
                || message.contains("已被替换")
            {
                RemoteError::SessionReplaced
            } else if lower == "agent_offline" || message.contains("离线") {
                RemoteError::AgentOffline
            } else {
                RemoteError::Transport(format!("[{code}] {message}"))
            }
        }
        ApplicationError::OperationTimedOut { request_id } => RemoteError::TimeoutOutcomeUnknown {
            reason: format!("查询权威控制状态请求 {request_id} 超时"),
        },
        other => RemoteError::Transport(other.to_string()),
    }
}

pub(crate) fn map_tool_runtime_error(error: ToolRuntimeError) -> RemoteError {
    match error {
        ToolRuntimeError::SessionNotFound => RemoteError::SessionReplaced,
        ToolRuntimeError::UnsupportedShell(shell) => {
            RemoteError::PermissionDenied(format!("目标主机不支持所选 Shell：{shell:?}"))
        }
        ToolRuntimeError::AuthorizationRequired(tool) => RemoteError::PermissionDenied(format!(
            "受控写工具 {tool} 必须通过授权入口携带 ExecutionGrant 执行"
        )),
        ToolRuntimeError::InvalidSessionId(msg)
        | ToolRuntimeError::InvalidArguments(msg)
        | ToolRuntimeError::UnknownTool(msg) => RemoteError::Transport(msg),
        ToolRuntimeError::Serialization(err) => RemoteError::Transport(err.to_string()),
        ToolRuntimeError::Application(app_err) => map_application_execute_error(app_err),
    }
}

pub(crate) fn map_application_execute_error(error: ApplicationError) -> RemoteError {
    match error {
        // 铁律：底层 OperationTimedOut 必须严格映射为 TimeoutOutcomeUnknown，绝不降级成普通 Transport 重试。
        ApplicationError::OperationTimedOut { request_id } => RemoteError::TimeoutOutcomeUnknown {
            reason: format!(
                "远端请求 {request_id} 等待响应超时，执行状态未知且未确认取消，禁止自动重试"
            ),
        },
        ApplicationError::Timeout => RemoteError::TimeoutOutcomeUnknown {
            reason: "等待远端响应超时，执行状态未知".to_owned(),
        },
        ApplicationError::Domain(DomainError::ConnectionNotFound) => RemoteError::SessionReplaced,
        ApplicationError::PolicyDenied(reason)
        | ApplicationError::ApprovalRequired { reason, .. } => {
            RemoteError::PermissionDenied(reason)
        }
        ApplicationError::ApprovalNotGranted => {
            RemoteError::PermissionDenied("审批不存在或尚未批准".to_owned())
        }
        ApplicationError::Remote { code, message } => {
            let lower = code.to_ascii_lowercase();
            if lower == "result_unknown" || lower == "remote_operation_timeout" {
                RemoteError::TimeoutOutcomeUnknown { reason: message }
            } else if lower == "connection_removed" || lower == "connection_closed" {
                RemoteError::SessionReplaced
            } else if lower == "agent_offline" {
                RemoteError::AgentOffline
            } else if lower == "permission_denied"
                || lower == "policy_denied"
                || lower == "readonly_violation"
                || lower == "ai_write_suspended"
                || lower == "approval_required"
                || lower == "approval_not_granted"
                || lower == "control_authorization_required"
            {
                RemoteError::PermissionDenied(message)
            } else {
                RemoteError::Transport(format!("[{code}] {message}"))
            }
        }
        other => RemoteError::Transport(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use remoteops_domain::RequestId;

    use super::*;

    #[test]
    fn operation_timed_out_strictly_maps_to_timeout_outcome_unknown() {
        let req_id = RequestId::new();
        let mapped = map_tool_runtime_error(ToolRuntimeError::Application(
            ApplicationError::OperationTimedOut { request_id: req_id },
        ));
        assert!(
            matches!(mapped, RemoteError::TimeoutOutcomeUnknown { ref reason } if reason.contains(&req_id.to_string())),
            "OperationTimedOut 必须严格映射为 TimeoutOutcomeUnknown，实际得到 {mapped:?}"
        );
    }

    #[test]
    fn pair_error_mapping_covers_expired_mismatch_owner_slot_offline_and_transport() {
        assert_eq!(
            map_pair_error(
                ApplicationError::Remote {
                    code: "pairing_failed".to_owned(),
                    message: "控制码租约已经过期".to_owned(),
                },
                None,
            ),
            RemoteError::CodeExpired
        );
        assert!(matches!(
            map_pair_error(
                ApplicationError::Remote {
                    code: "pairing_failed".to_owned(),
                    message: "控制码与预期 Agent 身份不匹配".to_owned(),
                },
                Some("expected-agent"),
            ),
            RemoteError::TargetMismatch { ref expected, .. } if expected == "expected-agent"
        ));
        assert!(matches!(
            map_pair_error(
                ApplicationError::Remote {
                    code: "pairing_failed".to_owned(),
                    message: "该 Agent Session 已绑定其他 Controller Owner".to_owned(),
                },
                None,
            ),
            RemoteError::OwnerConflict(_)
        ));
        assert!(matches!(
            map_pair_error(
                ApplicationError::Remote {
                    code: "pairing_failed".to_owned(),
                    message: "受管目标门户通道已有其他控制连接".to_owned(),
                },
                None,
            ),
            RemoteError::SlotOccupied(_)
        ));
        assert_eq!(
            map_pair_error(
                ApplicationError::Remote {
                    code: "pairing_failed".to_owned(),
                    message: "Agent 当前离线，仍在等待恢复".to_owned(),
                },
                None,
            ),
            RemoteError::AgentOffline
        );
        assert!(matches!(
            map_pair_error(ApplicationError::Transport("tls reset".to_owned()), None),
            RemoteError::Transport(_)
        ));
    }

    #[test]
    fn prepare_readonly_arguments_enforces_bound_session_id() {
        let session_id = remoteops_domain::SessionId::new();
        let injected = prepare_readonly_tool_arguments(
            "run_readonly_command",
            serde_json::json!({"shell": "system", "command": "hostname"}),
            session_id,
        )
        .expect("缺失 session_id 应自动补齐");
        assert_eq!(injected["session_id"], session_id.to_string());

        let other_session = remoteops_domain::SessionId::new();
        let err = prepare_readonly_tool_arguments(
            "get_target_info",
            serde_json::json!({"session_id": other_session.to_string()}),
            session_id,
        )
        .expect_err("跨会话 session_id 必须拒绝");
        assert!(matches!(err, RemoteError::PermissionDenied(_)));

        let list_args = prepare_readonly_tool_arguments(
            "list_connections",
            serde_json::json!({"ignored": true}),
            session_id,
        )
        .expect("list_connections 应规整为空对象");
        assert_eq!(list_args, serde_json::json!({}));
    }
}
