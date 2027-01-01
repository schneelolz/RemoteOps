//! 动作类型、动作状态机、指纹与未确认写动作核对规则。

use crate::ids::{ActionId, ApprovalId, IdempotencyKey, SessionGeneration, SessionId};
use crate::state::StateTransitionError;
use chrono::{DateTime, Utc};
use core::fmt::{self, Write as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 远端动作分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    /// 只读查询与诊断动作（不会修改远端状态）。
    ReadOnly,
    /// 后台变更动作（如执行写命令、修改配置、上传文件、重启服务）。
    WriteBackground,
    /// 交互式桌面键鼠输入动作。
    GuiInput,
}

impl ActionKind {
    /// 判断该动作是否属于可能修改远端状态的写操作。
    #[must_use]
    pub const fn is_mutating(self) -> bool {
        !matches!(self, Self::ReadOnly)
    }
}

/// 单个动作的生命周期状态机。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionStatus {
    /// 已规划待评估或待提交审批。
    Planned,
    /// 已发起审批，等待审批结果。
    PendingApproval,
    /// 已获得合法审批，准备执行。
    Approved,
    /// 审批被拒绝（终态）。
    Rejected,
    /// 正在远端执行。
    Executing,
    /// 执行成功（终态）。
    Succeeded,
    /// 执行明确失败（终态）。
    Failed,
    /// 已被取消（终态）。
    Cancelled,
    /// 断网或超时导致执行结果未知；写操作处于该状态时严禁盲目重放，必须先只读核对。
    Unknown,
}

impl ActionStatus {
    /// 校验并执行动作状态迁移。
    ///
    /// 关键不变量：
    /// - `Unknown` 不能直接迁回 `Executing`，防止对结果未知的动作盲目重放；
    /// - `Unknown` 只能经核对后收敛到 `Succeeded`、`Failed` 或 `Cancelled`；
    /// - `Rejected`、`Succeeded`、`Failed`、`Cancelled` 为终态。
    ///
    /// # Errors
    ///
    /// 当迁移非法时返回 [`StateTransitionError`]。
    pub fn transition_to(self, next: Self) -> Result<Self, StateTransitionError> {
        let allowed = matches!(
            (self, next),
            (
                Self::Planned,
                Self::PendingApproval | Self::Approved | Self::Executing | Self::Cancelled
            ) | (
                Self::PendingApproval,
                Self::Approved | Self::Rejected | Self::Cancelled
            ) | (Self::Approved, Self::Executing | Self::Cancelled)
                | (
                    Self::Executing,
                    Self::Succeeded | Self::Failed | Self::Cancelled | Self::Unknown
                )
                | (
                    Self::Unknown,
                    Self::Succeeded | Self::Failed | Self::Cancelled
                )
        );

        if allowed {
            Ok(next)
        } else {
            Err(StateTransitionError::new(
                "ActionStatus",
                format!("{self:?}"),
                format!("{next:?}"),
            ))
        }
    }

    /// 动作是否已进入终态。
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Rejected | Self::Succeeded | Self::Failed | Self::Cancelled
        )
    }
}

/// 动作指纹（SHA-256 十六进制摘要），用于将一次性审批与具体动作参数强绑定。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ActionFingerprint(String);

impl ActionFingerprint {
    /// 基于动作类型、工具名称与参数 JSON 计算确定性 SHA-256 摘要。
    #[must_use]
    pub fn compute(kind: ActionKind, tool_name: &str, canonical_payload: &str) -> Self {
        let mut hasher = Sha256::new();
        let kind_tag = match kind {
            ActionKind::ReadOnly => "read_only",
            ActionKind::WriteBackground => "write_background",
            ActionKind::GuiInput => "gui_input",
        };
        hasher.update(kind_tag.as_bytes());
        hasher.update(b"\x1f");
        hasher.update(tool_name.as_bytes());
        hasher.update(b"\x1f");
        hasher.update(canonical_payload.as_bytes());
        let digest = hasher.finalize();

        let mut hex = String::with_capacity(digest.len() * 2);
        for byte in digest {
            let _ = write!(&mut hex, "{byte:02x}");
        }
        Self(hex)
    }

