use super::{
    AgentInstanceId, BindingSlot, ControlBasis, ControlSource, ControlStateRequest,
    ControlStateResult, ControllerControlMode, ControllerInstanceId, ControllerKind, DefaultPolicy,
    Duration, InFlightRequest, PermissionMode, Relay, RelayState, RemoteOperation, RemoteRequest,
    RiskLevel, Sender, SessionBinding, SessionBindings, SessionControlState, SessionId,
    TakeoverSuspension, Utc, WireMessage, active_controller,
};
use std::sync::atomic::{AtomicU64, Ordering};

// 进程内唯一修订号避免同一连接解绑再配对后接受旧审批。
static NEXT_REVISION: AtomicU64 = AtomicU64::new(1);

pub(super) fn next_revision() -> u64 {
    NEXT_REVISION.fetch_add(1, Ordering::Relaxed)
}

/// 比较审批绑定及修订号，续期不改变审批身份。
pub(super) fn control_versions_match(
    left: &SessionControlState,
    right: &SessionControlState,
) -> bool {
    left.session_id == right.session_id
        && left.agent_generation == right.agent_generation
        && left.controller_id == right.controller_id
        && left.controller_generation == right.controller_generation
        && left.revision == right.revision
        && left.mode == right.mode
        && left.source == right.source
}

