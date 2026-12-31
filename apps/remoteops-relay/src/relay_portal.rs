//! 受管目标的运行态与持久授权在同一 Relay 状态锁下衔接。
use super::{
    AgentHello, AgentInstanceId, AgentRecord, BTreeMap, BTreeSet, BindingSlot, Context,
    ControllerInstanceId, ControllerKind, ControllerOwnerId, ControllerRecord, DateTime,
    PROTOCOL_VERSION, PairRequest, PairResult, PairingErrorCode, PairingMode, Path, PathBuf,
    PortalStore, Relay, RelayState, RequestId, SessionId, TakeoverSuspension, Utc, Uuid,
    WireMessage, active_controller, append_audit, bail, end_session,
    send_session_connection_update, tcp, time, tools,
};
use remoteops_portal::{
    AdminAuditEvent as PortalAdminAuditEvent, AdminOperation, Asset, ConnectionSummary,
    ConsumerIdentity, CreateAssetRequest, CreatePrincipalRequest, CreatedAsset, CreatedPrincipal,
    InvitationSummary, IssueInvitationRequest, IssuedInvitation, PortalError, PortalResult,
    Principal, TargetSnapshot, TransferAssetRequest, UpdatePrincipalAssetsRequest,
};
use tracing::{info, warn};

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
enum LimitKey {
    Global,
    Owner(ControllerOwnerId),
    Installation(Uuid),
    Peer(std::net::IpAddr),
}

#[derive(Default)]
pub(super) struct PairingLimits(BTreeMap<LimitKey, (time::Instant, u32)>);
type PairingResolution =
    Result<(AgentInstanceId, Option<String>, Option<Uuid>), (PairingErrorCode, String)>;
impl PairingLimits {
    fn keys(controller: &ControllerRecord) -> Vec<(LimitKey, u32)> {
        let mut keys = vec![
            (LimitKey::Global, 1000),
            (
                controller
                    .installation_id
                    .map_or(LimitKey::Owner(controller.owner_id), LimitKey::Installation),
                60,
            ),
        ];
        if let Some(peer) = controller.peer_ip {
            keys.push((LimitKey::Peer(peer), 120));
        }
        keys
    }
    pub(super) fn allows(&self, controller: &ControllerRecord) -> bool {
        Self::keys(controller).into_iter().all(|(key, limit)| {
            self.0.get(&key).is_none_or(|(start, count)| {
                start.elapsed() >= time::Duration::from_mins(1) || *count < limit
            })
        })
    }
    fn failure(&mut self, controller: &ControllerRecord) {
        self.0
            .retain(|_, (start, _)| start.elapsed() < time::Duration::from_mins(1));
        for (key, _) in Self::keys(controller) {
            if self.0.len() >= 8192 && !self.0.contains_key(&key) {
                continue;
            }
            let window = self.0.entry(key).or_insert((time::Instant::now(), 0));
            window.1 = window.1.saturating_add(1);
        }
    }
}

pub(super) fn portal_database_path(path: &Path) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(".portal.sqlite3");
    PathBuf::from(value)
}

pub(super) fn target(agent: &AgentRecord) -> TargetSnapshot {
    TargetSnapshot {
        agent_id: agent.hello.agent_instance_id,
        boot_id: agent.hello.boot_id,
        session_id: agent.session_id,
        agent_generation: agent.connection_generation,
    }
}

fn consumer(
    controller_id: ControllerInstanceId,
    controller: &ControllerRecord,
) -> ConsumerIdentity {
    ConsumerIdentity {
        controller_id,
        installation_id: controller.installation_id,
        owner_id: controller.owner_id,
    }
}

pub(super) fn portal_binding_allowed(
    store: Option<&PortalStore>,
    connection_id: Option<Uuid>,
    agent: &AgentRecord,
    controller_id: ControllerInstanceId,
    controller: &ControllerRecord,
    slot: BindingSlot,
) -> bool {
    if agent.managed_target_id.is_none() {
        return true;
    }
    // 混合受管模式下，通道 1（原生 AI）与通道 3（人工桌面）走原生控制码，不受门户连接状态拦截。
    if slot != BindingSlot::PortalAi && agent.hello.pairing_mode == PairingMode::HybridManaged {
        return true;
    }
    store.zip(connection_id).is_some_and(|(store, id)| {
        store
            .connection_authorized(id, consumer(controller_id, controller), target(agent))
            .is_ok()
    })
}

fn check_expected_agent(
    request: &PairRequest,
    agent_id: remoteops_domain::AgentInstanceId,
) -> Result<(), (PairingErrorCode, String)> {
    if request
        .expected_agent_id
        .is_some_and(|expected| expected != agent_id)
    {
        return Err((
            PairingErrorCode::Rejected,
            "控制码与预期 Agent 身份不匹配".into(),
        ));
    }
    Ok(())
}

pub(super) fn reject_pair(
    state: &mut RelayState,
    controller_id: ControllerInstanceId,
    request_id: RequestId,
    code: PairingErrorCode,
    message: impl Into<String>,
) -> PairResult {
    if code != PairingErrorCode::AgentOffline {
        let (controllers, limits) = (&state.controllers, &mut state.pairing_limits);
        if let Some(controller) = controllers.get(&controller_id) {
            limits.failure(controller);
        }
    }
    PairResult {
        request_id,
        connection: None,
        connection_resume_token: None,
        error_code: Some(code),
        error: Some(message.into()),
    }
}

// 作为 Result::map_err 的转换函数消费错误。
#[allow(clippy::needless_pass_by_value)]
fn portal_pair_error(error: PortalError) -> (PairingErrorCode, String) {
    let code = match error {
        PortalError::Expired => PairingErrorCode::InvitationExpired,
        PortalError::Conflict => PairingErrorCode::AlreadyRedeemed,
        PortalError::Revoked | PortalError::Unauthorized | PortalError::Forbidden => {
            PairingErrorCode::AccessRevoked
        }
        PortalError::TargetMismatch => PairingErrorCode::SessionMismatch,
        PortalError::NotFound => PairingErrorCode::UnknownOrExpired,
        _ => PairingErrorCode::Rejected,
    };
    (code, error.to_string())
}

// 自动恢复阶段（携带 expected_session_id / resume_token）遇到瞬态存储故障返回可重试码，
// 避免客户端误删恢复凭据而 Relay 仍保留活槽导致永久僵尸。
fn portal_recovery_pair_error(error: PortalError, is_recovery: bool) -> (PairingErrorCode, String) {
    if is_recovery && matches!(error, PortalError::Storage) {
        return (
            PairingErrorCode::AgentOffline,
            "门户授权存储暂时不可用，请稍后重试".to_owned(),
        );
    }
    portal_pair_error(error)
}

/// 累计受管连接在“Agent 在线可恢复”期间的失联时长：Agent 离线暂停累计但不归零。
#[derive(Clone, Copy, Debug)]
pub(super) struct PortalDisconnectTracker {
    elapsed_online: time::Duration,
    ticking_since: Option<time::Instant>,
}

impl PortalDisconnectTracker {
    /// 开始计时（默认 Agent 在线；若 Agent 离线则传入 `agent_online = false` 暂停等待）。
    pub(super) fn new(now: time::Instant, agent_online: bool) -> Self {
        Self {
            elapsed_online: time::Duration::ZERO,
            ticking_since: agent_online.then_some(now),
        }
    }

    /// Agent 暂时离线时结算已累计在线失联时长并暂停计时，不重置历史累计值。
    pub(super) fn pause(&mut self, now: time::Instant) {
        if let Some(since) = self.ticking_since.take() {
            self.elapsed_online = self
                .elapsed_online
                .saturating_add(now.saturating_duration_since(since));
        }
    }

    /// Agent 恢复在线时继续从未清零的累计时长往下计时。
    pub(super) fn resume(&mut self, now: time::Instant) {
        if self.ticking_since.is_none() {
            self.ticking_since = Some(now);
        }
    }

