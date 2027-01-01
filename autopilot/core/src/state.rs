//! 工单业务状态机、人工最终确认状态与解耦的远端连接状态机。

use crate::ids::{DeviceId, SessionGeneration, SessionId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 状态机非法迁移错误。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("非法状态迁移（{machine}）：不允许从 {from} 迁移到 {to}")]
pub struct StateTransitionError {
    /// 状态机名称。
    pub machine: &'static str,
    /// 当前状态描述。
    pub from: String,
    /// 目标状态描述。
    pub to: String,
}

impl StateTransitionError {
    /// 构造状态迁移错误。
    #[must_use]
    pub fn new(machine: &'static str, from: impl Into<String>, to: impl Into<String>) -> Self {
        Self {
            machine,
            from: from.into(),
            to: to.into(),
        }
    }
}

/// 工单进入等待态的具体原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitingReason {
    /// 等待用户补充问题上下文或必要信息。
    NeedInfo,
    /// 等待用户提供远端接入控制码。
    NeedAccessCode,
    /// 等待人工审批高风险或变更动作。
    NeedApproval,
    /// 等待用户从多个候选背景中确认目标项目。
    NeedContextSelection,
    /// 单轮步数或耗时触达软上限，等待用户授权续杯。
    BudgetTopUp,
    /// 已交由人工接管处理。
    HumanTakeover,
}

/// AI 侧给出的工单结案结论（独立于人工最终确认状态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseOutcome {
    /// AI 认为问题已解决。
    Resolved,
    /// AI 已完成定位并给出诊断结论（未直接修复或无需修复）。
    Diagnosed,
    /// 问题未能解决。
    Unresolved,
    /// 任务被中止（如触达硬预算上限或人工取消）。
    Aborted,
}

/// 工单业务状态机。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "state", content = "detail", rename_all = "snake_case")]
pub enum TicketStatus {
    /// 正在自动执行或推进诊断。
    Running,
    /// 暂停并等待外部输入、审批或人工接管。
    Waiting(WaitingReason),
    /// AI 侧已结束本轮工单并记录结案结论。
    Closed(CloseOutcome),
}

impl TicketStatus {
    /// 校验并执行工单状态迁移。
    ///
    /// 合法迁移规则：
    /// - `Running` -> `Waiting(_)`、`Closed(_)`；
    /// - `Waiting(a)` -> `Running`、`Closed(_)`、`Waiting(b)`（要求 `a != b`）；
    /// - `Closed(_)` 为终态，禁止直接经由常规迁移回到运行态或等待态（人工重开须走 [`Self::reopen`]）。
    ///
    /// # Errors
    ///
    /// 当迁移不在允许集合内时返回 [`StateTransitionError`]。
    pub fn transition_to(self, next: Self) -> Result<Self, StateTransitionError> {
        let allowed = match (self, next) {
            (Self::Running, Self::Waiting(_) | Self::Closed(_))
            | (Self::Waiting(_), Self::Running | Self::Closed(_)) => true,
            (Self::Waiting(from_reason), Self::Waiting(to_reason)) => from_reason != to_reason,
            (Self::Running, Self::Running) | (Self::Closed(_), _) => false,
        };

        if allowed {
            Ok(next)
        } else {
            Err(StateTransitionError::new(
                "TicketStatus",
                format!("{self:?}"),
                format!("{next:?}"),
            ))
        }
    }

    /// 显式人工重开已结案工单，使其回到 [`Self::Running`]。
    ///
    /// # Errors
    ///
    /// 当工单当前并非 [`Self::Closed`] 时返回 [`StateTransitionError`]。
    pub fn reopen(self) -> Result<Self, StateTransitionError> {
        match self {
            Self::Closed(_) => Ok(Self::Running),
            other => Err(StateTransitionError::new(
                "TicketStatus::reopen",
                format!("{other:?}"),
                format!("{:?}", Self::Running),
            )),
        }
    }

    /// 工单是否已进入结案状态。
    #[must_use]
    pub const fn is_closed(self) -> bool {
        matches!(self, Self::Closed(_))
    }
}