    /// 从已有指纹字符串构造（例如从存储层反序列化或外部计算传入）。
    #[must_use]
    pub fn from_raw(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// 返回指纹字符串切片。
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ActionFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// 动作持久化记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionRecord {
    /// 动作唯一标识。
    pub action_id: ActionId,
    /// 动作执行幂等键。
    pub idempotency_key: IdempotencyKey,
    /// 动作类型。
    pub kind: ActionKind,
    /// 动作当前状态。
    pub status: ActionStatus,
    /// 目标工具或操作名称。
    pub tool_name: String,
    /// 脱敏后的人类可读动作摘要。
    pub summary: String,
    /// 与审批绑定的动作参数指纹。
    pub fingerprint: ActionFingerprint,
    /// 执行该动作时绑定的远端会话 ID。
    pub session_id: Option<SessionId>,
    /// 执行该动作时绑定的远端会话代际号。
    pub session_generation: Option<SessionGeneration>,
    /// 关联的一次性审批 ID（若需审批）。
    pub approval_id: Option<ApprovalId>,
    /// 创建时间。
    pub created_at: DateTime<Utc>,
    /// 最近状态更新时间。
    pub updated_at: DateTime<Utc>,
    /// 将 `Unknown` 状态收敛为终态的只读核对动作 ID。
    pub reconciled_by_action_id: Option<ActionId>,
}

impl ActionRecord {
    /// 判断该动作是否处于必须先经只读核对的状态。
    ///
    /// 当且仅当动作属于写操作（`WriteBackground` / `GuiInput`）且当前状态为 `Unknown` 时返回 `true`。
    #[must_use]
    pub const fn requires_readonly_reconciliation(&self) -> bool {
        self.kind.is_mutating() && matches!(self.status, ActionStatus::Unknown)
    }

    /// 判断该动作是否允许被自动重放。
    ///
    /// 处于 `Unknown` 态的写动作绝对禁止自动重放；仅纯只读动作在 `Unknown` 或 `Planned` 态下才允许重新执行。
    #[must_use]
    pub const fn can_auto_replay(&self) -> bool {
        if self.requires_readonly_reconciliation() {
            return false;
        }
        match self.status {
            ActionStatus::Planned => true,
            ActionStatus::Unknown => !self.kind.is_mutating(),
            ActionStatus::PendingApproval
            | ActionStatus::Approved
            | ActionStatus::Rejected
            | ActionStatus::Executing
            | ActionStatus::Succeeded
            | ActionStatus::Failed
            | ActionStatus::Cancelled => false,
        }
    }

    /// 校验并推进动作状态。
    ///
    /// # Errors
    ///
    /// 当状态迁移非法时返回 [`StateTransitionError`]。
    pub fn transition_status(
        &mut self,
        next: ActionStatus,
        updated_at: DateTime<Utc>,
    ) -> Result<(), StateTransitionError> {
        self.status = self.status.transition_to(next)?;
        self.updated_at = updated_at;
        Ok(())
    }
}

/// 检查动作列表中是否存在尚未核对的 `Unknown` 写操作。
#[must_use]
pub fn has_unreconciled_unknown_write(actions: &[ActionRecord]) -> bool {
    actions
        .iter()
        .any(ActionRecord::requires_readonly_reconciliation)
}

/// 筛选出动作列表中所有需要先行只读核对的 `Unknown` 写操作。
#[must_use]
pub fn unreconciled_unknown_writes(actions: &[ActionRecord]) -> Vec<&ActionRecord> {
    actions
        .iter()
        .filter(|action| action.requires_readonly_reconciliation())
        .collect()
}