/// 为指定 AI 通道建立安全默认授权并应用权限上限、接管挂起与空闲失效。
#[allow(clippy::too_many_lines)]
pub(super) fn initialize_slot_state(
    bindings: &mut SessionBindings,
    slot: BindingSlot,
    session_id: SessionId,
    agent_generation: u64,
) {
    if !slot.is_ai() {
        return;
    }
    let taken_over = bindings.taken_over();
    let base_permission = bindings.base_permission_mode_for_slot(slot);
    let permission = bindings.permission_mode_for_slot(slot);
    if bindings.get_slot(slot).is_none() {
        if let Some(suspended) = bindings.suspended_state_mut(slot) {
            *suspended = TakeoverSuspension::None;
        }
        return;
    }
    let stale = bindings.get_slot(slot).is_some_and(|binding| {
        binding.control_state.as_ref().is_none_or(|current| {
            current.agent_generation != agent_generation
                || current.controller_id != binding.controller_id
                || current.controller_generation != binding.controller_generation
        })
    });
    if stale {
        if let Some(suspended) = bindings.suspended_state_mut(slot) {
            *suspended = if taken_over && base_permission != PermissionMode::ReadOnly {
                TakeoverSuspension::PairedDuringTakeover
            } else {
                TakeoverSuspension::None
            };
        }
        let binding = bindings.get_slot_mut(slot).expect("当前槽位已验证");
        binding.control_state = Some(SessionControlState {
            initialization_pending: false,
            session_id,
            agent_generation,
            controller_id: binding.controller_id,
            controller_generation: binding.controller_generation,
            revision: next_revision(),
            mode: match permission {
                PermissionMode::ReadOnly => ControllerControlMode::ReadOnly,
                PermissionMode::ApprovalRequired => ControllerControlMode::ExternalApproval,
                _ => ControllerControlMode::StepByStep,
            },
            source: None,
            expires_at: None,
        });
    }
    let (controller_id, controller_generation, current_snapshot) = {
        let binding = bindings.get_slot(slot).expect("当前槽位已验证");
        (
            binding.controller_id,
            binding.controller_generation,
            binding
                .control_state
                .as_ref()
                .expect("当前绑定已初始化")
                .clone(),
        )
    };
    if taken_over {
        if let Some(suspended) = bindings.suspended_state_mut(slot) {
            if base_permission == PermissionMode::ReadOnly {
                *suspended = TakeoverSuspension::None;
            } else if current_snapshot.mode != ControllerControlMode::ReadOnly
                && matches!(suspended, TakeoverSuspension::None)
            {
                *suspended = TakeoverSuspension::Restorable(current_snapshot);
            }
        }
    } else {
        let saved_suspension = bindings
            .suspended_state_mut(slot)
            .map(std::mem::take)
            .unwrap_or_default();
        let current = bindings
            .get_slot_mut(slot)
            .and_then(|binding| binding.control_state.as_mut())
            .expect("当前绑定已初始化");
        match saved_suspension {
            TakeoverSuspension::None => {}
            TakeoverSuspension::Restorable(saved) => {
                let same_binding = saved.session_id == session_id
                    && saved.agent_generation == agent_generation
                    && saved.controller_id == controller_id
                    && saved.controller_generation == controller_generation;
                if same_binding && current.mode == ControllerControlMode::ReadOnly {
                    match base_permission {
                        PermissionMode::ReadOnly => {}
                        PermissionMode::ApprovalRequired => {
                            current.mode = ControllerControlMode::ExternalApproval;
                            current.source = None;
                            current.expires_at = None;
                            current.initialization_pending = false;
                            current.revision = next_revision();
                        }
                        _ => {
                            current.mode = saved.mode;
                            current.source = saved.source;
                            current.expires_at = saved.expires_at;
                            current.initialization_pending = saved.initialization_pending;
                            current.revision = next_revision();
                        }
                    }
                }
            }
            TakeoverSuspension::PairedDuringTakeover => {
                if current.mode == ControllerControlMode::ReadOnly
                    && base_permission != PermissionMode::ReadOnly
                {
                    current.mode = match base_permission {
                        PermissionMode::ApprovalRequired => ControllerControlMode::ExternalApproval,
                        _ => ControllerControlMode::StepByStep,
                    };
                    current.source = None;
                    current.expires_at = None;
                    current.revision = next_revision();
                }
            }
        }
    }
    let current = bindings
        .get_slot_mut(slot)
        .and_then(|binding| binding.control_state.as_mut())
        .expect("当前绑定已初始化");
    let limited = match permission {
        PermissionMode::ReadOnly => Some(ControllerControlMode::ReadOnly),
        PermissionMode::ApprovalRequired if current.mode != ControllerControlMode::ReadOnly => {
            Some(ControllerControlMode::ExternalApproval)
        }
        _ => None,
    };
    if let Some(mode) = limited.filter(|mode| *mode != current.mode) {
        current.mode = mode;
        current.source = None;
        current.expires_at = None;
        current.revision = next_revision();
    }
    if current.mode == ControllerControlMode::FullAccess
        && current
            .expires_at
            .is_some_and(|expires| expires <= Utc::now())
    {
        current.mode = ControllerControlMode::Expired;
        current.source = None;
        current.expires_at = None;
        current.revision = next_revision();
    }
}

/// 为会话中全部 AI 通道建立或刷新安全默认授权。
pub(super) fn initialize_binding_state(
    bindings: &mut SessionBindings,
    session_id: SessionId,
    agent_generation: u64,
) {
    for slot in BindingSlot::AI_SLOTS {
        initialize_slot_state(bindings, slot, session_id, agent_generation);
    }
}