/// 独立于 AI 结案结论（[`CloseOutcome`]）的人工最终确认状态。
///
/// AI 标记 `CloseOutcome::Resolved` 时不会自动将其改为 `ConfirmedResolved`，
/// 必须由人工显式确认、标记未解决或重开。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HumanResolutionConfirmation {
    /// 尚未经人工最终确认。
    #[default]
    Pending,
    /// 人工确认问题已彻底解决。
    ConfirmedResolved,
    /// 人工标记问题实际未解决。
    MarkedUnresolved,
    /// 人工重开该工单。
    Reopened,
}

impl HumanResolutionConfirmation {
    /// 校验并更新人工最终确认状态。
    ///
    /// # Errors
    ///
    /// 当发生同态重复迁移时返回 [`StateTransitionError`]。
    pub fn transition_to(self, next: Self) -> Result<Self, StateTransitionError> {
        if self == next {
            return Err(StateTransitionError::new(
                "HumanResolutionConfirmation",
                format!("{self:?}"),
                format!("{next:?}"),
            ));
        }

        let allowed = matches!(
            (self, next),
            (
                Self::Pending,
                Self::ConfirmedResolved | Self::MarkedUnresolved | Self::Reopened
            ) | (
                Self::ConfirmedResolved,
                Self::MarkedUnresolved | Self::Reopened
            ) | (
                Self::MarkedUnresolved,
                Self::ConfirmedResolved | Self::Reopened
            ) | (
                Self::Reopened,
                Self::Pending | Self::ConfirmedResolved | Self::MarkedUnresolved
            )
        );

        if allowed {
            Ok(next)
        } else {
            Err(StateTransitionError::new(
                "HumanResolutionConfirmation",
                format!("{self:?}"),
                format!("{next:?}"),
            ))
        }
    }
}

/// 远端连接状态机（与工单业务状态机完全解耦）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteSessionStatus {
    /// 当前未持有远端会话。
    #[default]
    None,
    /// 正在使用接入凭据发起配对。
    Pairing,
    /// 远端会话已建立并处于活跃可用状态。
    Active,
    /// 正在向远端发送释放请求。
    Releasing,
    /// 断网或超时导致远端会话释放/存活结果未知，须核对或重试释放后才能重新配对。
    Uncertain,
}

impl RemoteSessionStatus {
    /// 校验并执行远端连接状态迁移。
    ///
    /// 合法迁移路径：
    /// - `None` -> `Pairing`
    /// - `Pairing` -> `Active` | `None` | `Uncertain`
    /// - `Active` -> `Releasing` | `None` | `Uncertain`
    /// - `Releasing` -> `None` | `Uncertain`
    /// - `Uncertain` -> `Releasing` | `None`
    ///
    /// # Errors
    ///
    /// 当迁移非法（例如未经过 `Pairing` 直接进入 `Active`，或在 `Uncertain` 下直接 `Pairing`）时返回 [`StateTransitionError`]。
    pub fn transition_to(self, next: Self) -> Result<Self, StateTransitionError> {
        let allowed = matches!(
            (self, next),
            (Self::None, Self::Pairing)
                | (Self::Pairing, Self::Active | Self::None | Self::Uncertain)
                | (Self::Active, Self::Releasing | Self::None | Self::Uncertain)
                | (Self::Releasing, Self::None | Self::Uncertain)
                | (Self::Uncertain, Self::Releasing | Self::None)
        );

        if allowed {
            Ok(next)
        } else {
            Err(StateTransitionError::new(
                "RemoteSessionStatus",
                format!("{self:?}"),
                format!("{next:?}"),
            ))
        }
    }
}

/// 远端执行通道类型。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "name", rename_all = "snake_case")]
pub enum RemoteChannelKind {
    /// 原生 AI 直连通道（例如本地 STDIO MCP / 原生控制器）。
    NativeAi,
    /// 门户或托管 AI 代理通道。
    PortalAi,
    /// 第三方自定义通道实现。
    Custom(String),
}

/// 远端会话释放结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ReleaseOutcome {
    /// 远端已明确确认释放会话。
    Confirmed,
    /// 释放请求超时或通信中断，结果未知。
    Uncertain {
        /// 结果未知的具体原因说明。
        reason: String,
    },
}