    /// 返回当前已累计的 Agent 在线失联时长。
    pub(super) fn total_elapsed(&self, now: time::Instant) -> time::Duration {
        self.elapsed_online.saturating_add(
            self.ticking_since.map_or(time::Duration::ZERO, |since| {
                now.saturating_duration_since(since)
            }),
        )
    }

    /// 是否已达到或超过断线宽限期。
    pub(super) fn is_expired(&self, now: time::Instant, grace: time::Duration) -> bool {
        self.total_elapsed(now) >= grace
    }
}

impl Relay {
    // 重启不恢复 Controller 绑定，但仍须将未完成的管理操作同步并持久化。
    pub(super) fn reconcile_portal_admin_operations(
        &self,
        state: &mut RelayState,
    ) -> PortalResult<()> {
        for operation in self.portal_store()?.pending_admin_operations()? {
            self.synchronize_portal_admin_operation(state, operation)?;
        }
        Ok(())
    }

    /// 启动时依据持久化的登记策略（旧 AI Token 禁用状态与已吊销 MCP 安装列表）重建并补偿门户撤权，
    /// 彻底消除“禁用/吊销后门户写失败又遇 Relay 重启”导致的旧授权死灰复燃风险。
    /// 若登记库本身读取失败，拒绝带病启动，绝不猜测策略去误关合法连接。
    pub(super) fn reconcile_portal_enrollment_revocations_locked(
        &self,
        state: &mut RelayState,
    ) -> anyhow::Result<()> {
        let (Some(enrollment), Some(portal)) = (
            self.enrollment_store.as_deref(),
            self.portal_store.as_deref(),
        ) else {
            return Ok(());
        };
        let legacy_disabled = !enrollment
            .allow_legacy_token()
            .context("启动读取旧 AI Token 策略失败，拒绝在策略未知时继续启动")?;
        let revoked_installations: BTreeSet<Uuid> = enrollment
            .list_clients()
            .context("启动读取已吊销 MCP 安装列表失败，拒绝在撤销状态未知时继续启动")?
            .into_iter()
            .filter(|client| client.revoked)
            .map(|client| client.installation_id)
            .collect();
        let actives = match portal.active_connections() {
            Ok(actives) => actives,
            Err(error) => {
                if legacy_disabled {
                    state.portal_revoke_legacy_pending = true;
                }
                for installation_id in revoked_installations {
                    state.portal_revoked_installations.insert(installation_id);
                }
                warn!(error = %error, "启动读取活动门户连接失败，已登记撤权补偿等待后台对账");
                return Ok(());
            }
        };
        let mut need_legacy_close = false;
        let mut pending_installs = BTreeSet::new();
        for conn in &actives {
            state.portal_active_by_agent.insert(
                conn.target.agent_id,
                (
                    conn.target.boot_id,
                    conn.target.session_id,
                    conn.connection_id,
                ),
            );
            match conn.consumer.installation_id {
                None if legacy_disabled => need_legacy_close = true,
                Some(id) if revoked_installations.contains(&id) => {
                    pending_installs.insert(id);
                }
                _ => {}
            }
        }
        let mut needs_persist = false;
        if need_legacy_close {
            match portal.close_active_legacy() {
                Ok(closed) => {
                    state.portal_revoke_legacy_pending = false;
                    if !closed.is_empty() {
                        self.finalize_reclaimed_portal_connections_locked(state, &closed, true);
                        needs_persist = true;
                    }
                }
                Err(error) => {
                    state.portal_revoke_legacy_pending = true;
                    warn!(error = %error, "启动补救关闭旧 AI Token 门户连接失败，将在后台继续重试");
                }
            }
        }
        for installation_id in pending_installs {
            match portal.close_active_for_installation(installation_id) {
                Ok(closed) => {
                    state.portal_revoked_installations.remove(&installation_id);
                    if !closed.is_empty() {
                        self.finalize_reclaimed_portal_connections_locked(state, &closed, true);
                        needs_persist = true;
                    }
                }
                Err(error) => {
                    state.portal_revoked_installations.insert(installation_id);
                    warn!(error = %error, "启动补救关闭已吊销 MCP 安装门户连接失败，将在后台继续重试");
                }
            }
        }
        if needs_persist && let Err(error) = self.persist_state_locked(state) {
            state.state_dirty = true;
            warn!(error = %error, "启动补救门户撤权后持久化状态文件失败，将在后续周期补写");
        }
        Ok(())
    }

    fn synchronize_portal_admin_operation(
        &self,
        state: &mut RelayState,
        operation: AdminOperation,
    ) -> PortalResult<AdminOperation> {
        if operation.state == "completed" {
            return Ok(operation);
        }
        // pending 期间存储层拒绝该目标的新授权，重试可按准确 target 清理。
        let targets = state
            .agents
            .iter()
            .filter(|(_, agent)| {
                agent
                    .managed_target_id
                    .as_ref()
                    .is_some_and(|target| operation.affected_target_ids.contains(target))
            })
            .map(|(id, agent)| (*id, agent.session_id))
            .collect::<Vec<_>>();
        for (agent_id, session) in targets {
            end_managed_session(state, session, self.tool_telemetry());
            if let Some(agent) = state.agents.get_mut(&agent_id) {
                agent.session_id = SessionId::new();
            }
        }
        self.persist_state_locked(state)
            .map_err(|_| PortalError::Storage)?;
        self.portal_store()?
            .complete_admin_operation(operation.operation_id)
    }

    /// 管理员读取主体的当前白名单、修订号和撤销状态。
    pub(crate) async fn portal_get_principal(&self, id: Uuid) -> PortalResult<Principal> {
        let _state = self.state.lock().await;
        self.portal_store()?.get_principal(id)
    }

    /// 管理员按准确目标读取资产，不返回登记凭据。
    pub(crate) async fn portal_get_asset(&self, target_id: &str) -> PortalResult<Asset> {
        let _state = self.state.lock().await;
        self.portal_store()?.get_asset(target_id)
    }

    /// 原子增删白名单，再完成相应目标的运行态撤权。
    pub(crate) async fn portal_update_principal_assets(
        &self,
        id: Uuid,
        request: UpdatePrincipalAssetsRequest,
        actor: &str,
    ) -> PortalResult<AdminOperation> {
        let mut state = self.state.lock().await;
        let operation = self
            .portal_store()?
            .update_principal_assets(id, request, actor)?;
        let result = self.synchronize_portal_admin_operation(&mut state, operation);
        if let Err(error) = &result {
            let _ = self.portal_store()?.record_admin_failure(
                actor,
                "update_principal_assets",
                &id.to_string(),
                error,
            );
        }
        result
    }

    /// 迁移准确目标的归属并清理旧控制会话，保持 Agent 传输身份。
    pub(crate) async fn portal_transfer_asset(
        &self,
        target_id: &str,
        request: TransferAssetRequest,
        actor: &str,
    ) -> PortalResult<AdminOperation> {
        let mut state = self.state.lock().await;
        let operation = self
            .portal_store()?
            .transfer_asset(target_id, request, actor)?;
        let result = self.synchronize_portal_admin_operation(&mut state, operation);
        if let Err(error) = &result {
            let _ = self.portal_store()?.record_admin_failure(
                actor,
                "transfer_asset",
                target_id,
                error,
            );
        }
        result
    }

    /// 查询原管理操作的同步状态和前后快照。
    pub(crate) async fn portal_admin_operation(&self, id: Uuid) -> PortalResult<AdminOperation> {
        let _state = self.state.lock().await;
        self.portal_store()?.admin_operation(id)
    }

    /// 读取脱敏的门户管理员审计记录。
    pub(crate) async fn portal_admin_audit(
        &self,
        limit: usize,
    ) -> PortalResult<Vec<PortalAdminAuditEvent>> {
        let _state = self.state.lock().await;
        self.portal_store()?.admin_audit(limit)
    }

    /// 为已认证管理入口记录未通过请求校验的脱敏失败事件。
    pub(crate) async fn portal_record_admin_failure(
        &self,
        actor: &str,
        kind: &str,
        resource: &str,
        error: &PortalError,
    ) -> PortalResult<()> {
        let _state = self.state.lock().await;
        self.portal_store()?
            .record_admin_failure(actor, kind, resource, error)
    }