/// 人工接管或急停状态变化后同步全部 AI 通道控制状态，并向两端广播最新快照。
pub(super) fn sync_ai_control_after_takeover(state: &mut RelayState, session_id: SessionId) {
    let initializes_control = state
        .agents
        .values()
        .find(|agent| agent.session_id == session_id && agent.ready && agent.sender.is_some())
        .is_some_and(|agent| {
            agent.hello.target_context.as_ref().is_some_and(|context| {
                context.capabilities.iter().any(|capability| {
                    capability.capability == "control_initialization_v1"
                        && capability.status == remoteops_domain::CapabilityAvailability::Available
                })
            })
        });
    let mut previous_states = Vec::new();
    let mut paired_during_takeover = Vec::new();
    if let Some(bindings) = state.session_bindings.get(&session_id) {
        for slot in BindingSlot::AI_SLOTS {
            previous_states.push((
                slot,
                bindings
                    .get_slot(slot)
                    .and_then(|binding| binding.control_state.clone()),
            ));
            let was_paired_during_takeover = match slot {
                BindingSlot::NativeAi => matches!(
                    bindings.suspended_ai_control_state,
                    TakeoverSuspension::PairedDuringTakeover
                ),
                BindingSlot::PortalAi => matches!(
                    bindings.suspended_portal_ai_control_state,
                    TakeoverSuspension::PairedDuringTakeover
                ),
                BindingSlot::Human => false,
            };
            paired_during_takeover.push((slot, was_paired_during_takeover));
        }
    }
    let updated_states = refresh_all_control_states(state, session_id);
    if updated_states.is_empty() {
        return;
    }
    if initializes_control
        && let Some(bindings) = state.session_bindings.get_mut(&session_id)
        && !bindings.taken_over()
    {
        for (slot, was_paired) in paired_during_takeover {
            if was_paired
                && let Some(control_state) = bindings
                    .get_slot_mut(slot)
                    .and_then(|binding| binding.control_state.as_mut())
                && control_state.mode == ControllerControlMode::StepByStep
                && !control_state.initialization_pending
            {
                control_state.initialization_pending = true;
                control_state.revision = next_revision();
            }
        }
    }
    for (slot, _) in updated_states {
        let Some(updated) = state
            .session_bindings
            .get(&session_id)
            .and_then(|bindings| bindings.get_slot(slot))
            .and_then(|binding| binding.control_state.clone())
        else {
            continue;
        };
        let previous = previous_states
            .iter()
            .find(|(candidate, _)| *candidate == slot)
            .and_then(|(_, state)| state.as_ref());
        let changed = previous.is_none_or(|old| {
            !control_versions_match(old, &updated)
                || old.initialization_pending != updated.initialization_pending
        });
        if changed {
            broadcast_control_state(state, &updated);
        }
        if let Some(bindings) = state.session_bindings.get(&session_id)
            && let Some(ai) = bindings.get_slot(slot)
            && let Some(agent_sender) = state
                .agents
                .values()
                .find(|agent| {
                    agent.session_id == session_id
                        && agent.ready
                        && agent.connection_generation == updated.agent_generation
                })
                .and_then(|agent| agent.sender.as_ref())
        {
            let update =
                super::controller_binding(session_id, ai, bindings.permission_mode_for_slot(slot));
            let _ = agent_sender.send(WireMessage::ControllerBinding(update));
        }
    }
}

/// 刷新在线会话中指定 AI 通道的最新权威授权。
pub(super) fn refresh_control_state_for_slot(
    state: &mut RelayState,
    session_id: SessionId,
    slot: BindingSlot,
) -> Option<SessionControlState> {
    if !slot.is_ai() {
        return None;
    }
    let generation = state
        .agents
        .values()
        .find(|agent| agent.session_id == session_id && agent.ready && agent.sender.is_some())?
        .connection_generation;
    let bindings = state.session_bindings.get_mut(&session_id)?;
    initialize_slot_state(bindings, slot, session_id, generation);
    bindings.get_slot(slot)?.control_state.clone()
}

/// 刷新在线会话中全部 AI 通道的最新权威授权。
pub(super) fn refresh_all_control_states(
    state: &mut RelayState,
    session_id: SessionId,
) -> Vec<(BindingSlot, SessionControlState)> {
    let Some(generation) = state
        .agents
        .values()
        .find(|agent| agent.session_id == session_id && agent.ready && agent.sender.is_some())
        .map(|agent| agent.connection_generation)
    else {
        return Vec::new();
    };
    let Some(bindings) = state.session_bindings.get_mut(&session_id) else {
        return Vec::new();
    };
    initialize_binding_state(bindings, session_id, generation);
    BindingSlot::AI_SLOTS
        .into_iter()
        .filter_map(|slot| {
            bindings
                .get_slot(slot)
                .and_then(|binding| binding.control_state.clone())
                .map(|control_state| (slot, control_state))
        })
        .collect()
}