/// 远端连接持久化快照记录（与工单业务状态解耦）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSessionRecord {
    /// 当前远端连接状态。
    pub status: RemoteSessionStatus,
    /// 当前活跃或待释放的远端会话 ID。
    pub session_id: Option<SessionId>,
    /// 单调递增的会话代际号。
    pub generation: SessionGeneration,
    /// 已绑定的目标设备 ID。
    pub target_device_id: Option<DeviceId>,
    /// 当前连接所属通道类型。
    pub channel_kind: Option<RemoteChannelKind>,
    /// 最近一次成功建立连接的时间。
    pub connected_at: Option<DateTime<Utc>>,
    /// 最近一次完成或尝试释放连接的时间。
    pub released_at: Option<DateTime<Utc>>,
    /// 最近一次释放操作的结果（区分已确认与未知）。
    pub release_outcome: Option<ReleaseOutcome>,
}

impl Default for RemoteSessionRecord {
    fn default() -> Self {
        Self::disconnected()
    }
}

impl RemoteSessionRecord {
    /// 创建初始未连接状态的远端会话记录。
    #[must_use]
    pub const fn disconnected() -> Self {
        Self {
            status: RemoteSessionStatus::None,
            session_id: None,
            generation: SessionGeneration::ZERO,
            target_device_id: None,
            channel_kind: None,
            connected_at: None,
            released_at: None,
            release_outcome: None,
        }
    }

    /// 校验并更新远端连接状态。
    ///
    /// # Errors
    ///
    /// 当目标状态与当前状态不满足 [`RemoteSessionStatus::transition_to`] 约束时返回 [`StateTransitionError`]。
    pub fn transition_status(
        &mut self,
        next: RemoteSessionStatus,
    ) -> Result<(), StateTransitionError> {
        self.status = self.status.transition_to(next)?;
        Ok(())
    }

    /// 从 `None` 进入 `Pairing` 态，准备配对新会话。
    ///
    /// # Errors
    ///
    /// 当当前并非 `None` 时返回 [`StateTransitionError`]。
    pub fn begin_pairing(&mut self) -> Result<(), StateTransitionError> {
        self.transition_status(RemoteSessionStatus::Pairing)?;
        self.release_outcome = None;
        Ok(())
    }

    /// 配对成功后进入 `Active` 态并记录会话标识、代际、目标设备与通道类型。
    ///
    /// # Errors
    ///
    /// 当当前并非 `Pairing` 时返回 [`StateTransitionError`]。
    pub fn mark_active(
        &mut self,
        session_id: SessionId,
        generation: SessionGeneration,
        target_device_id: DeviceId,
        channel_kind: RemoteChannelKind,
        connected_at: DateTime<Utc>,
    ) -> Result<(), StateTransitionError> {
        self.transition_status(RemoteSessionStatus::Active)?;
        self.session_id = Some(session_id);
        self.generation = generation;
        self.target_device_id = Some(target_device_id);
        self.channel_kind = Some(channel_kind);
        self.connected_at = Some(connected_at);
        self.released_at = None;
        self.release_outcome = None;
        Ok(())
    }

    /// 开始释放当前会话（可从 `Active` 或 `Uncertain` 进入 `Releasing`）。
    ///
    /// # Errors
    ///
    /// 当当前状态不允许进入 `Releasing` 时返回 [`StateTransitionError`]。
    pub fn begin_release(&mut self) -> Result<(), StateTransitionError> {
        self.transition_status(RemoteSessionStatus::Releasing)
    }

    /// 结束释放流程并根据结果进入 `None`（已确认）或 `Uncertain`（结果未知）。
    ///
    /// # Errors
    ///
    /// 当当前并非 `Releasing` 时返回 [`StateTransitionError`]。
    pub fn finish_release(
        &mut self,
        outcome: ReleaseOutcome,
        released_at: DateTime<Utc>,
    ) -> Result<(), StateTransitionError> {
        let next = match &outcome {
            ReleaseOutcome::Confirmed => RemoteSessionStatus::None,
            ReleaseOutcome::Uncertain { .. } => RemoteSessionStatus::Uncertain,
        };
        self.transition_status(next)?;
        self.released_at = Some(released_at);
        self.release_outcome = Some(outcome);
        if next == RemoteSessionStatus::None {
            self.session_id = None;
        }
        Ok(())
    }
}