    // 新启动登记若曾在跨存储边界中断，同启动重试仍须收敛旧门户状态。
    pub(super) fn reconcile_managed_boot(
        &self,
        agent_id: AgentInstanceId,
        boot_id: super::AgentBootId,
    ) -> anyhow::Result<()> {
        let store = self.portal_store()?;
        let asset = store
            .asset_for_agent(agent_id)?
            .context("受管资产登记不存在")?;
        // Agent 身份恢复不依赖门户 ACL；撤权后仍需清理旧 boot 的控制授权。
        let status = store.target_status(&asset.target_id, Utc::now())?;
        let stale = status
            .connection
            .is_some_and(|connection| connection.target.boot_id != boot_id)
            || status
                .invitation
                .is_some_and(|invitation| invitation.target.boot_id != boot_id);
        if stale {
            store.close_target(&asset.target_id)?;
        }
        Ok(())
    }

    /// 调用方先验证绑定归属；持久撤销成功后才清理运行态。
    /// 在混合受管模式下仅关闭通道 2（门户控制），不中断通道 1（原生 MCP）与通道 3（人工桌面）。
    pub(super) fn close_managed_target(
        &self,
        state: &mut RelayState,
        session: SessionId,
    ) -> PortalResult<()> {
        let (target_id, hybrid) = state
            .agents
            .values()
            .find(|agent| agent.session_id == session)
            .and_then(|agent| {
                agent
                    .managed_target_id
                    .clone()
                    .map(|id| (id, agent.hello.pairing_mode == PairingMode::HybridManaged))
            })
            .ok_or(PortalError::NotFound)?;
        let closed = self.portal_store()?.close_target(&target_id)?;
        for connection in &closed {
            state.portal_disconnects.remove(&connection.connection_id);
            state.portal_force_close.remove(&connection.connection_id);
        }
        if hybrid {
            let reason = "受管远程访问已结束，请重新取得控制码";
            for connection in &closed {
                self.finish_closed_portal_connection(state, connection, reason);
            }
        } else {
            tcp::close_session(state, session, "受管远程访问已结束，请重新取得控制码");
            end_managed_session(state, session, self.tool_telemetry());
            if let Some(agent) = state
                .agents
                .values_mut()
                .find(|agent| agent.session_id == session)
            {
                agent.session_id = SessionId::new();
            }
        }
        if let Err(error) = self.persist_state_locked(state) {
            state.state_dirty = true;
            warn!(error = %error, "close_managed_target 后持久化状态文件失败");
            return Err(PortalError::Storage);
        }
        Ok(())
    }
}

/// 未绑槽受管门户连接兜底释放的判定结果。
pub(super) enum UnreboundPortalRelease {
    /// 命中并成功关闭当前控制端名下的受管门户连接。
    Closed,
    /// 该会话存在归属其他控制端的活动受管门户连接，拒绝越权释放与伪成功。
    OwnedByOther,
    /// 当前会话无活动受管门户连接，可回落到普通绑定释放逻辑。
    NotApplicable,
}

impl Relay {
    /// 按精确门户连接标识关闭活动授权并清理运行态，不误伤同目标的新邀请或其他通道。
    pub(super) fn close_managed_connection_by_id(
        &self,
        state: &mut RelayState,
        connection_id: Uuid,
    ) -> PortalResult<()> {
        let closed = self.portal_store()?.close_connection_by_id(connection_id)?;
        state.portal_disconnects.remove(&connection_id);
        state.portal_force_close.remove(&connection_id);
        if let Some(connection) = closed {
            self.finish_closed_portal_connection(
                state,
                &connection,
                "受管远程访问已结束，请重新取得控制码",
            );
            if let Err(error) = self.persist_state_locked(state) {
                state.state_dirty = true;
                warn!(error = %error, "关闭受管门户连接后持久化状态文件失败");
                return Err(PortalError::Storage);
            }
        }
        Ok(())
    }

    /// 在受管会话尚未完成重连绑槽时，按精确消费者身份兜底释放对应门户连接。
    pub(super) fn release_unrebound_portal_connection_locked(
        &self,
        state: &mut RelayState,
        session_id: SessionId,
        controller_id: ControllerInstanceId,
        controller: &ControllerRecord,
    ) -> PortalResult<UnreboundPortalRelease> {
        let Some(target_id) = state
            .agents
            .values()
            .find(|agent| agent.session_id == session_id)
            .and_then(|agent| agent.managed_target_id.clone())
        else {
            return Ok(UnreboundPortalRelease::NotApplicable);
        };
        let Some(active) = self
            .portal_store()?
            .active_connection_for_target(&target_id)?
        else {
            return Ok(UnreboundPortalRelease::NotApplicable);
        };
        if active.target.session_id != session_id {
            return Ok(UnreboundPortalRelease::NotApplicable);
        }
        let identity = consumer(controller_id, controller);
        if active.consumer != identity {
            return Ok(UnreboundPortalRelease::OwnedByOther);
        }
        if let Err(error) = self.close_managed_connection_by_id(state, active.connection_id) {
            // 首次关闭写库失败时登记 0 秒强制补救，防止孤儿或退出释放漏关。
            state.portal_force_close.insert(active.connection_id);
            return Err(error);
        }
        Ok(UnreboundPortalRelease::Closed)
    }