/// 读取在线会话的主 AI 通道权威授权（优先原生 AI，其次门户 AI）。
#[cfg(test)]
pub(super) fn refresh_control_state(
    state: &mut RelayState,
    session_id: SessionId,
) -> Option<SessionControlState> {
    let states = refresh_all_control_states(state, session_id);
    states
        .iter()
        .find(|(slot, _)| *slot == BindingSlot::NativeAi)
        .or_else(|| states.first())
        .map(|(_, control_state)| control_state.clone())
}

/// 在持有状态锁时向 Agent 与对应目标控制器广播授权快照，避免跨 AI 通道串播。
pub(super) fn broadcast_control_state(state: &RelayState, current: &SessionControlState) {
    if let Some(agent) = state.agents.values().find(|agent| {
        agent.session_id == current.session_id
            && agent.ready
            && agent.connection_generation == current.agent_generation
    }) && let Some(sender) = &agent.sender
    {
        let _ = sender.send(WireMessage::ControlStateUpdated(current.clone()));
    }
    if let Some(bindings) = state.session_bindings.get(&current.session_id) {
        for binding in bindings.all() {
            if binding.controller_kind == ControllerKind::Ai
                && binding.controller_id != current.controller_id
            {
                continue;
            }
            if let Some(controller) =
                active_controller(state, binding.controller_id, binding.controller_generation)
            {
                let _ = controller
                    .sender
                    .send(WireMessage::ControlStateUpdated(current.clone()));
            }
        }
    }
}

#[derive(Clone, Copy)]
enum RequestOrigin {
    Agent(AgentInstanceId, u64),
    Controller(ControllerInstanceId, u64),
}

