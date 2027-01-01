//! 未配置 Relay 时的离线只读模式 `RemoteExecutor`。

use async_trait::async_trait;
use remoteops_autopilot_core::{
    ActionExecutionContext, ControlConfirmation, PairResult, RemoteAccessCode, RemoteActionRequest,
    RemoteActionResult, RemoteCapabilities, RemoteError, RemoteExecutor, RemoteInteractionState,
    SessionGeneration, SessionId,
};

const DEFAULT_UNAVAILABLE_REASON: &str =
    "当前服务端未配置 RemoteOps Relay，仅运行在离线只读模式，无法建立或控制远端会话";

/// 未配置 Relay 时注入给核心引擎的离线只读执行器。
///
/// - 所有配对/查询/执行接口返回受控错误（绝不 panic，驱动引擎受控转入 `Waiting(NeedAccessCode)`）；
/// - `cancel` / `emergency_stop` / `release` 一律诚实返回 [`ControlConfirmation::Uncertain`]，绝不伪报成功。
#[derive(Debug, Clone)]
pub struct UnavailableRemoteExecutor {
    // 面向审计与排障的受控原因说明。
    reason: String,
}

impl Default for UnavailableRemoteExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl UnavailableRemoteExecutor {
    /// 使用默认提示文案构造离线执行器。
    #[must_use]
    pub fn new() -> Self {
        Self {
            reason: DEFAULT_UNAVAILABLE_REASON.to_owned(),
        }
    }

    /// 使用自定义原因说明构造离线执行器。
    #[must_use]
    pub fn with_reason(reason: impl Into<String>) -> Self {
        let text = reason.into();
        Self {
            reason: if text.trim().is_empty() {
                DEFAULT_UNAVAILABLE_REASON.to_owned()
            } else {
                text
            },
        }
    }

    /// 返回当前不可用原因说明。
    #[must_use]
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

#[async_trait]
impl RemoteExecutor for UnavailableRemoteExecutor {
    fn validate_access_code(&self, _code: &RemoteAccessCode) -> Result<(), RemoteError> {
        Err(RemoteError::Transport(self.reason.clone()))
    }

    async fn pair(
        &self,
        _code: &RemoteAccessCode,
        _expected_target_id: Option<&str>,
    ) -> Result<PairResult, RemoteError> {
        Err(RemoteError::AgentOffline)
    }

    async fn capabilities(
        &self,
        _session_id: &SessionId,
        _session_generation: SessionGeneration,
    ) -> Result<RemoteCapabilities, RemoteError> {
        Err(RemoteError::AgentOffline)
    }

    async fn interaction_state(
        &self,
        _session_id: &SessionId,
        _session_generation: SessionGeneration,
    ) -> Result<RemoteInteractionState, RemoteError> {
        Err(RemoteError::AgentOffline)
    }

    async fn execute(
        &self,
        _ctx: ActionExecutionContext,
        _request: RemoteActionRequest,
    ) -> Result<RemoteActionResult, RemoteError> {
        Err(RemoteError::AgentOffline)
    }

    async fn cancel(
        &self,
        _ctx: &ActionExecutionContext,
    ) -> Result<ControlConfirmation, RemoteError> {
        Ok(ControlConfirmation::Uncertain {
            reason: self.reason.clone(),
        })
    }

    async fn emergency_stop(
        &self,
        _session_id: &SessionId,
        _session_generation: SessionGeneration,
        _reason: &str,
    ) -> Result<ControlConfirmation, RemoteError> {
        Ok(ControlConfirmation::Uncertain {
            reason: self.reason.clone(),
        })
    }

    async fn release(
        &self,
        _session_id: &SessionId,
        _session_generation: SessionGeneration,
    ) -> Result<ControlConfirmation, RemoteError> {
        Ok(ControlConfirmation::Uncertain {
            reason: self.reason.clone(),
        })
    }
}