    /// 仅在自动恢复失败明确归属于当前已绑定的 `PortalAi` 受管连接（且非限流/格式/模式错误、
    /// 也非已过时的旧连接恢复包或伪造令牌）时返回应摘除的 `connection_id`，绝不误伤 `NativeAi`、`Human` 或新换绑的门户连接。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn should_detach_portal_slot_on_recovery_failure(
        &self,
        state: &RelayState,
        expected_session: SessionId,
        controller_id: ControllerInstanceId,
        controller_generation: u64,
        request: &PairRequest,
        code: PairingErrorCode,
        now_instant: time::Instant,
    ) -> Option<Uuid> {
        if !matches!(
            code,
            PairingErrorCode::SessionEnded
                | PairingErrorCode::SessionMismatch
                | PairingErrorCode::AccessRevoked
        ) {
            return None;
        }
        let token = request.connection_resume_token.as_deref()?;
        let bindings = state.session_bindings.get(&expected_session)?;
        if bindings.slot_for_controller(controller_id, controller_generation)
            != Some(BindingSlot::PortalAi)
        {
            return None;
        }
        let current_conn_id = bindings.managed_connection_id?;
        let store = self.portal_store.as_deref()?;
        if let Ok(token_conn) = store.connection_for_token(token) {
            // 请求明确定位到了某条历史连接：只有它正好就是当前绑定的连接才允许摘槽。
            (token_conn.connection_id == current_conn_id).then_some(current_conn_id)
        } else {
            // 令牌未知/无法解析时，仅当当前绑定的连接在存储或目标会话侧本身已失效才允许摘槽，
            // 防止伪造或旧令牌踢掉同一会话上仍合法活跃的新门户连接。
            let Some(agent) = state
                .agents
                .values()
                .find(|agent| agent.session_id == expected_session)
            else {
                return Some(current_conn_id);
            };
            let Some(target_id) = agent.managed_target_id.as_deref() else {
                return Some(current_conn_id);
            };
            match store.active_connection_for_target(target_id) {
                Ok(Some(active))
                    if active.connection_id == current_conn_id
                        && active.target.session_id == expected_session
                        && active.target.boot_id == agent.hello.boot_id
                        && !self.is_portal_connection_revoked_or_expired(
                            state,
                            &active,
                            now_instant,
                        ) =>
                {
                    None
                }
                Ok(_) => Some(current_conn_id),
                Err(_) => None,
            }
        }
    }

    fn portal_store(&self) -> PortalResult<&PortalStore> {
        self.portal_store.as_deref().ok_or(PortalError::Storage)
    }

    pub(super) fn validate_managed_agent(
        &self,
        hello: &AgentHello,
    ) -> anyhow::Result<Option<String>> {
        if hello.pairing_mode == PairingMode::Unknown {
            bail!("Agent 配对模式未知");
        }
        if hello.pairing_mode == PairingMode::LongPerBoot
            && hello.protocol_version != remoteops_protocol::BRIDGE_PROTOCOL_VERSION
        {
            bail!("长授权码要求协议 22");
        }
        if let Some(context) = &hello.target_context {
            context.validate().map_err(anyhow::Error::msg)?;
        }
        let registered = self
            .portal_store
            .as_deref()
            .map(|store| store.asset_for_agent(hello.agent_instance_id))
            .transpose()?
            .flatten();
        if hello.pairing_mode.uses_managed_enrollment() {
            if hello.protocol_version != PROTOCOL_VERSION || hello.target_context.is_none() {
                bail!("受管 Agent 需要新版协议及目标上下文");
            }
            let enrollment = hello
                .managed_enrollment
                .as_ref()
                .context("受管 Agent 缺少部署登记凭据")?;
            let asset = self.portal_store()?.validate_agent_enrollment(
                &enrollment.target_id,
                &enrollment.token,
                hello.agent_instance_id,
            )?;
            Ok(Some(asset.target_id))
        } else {
            if registered.is_some() || hello.managed_enrollment.is_some() {
                bail!("已登记的受管 Agent 不允许切换自动签码模式");
            }
            Ok(None)
        }
    }

    #[allow(clippy::too_many_lines)]
    pub(super) fn resolve_pairing_target(
        &self,
        state: &RelayState,
        controller_id: ControllerInstanceId,
        request: &PairRequest,
        now: DateTime<Utc>,
        now_instant: time::Instant,
    ) -> PairingResolution {
        let controller = active_controller(
            state,
            controller_id,
            state
                .controllers
                .get(&controller_id)
                .map_or(0, |controller| controller.connection_generation),
        )
        .ok_or((PairingErrorCode::Rejected, "控制端已经断开".to_owned()))?;
        if !state.pairing_limits.allows(controller) {
            // 受管自动恢复（携带 connection_resume_token）遇共享限流时返回旧端已支持的可重试错误码，
            // 保留限流门禁本身，同时防止客户端把短暂限流误判为终态拒绝而删凭据、导致 Relay 活槽长期占坑。
            let code = if request.connection_resume_token.is_some()
                && request.expected_session_id.is_some()
            {
                PairingErrorCode::AgentOffline
            } else {
                PairingErrorCode::Rejected
            };
            return Err((code, "配对失败次数过多，请稍后再试".into()));
        }
        if request.connection_resume_token.is_some()
            && (request.pairing_code.is_some() || request.expected_session_id.is_none())
        {
            return Err((
                PairingErrorCode::Rejected,
                "受管恢复不能提交一次码，且必须指定原会话".into(),
            ));
        }
        if request.connection_resume_token.is_none()
            && let Some(code) = &request.pairing_code
            && let Some(agent_id) = state.pairing_index.get(code)
        {
            check_expected_agent(request, *agent_id)?;
            if state.agents.get(agent_id).is_some_and(|agent| {
                agent.hello.test_key_fingerprint.is_some()
                    && agent
                        .test_pairing
                        .as_ref()
                        .is_none_or(|test| test.expires_at <= now)
            }) {
                return Err((
                    PairingErrorCode::UnknownOrExpired,
                    "测试控制码租约已经过期".into(),
                ));
            }
            return Ok((*agent_id, None, None));
        }
        if controller.protocol_version != PROTOCOL_VERSION || controller.kind != ControllerKind::Ai
        {
            return Err((
                PairingErrorCode::UnsupportedMode,
                "受管配对需要兼容的新版通用 MCP".into(),
            ));
        }
        let store = self.portal_store().map_err(|_| {
            (
                if request.expected_session_id.is_some() {
                    PairingErrorCode::SessionEnded
                } else {
                    PairingErrorCode::UnknownOrExpired
                },
                "控制码不存在或原会话已结束".into(),
            )
        })?;
        let is_recovery =
            request.connection_resume_token.is_some() || request.expected_session_id.is_some();
        let (saved, resume_connection) = if let Some(token) = &request.connection_resume_token {
            let conn = store.connection_for_token(token).map_err(|error| {
                if matches!(error, PortalError::NotFound) && request.expected_session_id.is_some() {
                    (PairingErrorCode::SessionEnded, "原会话已经结束".into())
                } else {
                    portal_recovery_pair_error(error, is_recovery)
                }
            })?;
            (conn.target, Some(conn))
        } else if let Some(code) = &request.pairing_code {
            let target = store
                .invitation_target(code.as_str(), now)
                .map_err(|error| {
                    if matches!(error, PortalError::Unauthorized) {
                        PortalError::NotFound
                    } else {
                        error
                    }
                })
                .map_err(|error| {
                    if matches!(error, PortalError::NotFound)
                        && request.expected_session_id.is_some()
                    {
                        (PairingErrorCode::SessionEnded, "原会话已经结束".into())
                    } else {
                        portal_recovery_pair_error(error, is_recovery)
                    }
                })?;
            (target, None)
        } else {
            return Err((
                PairingErrorCode::Rejected,
                "缺少控制码或连接恢复凭据".into(),
            ));
        };
        check_expected_agent(request, saved.agent_id)?;
        let agent = state
            .agents
            .get(&saved.agent_id)
            .ok_or((PairingErrorCode::SessionEnded, "受管目标当前不可用".into()))?;
        if agent.managed_target_id.is_none()
            || agent.hello.boot_id != saved.boot_id
            || agent.session_id != saved.session_id
            || request
                .expected_session_id
                .is_some_and(|session| session != saved.session_id)
        {
            return Err((
                PairingErrorCode::SessionMismatch,
                "原运行或会话已经结束".into(),
            ));
        }
        if !agent.ready || agent.sender.is_none() || !agent.lease.is_valid_at(now) {
            return Err((PairingErrorCode::AgentOffline, "受管 Agent 暂时离线".into()));
        }
        if let Some(conn) = &resume_connection
            && self.is_portal_connection_revoked_or_expired(state, conn, now_instant)
        {
            return Err((
                PairingErrorCode::AccessRevoked,
                "受管连接已超过断线恢复宽限期或凭据已撤销".into(),
            ));
        }
        if resume_connection.is_none()
            && let Some(target_id) = agent.managed_target_id.as_deref()
        {
            let active_conn = store
                .active_connection_for_target(target_id)
                .map_err(|error| portal_recovery_pair_error(error, is_recovery))?;
            if let Some(active_conn) = active_conn
                && self.is_portal_connection_revoked_or_expired(state, &active_conn, now_instant)
            {
                return Err((
                    PairingErrorCode::AccessRevoked,
                    "受管连接已超过断线恢复宽限期或凭据已撤销".into(),
                ));
            }
        }
        if let Some(bindings) = state.session_bindings.get(&agent.session_id) {
            if bindings
                .slot_for_controller_id(controller_id)
                .is_some_and(|existing_slot| existing_slot != BindingSlot::PortalAi)
            {
                return Err((
                    PairingErrorCode::Rejected,
                    "同一控制端不能在同一会话重复占用多个通道".into(),
                ));
            }
            if bindings
                .portal_ai
                .as_ref()
                .is_some_and(|binding| binding.controller_id != controller_id)
            {
                return Err((
                    PairingErrorCode::Rejected,
                    "受管目标门户通道已有其他控制连接".into(),
                ));
            }
            if bindings
                .owner_id
                .is_some_and(|bound_owner_id| bound_owner_id != controller.owner_id)
            {
                return Err((
                    PairingErrorCode::Rejected,
                    "该 Agent Session 已绑定其他 Controller Owner".into(),
                ));
            }
        }
        let identity = consumer(controller_id, controller);
        let access = if let Some(token) = &request.connection_resume_token {
            store.resume(token, identity, target(agent), now)
        } else {
            store.redeem(
                request
                    .pairing_code
                    .as_ref()
                    .expect("已经验证控制码")
                    .as_str(),
                identity,
                target(agent),
                request.request_id.as_uuid(),
                now,
            )
        }
        .map_err(|error| portal_recovery_pair_error(error, is_recovery))?;
        // 最终提交绑定前按实际返回的 connection_id 二次兜底校验，杜绝幂等分支复活已撤销/超期连接。
        let access_revoked = state.portal_force_close.contains(&access.connection_id)
            || (state.portal_revoke_legacy_pending && identity.installation_id.is_none())
            || identity
                .installation_id
                .is_some_and(|id| state.portal_revoked_installations.contains(&id))
            || state
                .portal_disconnects
                .get(&access.connection_id)
                .is_some_and(|tracker| {
                    tracker.is_expired(now_instant, self.portal_disconnect_grace)
                });
        if access_revoked {
            return Err((
                PairingErrorCode::AccessRevoked,
                "受管连接已超过断线恢复宽限期或凭据已撤销".into(),
            ));
        }
        Ok((
            saved.agent_id,
            Some(access.resume_token),
            Some(access.connection_id),
        ))
    }

    pub(super) fn managed_request_allowed(
        &self,
        state: &RelayState,
        session: SessionId,
        controller_id: ControllerInstanceId,
        generation: u64,
    ) -> bool {
        let Some(agent) = state
            .agents
            .values()
            .find(|agent| agent.session_id == session)
        else {
            return false;
        };
        let Some(controller) = active_controller(state, controller_id, generation) else {
            return false;
        };
        let (connection_id, slot) = state.session_bindings.get(&session).map_or(
            (None, BindingSlot::PortalAi),
            |bindings| {
                (
                    bindings.managed_connection_id,
                    bindings
                        .slot_for_controller(controller_id, generation)
                        .unwrap_or(BindingSlot::PortalAi),
                )
            },
        );
        portal_binding_allowed(
            self.portal_store.as_deref(),
            connection_id,
            agent,
            controller_id,
            controller,
            slot,
        )
    }

    pub(crate) async fn portal_create_principal(
        &self,
        request: CreatePrincipalRequest,
    ) -> PortalResult<CreatedPrincipal> {
        let _state = self.state.lock().await;
        self.portal_store()?.create_principal(request)
    }
    pub(crate) async fn portal_create_asset(
        &self,
        request: CreateAssetRequest,
    ) -> PortalResult<CreatedAsset> {
        let _state = self.state.lock().await;
        self.portal_store()?.create_asset(request)
    }
    pub(crate) async fn portal_claim_transferred_enrollment(
        &self,
        bearer: &str,
        target_id: &str,
    ) -> PortalResult<CreatedAsset> {
        let _state = self.state.lock().await;
        self.portal_store()?
            .claim_transferred_enrollment(bearer, target_id)
    }
    pub(crate) async fn portal_prepare_managed_enrollment(
        &self,
        bearer: &str,
        delegated_principal: Uuid,
        asset_id: &str,
    ) -> PortalResult<CreatedAsset> {
        let _state = self.state.lock().await;
        self.portal_store()?
            .prepare_managed_enrollment(bearer, delegated_principal, asset_id)
    }

    pub(crate) async fn portal_status(
        &self,
        bearer: &str,
        asset_id: &str,
    ) -> PortalResult<serde_json::Value> {
        let mut state = self.state.lock().await;
        let now_utc = Utc::now();
        let now_instant = time::Instant::now();
        let principal = self.portal_store()?.authenticate_principal(bearer)?;
        let mut status = self
            .portal_store()?
            .status(principal.principal_id, asset_id, now_utc)?;
        if let Some(connection) = status.connection.clone()
            && self.reclaim_single_expired_connection_locked(
                &mut state,
                &connection,
                now_instant,
                now_utc,
            )
        {
            status = self
                .portal_store()?
                .status(principal.principal_id, asset_id, now_utc)?;
        }
        let agent = status.asset.agent_id.and_then(|id| state.agents.get(&id));
        Ok(serde_json::json!({"schema_version":1,"asset":status.asset,
            "online":agent.is_some_and(|a| a.ready && a.sender.is_some() && a.lease.is_valid_at(now_utc)),
            "target":agent.map(target),"invitation":status.invitation,"connection":status.connection}))
    }
    #[allow(clippy::too_many_lines)]
    pub(crate) async fn portal_issue(
        &self,
        bearer: &str,
        asset_id: &str,
        request: IssueInvitationRequest,
    ) -> PortalResult<IssuedInvitation> {
        let mut state = self.state.lock().await;
        let now = Utc::now();
        let now_instant = time::Instant::now();
        let principal = self.portal_store()?.authenticate_principal(bearer)?;
        let asset = self
            .portal_store()?
            .asset_for_principal(principal.principal_id, asset_id)?;
        let agent_id = asset.agent_id.ok_or(PortalError::Conflict)?;
        if let Ok(Some(active_conn)) = self
            .portal_store()?
            .active_connection_for_target(&asset.target_id)
        {
            let _ = self.reclaim_single_expired_connection_locked(
                &mut state,
                &active_conn,
                now_instant,
                now,
            );
        }
        let agent = state.agents.get(&agent_id).ok_or(PortalError::Conflict)?;
        if agent.managed_target_id.as_deref() != Some(&asset.target_id)
            || !agent.ready
            || agent.sender.is_none()
            || !agent.lease.is_valid_at(now)
        {
            return Err(PortalError::Conflict);
        }
        let snapshot = target(agent);
        let hybrid = agent.hello.pairing_mode == PairingMode::HybridManaged;
        super::reclaim_expired_test_codes(&mut state, now);
        let reserved = state
            .pairing_index
            .keys()
            .chain(
                state
                    .agents
                    .values()
                    .filter_map(|a| a.test_pairing.as_ref().map(|t| &t.code)),
            )
            .map(|code| code.as_str().to_owned())
            .collect::<Vec<_>>();
        let issued = if hybrid {
            self.portal_store()?.issue_preserving_session(
                principal.principal_id,
                asset_id,
                snapshot,
                request,
                &reserved,
                now,
            )?
        } else {
            self.portal_store()?.issue(
                principal.principal_id,
                asset_id,
                snapshot,
                request,
                &reserved,
                now,
            )?
        };
        let previous = state
            .agents
            .get(&agent_id)
            .expect("持锁内已验证 Agent")
            .clone();
        if let Some(replaced) = &issued.replaced_connection {
            state.portal_disconnects.remove(&replaced.connection_id);
            state.portal_force_close.remove(&replaced.connection_id);
        }
        if hybrid {
            if let Some(replaced) = &issued.replaced_connection {
                self.finish_closed_portal_connection(
                    &mut state,
                    replaced,
                    "受管远程访问已被新控制码替换，请重新连接",
                );
            }
        } else {
            if previous.session_id != issued.invitation.target.session_id {
                tcp::close_session(
                    &mut state,
                    previous.session_id,
                    "受管远程访问已被新控制码替换，请重新连接",
                );
                end_managed_session(&mut state, previous.session_id, self.tool_telemetry());
            }
            let agent = state.agents.get_mut(&agent_id).expect("持锁内已验证 Agent");
            agent.session_id = issued.invitation.target.session_id;
        }
        if let Err(_error) = self.persist_state_locked(&state) {
            state.agents.insert(agent_id, previous.clone());
            if !hybrid {
                end_managed_session(&mut state, previous.session_id, self.tool_telemetry());
            }
            return Err(PortalError::Storage);
        }
        Ok(issued)
    }
    pub(crate) async fn portal_revoke_invitation(
        &self,
        bearer: &str,
        id: Uuid,
    ) -> PortalResult<InvitationSummary> {
        let _state = self.state.lock().await;
        let store = self.portal_store()?;
        let principal = store.authenticate_principal(bearer)?;
        store.revoke_invitation(principal.principal_id, id, Utc::now())
    }
    pub(crate) async fn portal_connection(
        &self,
        bearer: &str,
        id: Uuid,
    ) -> PortalResult<ConnectionSummary> {
        let _state = self.state.lock().await;
        let store = self.portal_store()?;
        let principal = store.authenticate_principal(bearer)?;
        store.connection(principal.principal_id, id)
    }
    pub(crate) async fn portal_close(
        &self,
        bearer: &str,
        id: Uuid,
        revision: Option<u64>,
    ) -> PortalResult<ConnectionSummary> {
        let mut state = self.state.lock().await;
        let principal = self.portal_store()?.authenticate_principal(bearer)?;
        let connection = self.portal_store()?.close_connection(
            principal.principal_id,
            id,
            revision,
            Utc::now(),
        )?;
        self.finish_closed_portal_connection(
            &mut state,
            &connection,
            "受管远程访问已结束，请重新取得控制码",
        );
        if let Err(error) = self.persist_state_locked(&state) {
            state.state_dirty = true;
            warn!(error = %error, "portal_close 后持久化状态文件失败");
            return Err(PortalError::Storage);
        }
        Ok(connection)
    }
    pub(crate) async fn portal_revoke_principal(
        &self,
        id: Uuid,
    ) -> PortalResult<Vec<ConnectionSummary>> {
        let mut state = self.state.lock().await;
        let connections = self.portal_store()?.revoke_principal(id)?;
        for connection in &connections {
            self.finish_closed_portal_connection(
                &mut state,
                connection,
                "受管远程访问已结束，请重新取得控制码",
            );
        }
        if let Err(error) = self.persist_state_locked(&state) {
            state.state_dirty = true;
            warn!(error = %error, "portal_revoke_principal 后持久化状态文件失败");
            return Err(PortalError::Storage);
        }
        Ok(connections)
    }

    fn is_portal_connection_revoked_or_expired(
        &self,
        state: &RelayState,
        connection: &ConnectionSummary,
        now_instant: time::Instant,
    ) -> bool {
        if state.portal_force_close.contains(&connection.connection_id) {
            return true;
        }
        if state.portal_revoke_legacy_pending && connection.consumer.installation_id.is_none() {
            return true;
        }
        if connection
            .consumer
            .installation_id
            .is_some_and(|id| state.portal_revoked_installations.contains(&id))
        {
            return true;
        }
        state
            .portal_disconnects
            .get(&connection.connection_id)
            .is_some_and(|tracker| tracker.is_expired(now_instant, self.portal_disconnect_grace))
    }

    fn connection_is_live(state: &RelayState, connection: &ConnectionSummary) -> bool {
        let session_id = connection.target.session_id;
        let Some(bindings) = state.session_bindings.get(&session_id) else {
            return false;
        };
        if bindings.managed_connection_id != Some(connection.connection_id) {
            return false;
        }
        let Some(binding) = bindings.portal_ai.as_ref() else {
            return false;
        };
        active_controller(state, binding.controller_id, binding.controller_generation)
            .is_some_and(|controller| controller.sessions.contains(&session_id))
    }

    // 仅在同 boot 且同 session 且租约仍有效时，视为 Agent 暂时离线并暂停宽限累计。
    fn agent_temporarily_offline(
        state: &RelayState,
        connection: &ConnectionSummary,
        now_utc: DateTime<Utc>,
    ) -> bool {
        state
            .agents
            .get(&connection.target.agent_id)
            .is_some_and(|agent| {
                agent.hello.boot_id == connection.target.boot_id
                    && agent.session_id == connection.target.session_id
                    && !(agent.ready && agent.sender.is_some())
                    && agent.lease.is_valid_at(now_utc)
            })
    }

    // 按失败结束后的当前单调时钟计算退避，避免 3s SQLite busy_timeout 耗尽前两档退避。
    fn record_reconcile_backoff(state: &mut RelayState) {
        let next_delay = state
            .portal_reconcile_backoff
            .map_or(time::Duration::from_secs(1), |(_, delay)| {
                delay.saturating_mul(2).min(time::Duration::from_mins(1))
            });
        state.portal_reconcile_backoff = Some((time::Instant::now() + next_delay, next_delay));
    }

    fn finalize_reclaimed_portal_connections_locked(
        &self,
        state: &mut RelayState,
        closed: &[ConnectionSummary],
        forced: bool,
    ) {
        for conn in closed {
            let reason = if forced {
                "控制端凭据已吊销，受管远程访问已自动结束"
            } else {
                "控制端失联超过恢复宽限期，受管远程访问已自动结束"
            };
            self.finish_closed_portal_connection(state, conn, reason);
            let short_id = &conn.connection_id.to_string()[..8];
            info!(
                target_id = %conn.target_id,
                connection_prefix = short_id,
                forced,
                grace_seconds = self.portal_disconnect_grace.as_secs(),
                "已自动回收失效受管门户连接"
            );
            append_audit(
                state,
                "portal_connection_reclaimed",
                Some(conn.target_id.clone()),
                true,
                "relay",
                if forced {
                    "控制端凭据已吊销，已自动回收受管门户连接"
                } else {
                    "控制端失联超过恢复宽限期，已自动回收受管门户连接"
                },
            );
        }
    }

    /// 仅对已鉴权的单个受管目标检查是否已超过断线宽限期并懒收敛，不产生跨主体副作用。
    fn reclaim_single_expired_connection_locked(
        &self,
        state: &mut RelayState,
        connection: &ConnectionSummary,
        now_instant: time::Instant,
        now_utc: DateTime<Utc>,
    ) -> bool {
        if Self::connection_is_live(state, connection) {
            state.portal_disconnects.remove(&connection.connection_id);
            return false;
        }
        let forced = state.portal_force_close.contains(&connection.connection_id)
            || (state.portal_revoke_legacy_pending
                && connection.consumer.installation_id.is_none())
            || connection
                .consumer
                .installation_id
                .is_some_and(|id| state.portal_revoked_installations.contains(&id));
        if !forced {
            if Self::agent_temporarily_offline(state, connection, now_utc) {
                state
                    .portal_disconnects
                    .entry(connection.connection_id)
                    .and_modify(|tracker| tracker.pause(now_instant))
                    .or_insert_with(|| PortalDisconnectTracker::new(now_instant, false));
                return false;
            }
            let expired = state
                .portal_disconnects
                .get(&connection.connection_id)
                .is_some_and(|tracker| {
                    tracker.is_expired(now_instant, self.portal_disconnect_grace)
                });
            if !expired {
                return false;
            }
        }
        // SQLite 处于故障退避期时跳过懒写事务，防止密集 status 请求连续阻塞心跳。
        if state
            .portal_reconcile_backoff
            .is_some_and(|(retry_at, _)| now_instant < retry_at)
        {
            return false;
        }
        let Ok(store) = self.portal_store() else {
            return false;
        };
        let closed = match store.close_connection_by_id(connection.connection_id) {
            Ok(Some(closed)) => closed,
            Ok(None) => {
                state.portal_disconnects.remove(&connection.connection_id);
                state.portal_force_close.remove(&connection.connection_id);
                return true;
            }
            Err(error) => {
                Self::record_reconcile_backoff(state);
                warn!(
                    target_id = %connection.target_id,
                    error = %error,
                    "单目标门户连接懒回收失败，将由后台对账退避重试"
                );
                return false;
            }
        };
        self.finalize_reclaimed_portal_connections_locked(state, &[closed], forced);
        if let Err(error) = self.persist_state_locked(state) {
            state.state_dirty = true;
            warn!(error = %error, "回收门户连接后持久化状态文件失败，将在后续清理周期补写");
        }
        true
    }

    /// 在全局状态锁内执行一次纯内存单调时钟对账：常态只读零写事务，超期连接单事务批量回收并单次落盘。
    /// 任一阶段提交的关闭结果都会立即完成运行态清理与审计，避免后续阶段报错丢失前半段收尾。
    #[allow(clippy::too_many_lines)]
    pub(super) fn reconcile_portal_connections_locked(
        &self,
        state: &mut RelayState,
        now_instant: time::Instant,
        now_utc: DateTime<Utc>,
    ) {
        let Some(store) = self.portal_store.as_deref() else {
            return;
        };
        if state
            .portal_reconcile_backoff
            .is_some_and(|(retry_at, _)| now_instant < retry_at)
        {
            return;
        }
        let mut needs_persist = false;
        let finish_and_persist = |state: &mut RelayState, needs_persist: bool| {
            if needs_persist && let Err(error) = self.persist_state_locked(state) {
                state.state_dirty = true;
                warn!(error = %error, "门户连接回收后持久化状态文件失败，将在后续周期补写");
            }
        };
        if state.portal_revoke_legacy_pending {
            match store.close_active_legacy() {
                Ok(closed) => {
                    state.portal_revoke_legacy_pending = false;
                    if !closed.is_empty() {
                        self.finalize_reclaimed_portal_connections_locked(state, &closed, true);
                        needs_persist = true;
                    }
                }
                Err(error) => {
                    Self::record_reconcile_backoff(state);
                    warn!(error = %error, "补救关闭旧 AI Token 门户连接失败，已退避重试");
                    finish_and_persist(state, needs_persist);
                    return;
                }
            }
        }
        if !state.portal_revoked_installations.is_empty() {
            let pending_installs: Vec<Uuid> =
                state.portal_revoked_installations.iter().copied().collect();
            for installation_id in pending_installs {
                match store.close_active_for_installation(installation_id) {
                    Ok(closed) => {
                        state.portal_revoked_installations.remove(&installation_id);
                        if !closed.is_empty() {
                            self.finalize_reclaimed_portal_connections_locked(state, &closed, true);
                            needs_persist = true;
                        }
                    }
                    Err(error) => {
                        Self::record_reconcile_backoff(state);
                        warn!(error = %error, "补救关闭已吊销 MCP 安装门户连接失败，已退避重试");
                        finish_and_persist(state, needs_persist);
                        return;
                    }
                }
            }
        }
        let actives = match store.active_connections() {
            Ok(actives) => actives,
            Err(error) => {
                Self::record_reconcile_backoff(state);
                warn!(error = %error, "门户连接对账读取失败，已退避重试");
                finish_and_persist(state, needs_persist);
                return;
            }
        };
        let live_connection_ids: BTreeSet<Uuid> = state
            .session_bindings
            .iter()
            .filter_map(|(&session_id, bindings)| {
                let binding = bindings.portal_ai.as_ref()?;
                let connection_id = bindings.managed_connection_id?;
                let controller =
                    active_controller(state, binding.controller_id, binding.controller_generation)?;
                controller
                    .sessions
                    .contains(&session_id)
                    .then_some(connection_id)
            })
            .collect();
        let mut active_ids = BTreeSet::new();
        let mut to_close_forced = Vec::new();
        let mut to_close_grace = Vec::new();
        for conn in &actives {
            active_ids.insert(conn.connection_id);
            state.portal_active_by_agent.insert(
                conn.target.agent_id,
                (
                    conn.target.boot_id,
                    conn.target.session_id,
                    conn.connection_id,
                ),
            );
            if state.portal_force_close.contains(&conn.connection_id) {
                to_close_forced.push(conn.connection_id);
                continue;
            }
            if live_connection_ids.contains(&conn.connection_id) {
                state.portal_disconnects.remove(&conn.connection_id);
                continue;
            }
            if Self::agent_temporarily_offline(state, conn, now_utc) {
                state
                    .portal_disconnects
                    .entry(conn.connection_id)
                    .and_modify(|tracker| tracker.pause(now_instant))
                    .or_insert_with(|| PortalDisconnectTracker::new(now_instant, false));
                continue;
            }
            let tracker = state
                .portal_disconnects
                .entry(conn.connection_id)
                .or_insert_with(|| PortalDisconnectTracker::new(now_instant, true));
            tracker.resume(now_instant);
            if tracker.is_expired(now_instant, self.portal_disconnect_grace) {
                to_close_grace.push(conn.connection_id);
            }
        }
        state
            .portal_disconnects
            .retain(|id, _| active_ids.contains(id));
        state
            .portal_force_close
            .retain(|id| active_ids.contains(id));
        state
            .portal_active_by_agent
            .retain(|_, (_, _, cid)| active_ids.contains(cid));
        if !to_close_forced.is_empty() {
            match store.close_connections_batch(&to_close_forced) {
                Ok(closed) => {
                    if !closed.is_empty() {
                        self.finalize_reclaimed_portal_connections_locked(state, &closed, true);
                        needs_persist = true;
                    }
                }
                Err(error) => {
                    Self::record_reconcile_backoff(state);
                    warn!(
                        count = to_close_forced.len(),
                        error = %error,
                        "批量强制关闭门户连接失败，已退避重试"
                    );
                    finish_and_persist(state, needs_persist);
                    return;
                }
            }
        }
        if !to_close_grace.is_empty() {
            match store.close_connections_batch(&to_close_grace) {
                Ok(closed) => {
                    if !closed.is_empty() {
                        self.finalize_reclaimed_portal_connections_locked(state, &closed, false);
                        needs_persist = true;
                    }
                }
                Err(error) => {
                    Self::record_reconcile_backoff(state);
                    warn!(
                        count = to_close_grace.len(),
                        error = %error,
                        "批量关闭超期门户连接失败，已退避重试"
                    );
                    finish_and_persist(state, needs_persist);
                    return;
                }
            }
        }
        state.portal_reconcile_backoff = None;
        finish_and_persist(state, needs_persist);
    }

    /// 吊销单个 MCP 安装凭据后立即关闭其全部活动门户连接；失败不向上抛错，转为 0 秒补偿重试。
    pub(super) fn revoke_portal_connections_for_installation_locked(
        &self,
        state: &mut RelayState,
        installation_id: Uuid,
        removed_portal_ids: &[Uuid],
    ) {
        let Some(store) = self.portal_store.as_deref() else {
            return;
        };
        match store.close_active_for_installation(installation_id) {
            Ok(closed) => {
                state.portal_revoked_installations.remove(&installation_id);
                for id in removed_portal_ids {
                    state.portal_disconnects.remove(id);
                    state.portal_force_close.remove(id);
                }
                if !closed.is_empty() {
                    for conn in &closed {
                        self.finish_closed_portal_connection(
                            state,
                            conn,
                            "控制端安装凭据已吊销，受管远程访问已结束",
                        );
                        append_audit(
                            state,
                            "portal_connection_reclaimed",
                            Some(conn.target_id.clone()),
                            true,
                            "relay",
                            "控制端安装凭据已吊销，已立即回收受管门户连接",
                        );
                    }
                    if let Err(error) = self.persist_state_locked(state) {
                        state.state_dirty = true;
                        warn!(error = %error, "吊销安装后持久化门户会话轮换失败，将在后续周期补写");
                    }
                }
            }
            Err(error) => {
                state.portal_revoked_installations.insert(installation_id);
                for &id in removed_portal_ids {
                    state.portal_force_close.insert(id);
                }
                warn!(
                    error = %error,
                    "吊销 MCP 安装后关闭门户连接失败，已登记 0 秒宽限补偿重试"
                );
            }
        }
    }

    /// 禁用旧共享 AI Token 后立即关闭其全部活动门户连接；失败不向上抛错，转为 0 秒补偿重试。
    pub(super) fn revoke_portal_connections_for_legacy_locked(
        &self,
        state: &mut RelayState,
        removed_portal_ids: &[Uuid],
    ) {
        let Some(store) = self.portal_store.as_deref() else {
            return;
        };
        match store.close_active_legacy() {
            Ok(closed) => {
                state.portal_revoke_legacy_pending = false;
                for id in removed_portal_ids {
                    state.portal_disconnects.remove(id);
                    state.portal_force_close.remove(id);
                }
                if !closed.is_empty() {
                    for conn in &closed {
                        self.finish_closed_portal_connection(
                            state,
                            conn,
                            "旧 AI Token 接入已禁用，受管远程访问已结束",
                        );
                        append_audit(
                            state,
                            "portal_connection_reclaimed",
                            Some(conn.target_id.clone()),
                            true,
                            "relay",
                            "旧 AI Token 接入已禁用，已立即回收受管门户连接",
                        );
                    }
                    if let Err(error) = self.persist_state_locked(state) {
                        state.state_dirty = true;
                        warn!(error = %error, "禁用旧 Token 后持久化门户会话轮换失败，将在后续周期补写");
                    }
                }
            }
            Err(error) => {
                state.portal_revoke_legacy_pending = true;
                for &id in removed_portal_ids {
                    state.portal_force_close.insert(id);
                }
                warn!(
                    error = %error,
                    "禁用旧 AI Token 后关闭门户连接失败，已登记 0 秒宽限补偿重试"
                );
            }
        }
    }

    /// 在重新放开旧 AI Token 前，无论进程是否经历过重启，只要当前处于禁用态或存在待补偿标记，
    /// 都强制与门户库完成旧 AI 连接清理，失败则拒绝重新启用。
    pub(super) fn flush_pending_legacy_portal_revocation_locked(
        &self,
        state: &mut RelayState,
        force: bool,
    ) -> PortalResult<()> {
        if !force && !state.portal_revoke_legacy_pending {
            return Ok(());
        }
        let Some(store) = self.portal_store.as_deref() else {
            state.portal_revoke_legacy_pending = false;
            return Ok(());
        };
        let closed = match store.close_active_legacy() {
            Ok(closed) => closed,
            Err(error) => {
                state.portal_revoke_legacy_pending = true;
                return Err(error);
            }
        };
        state.portal_revoke_legacy_pending = false;
        if !closed.is_empty() {
            for conn in &closed {
                self.finish_closed_portal_connection(
                    state,
                    conn,
                    "旧 AI Token 历史禁用补偿完成，受管远程访问已结束",
                );
                append_audit(
                    state,
                    "portal_connection_reclaimed",
                    Some(conn.target_id.clone()),
                    true,
                    "relay",
                    "旧 AI Token 历史禁用补偿完成，已回收受管门户连接",
                );
            }
            if let Err(error) = self.persist_state_locked(state) {
                state.state_dirty = true;
                warn!(error = %error, "旧 Token 历史补偿后持久化失败，将在后续周期补写");
            }
        }
        Ok(())
    }

    // 先撤销全部运行态，再由调用方统一持久化；单个 JSON 故障不能中止其余目标的撤权。
    pub(super) fn finish_closed_portal_connection(
        &self,
        state: &mut RelayState,
        connection: &ConnectionSummary,
        reason: &str,
    ) {
        state.portal_disconnects.remove(&connection.connection_id);
        state.portal_force_close.remove(&connection.connection_id);
        if state
            .portal_active_by_agent
            .get(&connection.target.agent_id)
            .is_some_and(|(_, _, cid)| *cid == connection.connection_id)
        {
            state
                .portal_active_by_agent
                .remove(&connection.target.agent_id);
        }
        let id = connection.target.session_id;
        let hybrid = state
            .agents
            .get(&connection.target.agent_id)
            .is_some_and(|agent| agent.hello.pairing_mode == PairingMode::HybridManaged);
        if hybrid {
            end_portal_binding_for_connection(
                state,
                id,
                connection.connection_id,
                reason,
                self.tool_telemetry(),
            );
            // 通道 2 先前断线时可能残留已死代次的审批、在途请求与 TCP 转发，在不碰通道 1/3 的前提下清理。
            let dead_controller = connection.consumer.controller_id;
            tcp::close_stale_for_controller_session(state, id, dead_controller, reason);
            let controllers = &state.controllers;
            state.approvals.retain(|_, approval| {
                approval.session_id != id
                    || approval.controller_id != dead_controller
                    || controllers
                        .get(&approval.controller_id)
                        .is_some_and(|c| c.connection_generation == approval.controller_generation)
            });
            let stale_requests: Vec<RequestId> = state
                .in_flight
                .iter()
                .filter(|(_, req)| {
                    req.session_id == id
                        && req.controller_id == dead_controller
                        && active_controller(state, req.controller_id, req.controller_generation)
                            .is_none()
                })
                .map(|(req_id, _)| *req_id)
                .collect();
            for req_id in &stale_requests {
                state.in_flight.remove(req_id);
            }
            if !stale_requests.is_empty() {
                tools::clear_requests(
                    self.tool_telemetry(),
                    &mut state.tool_state,
                    &stale_requests,
                    "access_revoked",
                    reason,
                );
            }
            return;
        }
        tcp::close_session(state, id, reason);
        end_managed_session(state, id, self.tool_telemetry());
        if let Some(agent) = state.agents.get_mut(&connection.target.agent_id)
            && agent.session_id == id
            && agent.hello.boot_id == connection.target.boot_id
        {
            agent.session_id = SessionId::new();
        }
    }
}