impl Relay {
    /// 持久化设备授权，并在同一把状态锁下使已有自动授权及其修订号失效。
    pub(crate) async fn set_device_grant(
        &self,
        installation: uuid::Uuid,
        device: uuid::Uuid,
        enabled: bool,
    ) -> Result<bool, remoteops_enrollment_store::StoreError> {
        use remoteops_enrollment_store::StoreError;
        let mut state = self.state.lock().await;
        let agent = AgentInstanceId::from_uuid(device);
        let session = state.agents.get(&agent).map(|a| a.session_id);
        if enabled && session.is_none() {
            return Err(StoreError::InvalidInput("unknown Agent device".into()));
        }
        let changed = self
            .enrollment_store()?
            .set_device_grant(installation, device, enabled)?;
        if !enabled && let Some(session) = session {
            let matching_slots = state
                .session_bindings
                .get(&session)
                .map(|bindings| {
                    BindingSlot::AI_SLOTS
                        .into_iter()
                        .filter(|&slot| {
                            bindings.get_slot(slot).is_some_and(|b| {
                                b.installation_grant == Some(true)
                                    && active_controller(
                                        &state,
                                        b.controller_id,
                                        b.controller_generation,
                                    )
                                    .is_some_and(|c| c.installation_id == Some(installation))
                            })
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let mut to_broadcast = Vec::new();
            if !matching_slots.is_empty()
                && let Some(bindings) = state.session_bindings.get_mut(&session)
            {
                for slot in matching_slots {
                    if let Some(TakeoverSuspension::Restorable(suspended)) =
                        bindings.suspended_state_mut(slot)
                        && (suspended.source == Some(ControlSource::LocalDefault)
                            || suspended.initialization_pending)
                    {
                        if suspended.source == Some(ControlSource::LocalDefault) {
                            suspended.mode = ControllerControlMode::StepByStep;
                            suspended.source = None;
                            suspended.expires_at = None;
                        }
                        suspended.initialization_pending = false;
                    }
                    if let Some(binding) = bindings.get_slot_mut(slot) {
                        binding.installation_grant = Some(false);
                        if let Some(current) = binding.control_state.as_mut()
                            && (current.source == Some(ControlSource::LocalDefault)
                                || current.initialization_pending)
                        {
                            if current.source == Some(ControlSource::LocalDefault) {
                                current.mode = ControllerControlMode::StepByStep;
                                current.source = None;
                                current.expires_at = None;
                            }
                            current.initialization_pending = false;
                            current.revision = next_revision();
                            to_broadcast.push(current.clone());
                        }
                    }
                }
            }
            for current in to_broadcast {
                broadcast_control_state(&state, &current);
            }
        }
        if changed {
            super::append_audit(
                &mut state,
                "installation_device_grant",
                session.map(|s| s.to_string()),
                true,
                "admin",
                &format!("installation={installation} device={device} enabled={enabled}"),
            );
            let _ = self.persist_state_locked(&state);
        }
        Ok(changed)
    }

    pub(super) async fn complete_control_initialization(
        &self,
        agent_id: AgentInstanceId,
        generation: u64,
        expected: SessionControlState,
    ) {
        let mut state = self.state.lock().await;
        if !state.agents.get(&agent_id).is_some_and(|agent| {
            agent.ready
                && agent.connection_generation == generation
                && agent.session_id == expected.session_id
        }) {
            return;
        }
        let Some(slot) = state
            .session_bindings
            .get(&expected.session_id)
            .and_then(|bindings| {
                bindings.slot_for_controller(expected.controller_id, expected.controller_generation)
            })
            .filter(|slot| slot.is_ai())
        else {
            return;
        };
        let Some(current) = state
            .session_bindings
            .get_mut(&expected.session_id)
            .and_then(|bindings| bindings.get_slot_mut(slot))
            .and_then(|binding| binding.control_state.as_mut())
        else {
            return;
        };
        if !current.initialization_pending || !control_versions_match(current, &expected) {
            return;
        }
        current.initialization_pending = false;
        current.revision = next_revision();
        let current = current.clone();
        super::append_audit(
            &mut state,
            "control_initialized",
            Some(expected.session_id.to_string()),
            true,
            "agent",
            "现场默认权限核对完成，保持当前权限上限",
        );
        broadcast_control_state(&state, &current);
        let _ = self.persist_state_locked(&state);
    }

    /// 按当前 Agent 连接身份补发所有在线 AI 通道授权快照，不从心跳恢复授权。
    pub(super) async fn sync_agent_control_state(
        &self,
        agent_id: AgentInstanceId,
        generation: u64,
    ) {
        let mut state = self.state.lock().await;
        let Some(session_id) = state
            .agents
            .get(&agent_id)
            .filter(|agent| agent.ready && agent.connection_generation == generation)
            .map(|agent| agent.session_id)
        else {
            return;
        };
        for (_, current) in refresh_all_control_states(&mut state, session_id) {
            broadcast_control_state(&state, &current);
        }
    }

    /// 处理现场 Agent 发起的授权查询或变更。
    pub(super) async fn handle_agent_control_state(
        &self,
        agent: AgentInstanceId,
        generation: u64,
        request: ControlStateRequest,
        sender: &Sender,
    ) {
        self.handle_control_state(RequestOrigin::Agent(agent, generation), request, sender)
            .await;
    }

    /// 处理已绑定控制端发起的授权查询或变更。
    pub(super) async fn handle_controller_control_state(
        &self,
        controller: ControllerInstanceId,
        generation: u64,
        request: ControlStateRequest,
        sender: &Sender,
    ) {
        self.handle_control_state(
            RequestOrigin::Controller(controller, generation),
            request,
            sender,
        )
        .await;
    }

    #[allow(clippy::too_many_lines)]
    async fn handle_control_state(
        &self,
        origin: RequestOrigin,
        request: ControlStateRequest,
        sender: &Sender,
    ) {
        let mut state = self.state.lock().await;
        let target_slot = match origin {
            RequestOrigin::Agent(id, generation) => {
                let agent_ok = state.agents.get(&id).is_some_and(|agent| {
                    agent.session_id == request.session_id
                        && agent.connection_generation == generation
                        && agent.ready
                });
                if agent_ok {
                    let bindings = state.session_bindings.get(&request.session_id);
                    let resolved = request
                        .expected
                        .as_ref()
                        .and_then(|expected| {
                            bindings.and_then(|b| {
                                b.slot_for_controller(
                                    expected.controller_id,
                                    expected.controller_generation,
                                )
                            })
                        })
                        .filter(|slot| slot.is_ai())
                        .or_else(|| {
                            bindings.and_then(|b| {
                                if b.ai.is_some() {
                                    Some(BindingSlot::NativeAi)
                                } else if b.portal_ai.is_some() {
                                    Some(BindingSlot::PortalAi)
                                } else {
                                    None
                                }
                            })
                        });
                    Some(resolved)
                } else {
                    None
                }
            }
            RequestOrigin::Controller(id, generation) => {
                let owned_slot = active_controller(&state, id, generation).and_then(|controller| {
                    if !controller.sessions.contains(&request.session_id) {
                        return None;
                    }
                    state
                        .session_bindings
                        .get(&request.session_id)
                        .and_then(|bindings| {
                            bindings
                                .get_owned(controller.kind, id, generation)
                                .map(|(slot, _)| slot)
                        })
                });
                if let Some(slot) = owned_slot
                    && self.managed_request_allowed(&state, request.session_id, id, generation)
                {
                    if slot.is_ai() {
                        Some(Some(slot))
                    } else {
                        // Human 控制器仅允许只读查询 AI 状态；若指定 expected 则定位目标 AI 槽位。
                        let bindings = state.session_bindings.get(&request.session_id);
                        let queried = request
                            .expected
                            .as_ref()
                            .and_then(|expected| {
                                bindings.and_then(|b| {
                                    b.slot_for_controller(
                                        expected.controller_id,
                                        expected.controller_generation,
                                    )
                                })
                            })
                            .filter(|s| s.is_ai())
                            .or_else(|| {
                                bindings.and_then(|b| {
                                    if b.ai.is_some() {
                                        Some(BindingSlot::NativeAi)
                                    } else if b.portal_ai.is_some() {
                                        Some(BindingSlot::PortalAi)
                                    } else {
                                        None
                                    }
                                })
                            });
                        Some(queried)
                    }
                } else {
                    None
                }
            }
        };
        let Some(target_slot) = target_slot else {
            let _ = sender.send(WireMessage::ControlStateResult(ControlStateResult {
                request_id: request.request_id,
                state: None,
                error: Some("当前连接未绑定目标会话".to_owned()),
            }));
            return;
        };
        let mut current = target_slot
            .and_then(|slot| refresh_control_state_for_slot(&mut state, request.session_id, slot));
        let error = if let Some(mode) = request.mode {
            let valid_source = match origin {
                RequestOrigin::Agent(..) => matches!(
                    request.source,
                    Some(ControlSource::Local | ControlSource::LocalDefault)
                ),
                RequestOrigin::Controller(id, generation) => {
                    active_controller(&state, id, generation)
                        .is_some_and(|controller| controller.kind == ControllerKind::Ai)
                        && request.source == Some(ControlSource::Mcp)
                }
            };
            let grant_valid =
                match origin {
                    RequestOrigin::Agent(agent, _)
                        if request.source == Some(ControlSource::LocalDefault) =>
                    {
                        target_slot.is_some_and(|slot| {
                            state
                                .session_bindings
                                .get(&request.session_id)
                                .and_then(|b| b.get_slot(slot))
                                .is_some_and(|b| {
                                    (b.installation_grant.is_none()
                                        && state.agents.get(&agent).is_some_and(|a| {
                                            !super::supports_installation_grants(&a.hello)
                                        }))
                                        || (b.installation_grant == Some(true)
                                            && current
                                                .as_ref()
                                                .is_some_and(|s| s.initialization_pending)
                                            && active_controller(
                                                &state,
                                                b.controller_id,
                                                b.controller_generation,
                                            )
                                            .and_then(|c| c.installation_id)
                                            .is_some_and(|id| {
                                                self.enrollment_store()
                                                    .and_then(|store| {
                                                        store.has_device_grant(id, agent.as_uuid())
                                                    })
                                                    .unwrap_or(false)
                                            }))
                                })
                        })
                    }
                    _ => true,
                };
            if !grant_valid {
                Some("当前安装未获此设备的有效初始化授权".to_owned())
            } else if !valid_source {
                Some("授权来源与发送方身份不匹配".to_owned())
            } else if !matches!(
                mode,
                ControllerControlMode::FullAccess
                    | ControllerControlMode::StepByStep
                    | ControllerControlMode::ReadOnly
                    | ControllerControlMode::ExternalApproval
            ) {
                Some("不允许主动设置该控制模式".to_owned())
            } else if !current
                .as_ref()
                .zip(request.expected.as_ref())
                .is_some_and(|(latest, expected)| control_versions_match(latest, expected))
            {
                Some("控制授权已经变化，请刷新后重新确认".to_owned())
            } else {
                let slot = target_slot.expect("已验证目标 AI 槽位");
                let bindings = state
                    .session_bindings
                    .get_mut(&request.session_id)
                    .expect("已验证当前绑定");
                let limit = bindings.permission_mode_for_slot(slot);
                if (limit == PermissionMode::ReadOnly && mode != ControllerControlMode::ReadOnly)
                    || (limit == PermissionMode::ApprovalRequired
                        && !matches!(
                            mode,
                            ControllerControlMode::ReadOnly
                                | ControllerControlMode::ExternalApproval
                        ))
                {
                    Some("请求超出会话只读或强制审批上限".to_owned())
                } else {
                    let latest = bindings
                        .get_slot_mut(slot)
                        .and_then(|binding| binding.control_state.as_mut())
                        .expect("已验证授权快照");
                    // Repeated MCP requests cannot shorten or relabel an active local grant.
                    if mode == ControllerControlMode::FullAccess
                        && latest.mode == ControllerControlMode::FullAccess
                        && request.source == Some(ControlSource::Mcp)
                    {
                        let _ = sender.send(WireMessage::ControlStateResult(ControlStateResult {
                            request_id: request.request_id,
                            state: Some(latest.clone()),
                            error: None,
                        }));
                        return;
                    }
                    latest.mode = mode;
                    latest.initialization_pending = false;
                    latest.revision = next_revision();
                    latest.source = (mode == ControllerControlMode::FullAccess)
                        .then_some(request.source)
                        .flatten();
                    latest.expires_at = (mode == ControllerControlMode::FullAccess
                        && request.source == Some(ControlSource::Mcp))
                    .then(|| Utc::now() + Duration::hours(1));
                    current = Some(latest.clone());
                    None
                }
            }
        } else {
            current.is_none().then(|| "当前没有在线 AI 绑定".to_owned())
        };
        if request.mode.is_some() && error.is_none() {
            let summary = current.as_ref().map_or_else(String::new, |current| {
                format!(
                    "mode={:?} source={:?} revision={}",
                    current.mode, current.source, current.revision
                )
            });
            super::append_audit(
                &mut state,
                "control_mode_changed",
                Some(request.session_id.to_string()),
                true,
                match origin {
                    RequestOrigin::Agent(..) => "agent",
                    RequestOrigin::Controller(..) => "controller",
                },
                &summary,
            );
            if let Err(error) = self.persist_state_locked(&state) {
                tracing::warn!(%error, "控制权限审计持久化失败");
            }
        }
        let _ = sender.send(WireMessage::ControlStateResult(ControlStateResult {
            request_id: request.request_id,
            state: current.clone(),
            error,
        }));
        if let Some(current) = current {
            broadcast_control_state(&state, &current);
        }
    }
}

/// 上传续操作仍会写入文件，不能因策略归类为资源操作而跳过授权检查。
pub(super) fn requires_control_proof(policy: &DefaultPolicy, operation: &RemoteOperation) -> bool {
    policy.classify(operation) != RiskLevel::ReadOnly
        || matches!(
            operation,
            RemoteOperation::UploadFileChunk { .. } | RemoteOperation::CompleteUploadFile { .. }
        )
}

/// 验证 AI 修改请求的审批依据并返回派生权限。
pub(super) fn validate_control_proof(
    binding: &SessionBinding,
    limit: PermissionMode,
    request: &RemoteRequest,
) -> Result<PermissionMode, &'static str> {
    let proof = request
        .control_proof
        .as_ref()
        .ok_or("AI 修改请求缺少当前授权凭据，请升级控制端并重新确认")?;
    let current = binding
        .control_state
        .as_ref()
        .ok_or("当前连接没有有效授权状态")?;
    if current.initialization_pending {
        return Err("现场权限仍在初始化，请等待核对完成");
    }
    if !control_versions_match(current, &proof.state) {
        return Err("审批对应的控制授权已经变化，拒绝旧请求");
    }
    if limit == PermissionMode::ReadOnly || current.mode == ControllerControlMode::ReadOnly {
        return Err("当前会话仅允许只读操作");
    }
    match proof.basis {
        ControlBasis::FullAccess
            if current.mode == ControllerControlMode::FullAccess
                && current
                    .expires_at
                    .is_none_or(|expires| expires > Utc::now())
                && limit != PermissionMode::ApprovalRequired =>
        {
            Ok(PermissionMode::ControllerApproved)
        }
        ControlBasis::SingleApproval
            if matches!(
                current.mode,
                ControllerControlMode::StepByStep
                    | ControllerControlMode::Expired
                    | ControllerControlMode::FullAccess
            ) && limit != PermissionMode::ApprovalRequired =>
        {
            Ok(PermissionMode::ControllerApproved)
        }
        ControlBasis::ExternalApproval if request.approval_id.is_some() => {
            Ok(PermissionMode::ApprovalRequired)
        }
        _ => Err("当前授权模式不允许该审批依据"),
    }
}

/// 仅成功的同代次 AI 操作延长尚未失效的 MCP 授权。
pub(super) fn renew_after_success(
    state: &mut RelayState,
    completed: &InFlightRequest,
    message: &WireMessage,
) {
    if completed.controller_kind != ControllerKind::Ai {
        return;
    }
    let WireMessage::RemoteResponse(response) = message else {
        return;
    };
    if response.error_code.is_some() || response.exit_code.is_some_and(|code| code != 0) {
        return;
    }
    let Some(proof_state) = &completed.control_state else {
        return;
    };
    let Some(slot) = state
        .session_bindings
        .get(&completed.session_id)
        .and_then(|bindings| {
            bindings.slot_for_controller(completed.controller_id, completed.controller_generation)
        })
        .filter(|slot| slot.is_ai())
    else {
        return;
    };
    let Some(current) = state
        .session_bindings
        .get_mut(&completed.session_id)
        .and_then(|bindings| bindings.get_slot_mut(slot))
        .and_then(|binding| binding.control_state.as_mut())
    else {
        return;
    };
    if control_versions_match(current, proof_state)
        && current.mode == ControllerControlMode::FullAccess
        && current.source == Some(ControlSource::Mcp)
        && current
            .expires_at
            .is_some_and(|expires| expires > Utc::now())
    {
        current.expires_at = Some(Utc::now() + Duration::hours(1));
        let current = current.clone();
        broadcast_control_state(state, &current);
    }
}
