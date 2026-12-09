//! 受管目标的运行态与持久授权在同一 Relay 状态锁下衔接。
use super::{
    AgentHello, AgentInstanceId, AgentRecord, BTreeMap, BindingSlot, Context, ControllerInstanceId,
    ControllerKind, ControllerOwnerId, ControllerRecord, DateTime, PROTOCOL_VERSION, PairRequest,
    PairResult, PairingErrorCode, PairingMode, Path, PathBuf, PortalStore, Relay, RelayState,
    RequestId, SessionId, TakeoverSuspension, Utc, Uuid, WireMessage, active_controller, bail,
    end_session, send_session_connection_update, time,
};
use remoteops_portal::{
    AdminAuditEvent as PortalAdminAuditEvent, AdminOperation, Asset, ConnectionSummary,
    ConsumerIdentity, CreateAssetRequest, CreatePrincipalRequest, CreatedAsset, CreatedPrincipal,
    InvitationSummary, IssueInvitationRequest, IssuedInvitation, PortalError, PortalResult,
    Principal, TargetSnapshot, TransferAssetRequest, UpdatePrincipalAssetsRequest,
};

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
            end_managed_session(state, session);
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
        self.portal_store()?.close_target(&target_id)?;
        if hybrid {
            end_portal_binding(state, session, "受管远程访问已结束，请重新取得控制码");
        } else {
            end_managed_session(state, session);
            if let Some(agent) = state
                .agents
                .values_mut()
                .find(|agent| agent.session_id == session)
            {
                agent.session_id = SessionId::new();
            }
        }
        self.persist_state_locked(state)
            .map_err(|_| PortalError::Storage)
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
            return Err((
                PairingErrorCode::Rejected,
                "配对失败次数过多，请稍后再试".into(),
            ));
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
        let saved = if let Some(token) = &request.connection_resume_token {
            store.connection_target(token)
        } else if let Some(code) = &request.pairing_code {
            store
                .invitation_target(code.as_str(), now)
                .map_err(|error| {
                    if matches!(error, PortalError::Unauthorized) {
                        PortalError::NotFound
                    } else {
                        error
                    }
                })
        } else {
            return Err((
                PairingErrorCode::Rejected,
                "缺少控制码或连接恢复凭据".into(),
            ));
        }
        .map_err(|error| {
            if matches!(error, PortalError::NotFound) && request.expected_session_id.is_some() {
                (PairingErrorCode::SessionEnded, "原会话已经结束".into())
            } else {
                portal_pair_error(error)
            }
        })?;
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
        .map_err(portal_pair_error)?;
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
        let state = self.state.lock().await;
        let store = self.portal_store()?;
        let principal = store.authenticate_principal(bearer)?;
        let status = store.status(principal.principal_id, asset_id, Utc::now())?;
        let agent = status.asset.agent_id.and_then(|id| state.agents.get(&id));
        Ok(serde_json::json!({"schema_version":1,"asset":status.asset,
            "online":agent.is_some_and(|a| a.ready && a.sender.is_some() && a.lease.is_valid_at(Utc::now())),
            "target":agent.map(target),"invitation":status.invitation,"connection":status.connection}))
    }
    pub(crate) async fn portal_issue(
        &self,
        bearer: &str,
        asset_id: &str,
        request: IssueInvitationRequest,
    ) -> PortalResult<IssuedInvitation> {
        let mut state = self.state.lock().await;
        let store = self.portal_store()?;
        let principal = store.authenticate_principal(bearer)?;
        let asset = store.asset_for_principal(principal.principal_id, asset_id)?;
        let agent_id = asset.agent_id.ok_or(PortalError::Conflict)?;
        let agent = state.agents.get(&agent_id).ok_or(PortalError::Conflict)?;
        if agent.managed_target_id.as_deref() != Some(&asset.target_id)
            || !agent.ready
            || agent.sender.is_none()
            || !agent.lease.is_valid_at(Utc::now())
        {
            return Err(PortalError::Conflict);
        }
        let snapshot = target(agent);
        let hybrid = agent.hello.pairing_mode == PairingMode::HybridManaged;
        let now = Utc::now();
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
            store.issue_preserving_session(
                principal.principal_id,
                asset_id,
                snapshot,
                request,
                &reserved,
                Utc::now(),
            )?
        } else {
            store.issue(
                principal.principal_id,
                asset_id,
                snapshot,
                request,
                &reserved,
                Utc::now(),
            )?
        };
        let previous = state
            .agents
            .get(&agent_id)
            .expect("持锁内已验证 Agent")
            .clone();
        if hybrid {
            if issued.replaced_connection.is_some() {
                end_portal_binding(
                    &mut state,
                    previous.session_id,
                    "受管远程访问已被新控制码替换，请重新连接",
                );
            }
        } else {
            if previous.session_id != issued.invitation.target.session_id {
                end_managed_session(&mut state, previous.session_id);
            }
            let agent = state.agents.get_mut(&agent_id).expect("持锁内已验证 Agent");
            agent.session_id = issued.invitation.target.session_id;
        }
        if let Err(_error) = self.persist_state_locked(&state) {
            state.agents.insert(agent_id, previous.clone());
            if !hybrid {
                end_managed_session(&mut state, previous.session_id);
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
        let store = self.portal_store()?;
        let principal = store.authenticate_principal(bearer)?;
        let connection =
            store.close_connection(principal.principal_id, id, revision, Utc::now())?;
        end_managed_connection(&mut state, &connection);
        self.persist_state_locked(&state)
            .map_err(|_| PortalError::Storage)?;
        Ok(connection)
    }
    pub(crate) async fn portal_revoke_principal(
        &self,
        id: Uuid,
    ) -> PortalResult<Vec<ConnectionSummary>> {
        let mut state = self.state.lock().await;
        let connections = self.portal_store()?.revoke_principal(id)?;
        for connection in &connections {
            end_managed_connection(&mut state, connection);
        }
        self.persist_state_locked(&state)
            .map_err(|_| PortalError::Storage)?;
        Ok(connections)
    }
}

// 先撤销全部运行态，再统一持久化；单个 JSON 故障不能中止其余目标的撤权。
fn end_managed_connection(state: &mut RelayState, connection: &ConnectionSummary) {
    let id = connection.target.session_id;
    let hybrid = state
        .agents
        .get(&connection.target.agent_id)
        .is_some_and(|agent| agent.hello.pairing_mode == PairingMode::HybridManaged);
    if hybrid {
        end_portal_binding(state, id, "受管远程访问已结束，请重新取得控制码");
        return;
    }
    end_managed_session(state, id);
    if let Some(agent) = state.agents.get_mut(&connection.target.agent_id)
        && agent.session_id == id
        && agent.hello.boot_id == connection.target.boot_id
    {
        agent.session_id = SessionId::new();
    }
}

/// 仅关闭通道 2（OpsCenter 门户控制通道），保留同会话的通道 1（原生 MCP）与通道 3（人工桌面）。
pub(super) fn end_portal_binding(state: &mut RelayState, session: SessionId, reason: &str) {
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
    state.approvals.retain(|_, approval| {
        approval.session_id != session
            || approval.controller_id != binding.controller_id
            || approval.controller_generation != binding.controller_generation
    });
    state.in_flight.retain(|_, request| {
        request.session_id != session
            || request.controller_id != binding.controller_id
            || request.controller_generation != binding.controller_generation
    });
    send_session_connection_update(state, session, None);
}

pub(super) fn end_managed_session(state: &mut RelayState, session: SessionId) {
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
    end_session(state, session, "受管远程访问已结束，请重新取得控制码");
}