/// 仅在当前门户槽位精确匹配 `expected_connection_id` 时关闭通道 2（OpsCenter 门户控制通道），
/// 绝不误伤同会话的通道 1（原生 MCP）、通道 3（人工桌面）或后续新接入的通道 2 连接。
pub(super) fn end_portal_binding_for_connection(
    state: &mut RelayState,
    session: SessionId,
    expected_connection_id: Uuid,
    reason: &str,
    tool_telemetry: Option<&tools::ToolTelemetryRuntime>,
) {
    let matches = state
        .session_bindings
        .get(&session)
        .is_some_and(|bindings| bindings.managed_connection_id == Some(expected_connection_id));
    if !matches {
        return;
    }
    let removed = state
        .session_bindings
        .get_mut(&session)
        .and_then(|bindings| {
            bindings.managed_connection_id = None;
            bindings.suspended_portal_ai_control_state = TakeoverSuspension::None;
            bindings.portal_ai.take()
        });
    if state
        .session_bindings
        .get(&session)
        .is_some_and(super::SessionBindings::is_empty)
    {
        state.session_bindings.remove(&session);
    }
    let Some(binding) = removed else {
        return;
    };
    if let Some(agent_sender) = state
        .agents
        .values()
        .find(|agent| agent.session_id == session && agent.ready)
        .and_then(|agent| agent.sender.clone())
    {
        let _ = agent_sender.send(WireMessage::ControllerBindingRevoked {
            session_id: session,
            binding_token: binding.binding_token.clone(),
        });
    }
    if let Some(controller) = state.controllers.get_mut(&binding.controller_id)
        && controller.connection_generation == binding.controller_generation
    {
        controller.sessions.remove(&session);
        let _ = controller.sender.send(WireMessage::ConnectionRemoved {
            session_id: session,
            reason: reason.to_owned(),
        });
    }
    tcp::close_for_binding(
        state,
        session,
        binding.controller_id,
        binding.controller_generation,
        reason,
    );
    state.approvals.retain(|_, approval| {
        approval.session_id != session
            || approval.controller_id != binding.controller_id
            || approval.controller_generation != binding.controller_generation
    });
    let removed_requests: Vec<RequestId> = state
        .in_flight
        .iter()
        .filter(|(_, request)| {
            request.session_id == session
                && request.controller_id == binding.controller_id
                && request.controller_generation == binding.controller_generation
        })
        .map(|(req_id, _)| *req_id)
        .collect();
    for req_id in &removed_requests {
        state.in_flight.remove(req_id);
    }
    if !removed_requests.is_empty() {
        tools::clear_requests(
            tool_telemetry,
            &mut state.tool_state,
            &removed_requests,
            "access_revoked",
            reason,
        );
    }
    send_session_connection_update(state, session, None);
}

pub(super) fn end_managed_session(
    state: &mut RelayState,
    session: SessionId,
    tool_telemetry: Option<&tools::ToolTelemetryRuntime>,
) {
    if let Some(bindings) = state.session_bindings.get(&session)
        && let Some(agent) = state
            .agents
            .values()
            .find(|agent| agent.session_id == session)
        && let Some(sender) = &agent.sender
    {
        for binding in bindings.all() {
            let _ = sender.send(WireMessage::ControllerBindingRevoked {
                session_id: session,
                binding_token: binding.binding_token.clone(),
            });
        }
    }
    tools::clear_session(tool_telemetry, &mut state.tool_state, session);
    end_session(state, session, "受管远程访问已结束，请重新取得控制码");
}
