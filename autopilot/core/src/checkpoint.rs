//! 完整可恢复的 `Checkpoint` 断点快照结构。
//!
//! 结构红线：严禁在 `Checkpoint` 中存放远端控制码明文、图片二进制/Base64 原文
//! 或模型隐藏思维链推理文本。

use crate::action::{ActionFingerprint, ActionKind, ActionRecord, ActionStatus};
use crate::ids::{
    ActionId, ApprovalId, ContextSourceId, DeviceId, EventSeq, IdempotencyKey, ModelProfileId,
    Revision, RunId, SessionGeneration, SessionId, TicketId,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// 当前 `Checkpoint` 结构的默认 Schema 版本号。
pub const CHECKPOINT_SCHEMA_VERSION: u32 = 1;

/// 已验证的诊断事实摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedFact {
    /// 事实条目唯一标识。
    pub fact_id: String,
    /// 脱敏后的事实摘要文本。
    pub summary: String,
    /// 产出该事实的动作 ID（若来源于远端或上下文查询）。
    pub source_action_id: Option<ActionId>,
    /// 事实被确认的 UTC 时间。
    pub observed_at: DateTime<Utc>,
}

/// 工单累计与单轮预算消耗快照。
///
/// 费用统一使用整数微单位（如 1 USD = `1_000_000` micros），避免浮点精度误差。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetSpent {
    /// 当前执行轮次已消耗步数（续杯时可归零）。
    pub round_steps: u32,
    /// 工单历史累计总步数（永不因续杯归零）。
    pub total_steps: u32,
    /// 当前执行轮次已耗时毫秒数（续杯时可归零）。
    pub round_elapsed_ms: u64,
    /// 工单历史累计总耗时毫秒数（永不因续杯归零）。
    pub total_elapsed_ms: u64,
    /// 已确认结算的模型与执行费用（微单位）。
    pub confirmed_cost_micros: u64,
    /// 尚未最终结算的预估费用（微单位，包含调用前预估与 `UncertainBilling` 敞口）。
    pub estimated_cost_micros: u64,
    /// 连续出现相同错误签名且无进展的次数。
    pub consecutive_same_error_count: u32,
    /// 最近一次记录的错误签名。
    pub last_error_signature: Option<String>,
}

impl BudgetSpent {
    /// 返回已确认费用与待结算预估费用之和（饱和加法），用于总费用硬上限检查。
    #[must_use]
    pub const fn total_committed_cost_micros(&self) -> u64 {
        self.confirmed_cost_micros
            .saturating_add(self.estimated_cost_micros)
    }

    /// 观察到一次错误签名后返回更新后的预算状态（纯函数）。
    ///
    /// 若签名与 `last_error_signature` 相同，则连续计数递增；
    /// 若换为新错误签名，则将连续计数重置为 1 并更新签名。
    #[must_use]
    pub fn with_error_signature(&self, signature: impl Into<String>) -> Self {
        let signature = signature.into();
        let mut next = self.clone();
        if next.last_error_signature.as_deref() == Some(signature.as_str()) {
            next.consecutive_same_error_count = next.consecutive_same_error_count.saturating_add(1);
        } else {
            next.consecutive_same_error_count = 1;
            next.last_error_signature = Some(signature);
        }
        next
    }

    /// 在取得有效进展后清零连续同错计数与最近错误签名（纯函数）。
    #[must_use]
    pub fn without_error_streak(&self) -> Self {
        let mut next = self.clone();
        next.consecutive_same_error_count = 0;
        next.last_error_signature = None;
        next
    }
}

/// 保存在 `Checkpoint` 中的未决动作快照，完整保留 `Unknown` 状态与幂等键。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingActionSnapshot {
    /// 动作唯一标识。
    pub action_id: ActionId,
    /// 动作幂等键。
    pub idempotency_key: IdempotencyKey,
    /// 动作类型。
    pub kind: ActionKind,
    /// 动作当前状态（包含 `Unknown` 等未决态）。
    pub status: ActionStatus,
    /// 工具或操作名称。
    pub tool_name: String,
    /// 脱敏后的动作摘要。
    pub summary: String,
    /// 动作参数指纹。
    pub fingerprint: ActionFingerprint,
    /// 已绑定的审批 ID（如有）。
    pub approval_id: Option<ApprovalId>,
    /// 最近状态更新时间。
    pub updated_at: DateTime<Utc>,
}

impl PendingActionSnapshot {
    /// 判断该未决动作是否为必须先经只读核对的 `Unknown` 写操作。
    #[must_use]
    pub const fn requires_readonly_reconciliation(&self) -> bool {
        self.kind.is_mutating() && matches!(self.status, ActionStatus::Unknown)
    }

    /// 从完整 [`ActionRecord`] 提取未决动作快照。
    #[must_use]
    pub fn from_action_record(record: &ActionRecord) -> Self {
        Self {
            action_id: record.action_id.clone(),
            idempotency_key: record.idempotency_key.clone(),
            kind: record.kind,
            status: record.status,
            tool_name: record.tool_name.clone(),
            summary: record.summary.clone(),
            fingerprint: record.fingerprint.clone(),
            approval_id: record.approval_id.clone(),
            updated_at: record.updated_at,
        }
    }
}

/// 已选用背景知识来源的版本与分页游标引用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextRef {
    /// 背景来源唯一标识。
    pub source_id: ContextSourceId,
    /// 背景来源快照版本。
    pub version: String,
    /// 最近读取或检索的分页游标。
    pub cursor: Option<String>,
    /// 已选定或读取过的文档引用标识列表。
    pub selected_doc_refs: Vec<String>,
}

/// 工单断点恢复快照（`Checkpoint`）。
///
/// 本结构仅存储恢复运行所需的强类型状态与脱敏摘要，绝不包含：
/// - 远端控制码明文（[`crate::credentials::RemoteAccessCode`] 不实现 `Serialize`）；
/// - 截图二进制或 Base64 图像原文；
/// - 模型隐藏思维链推理文本。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    /// 快照结构 Schema 版本号。
    pub schema_version: u32,
    /// 所属工单 ID。
    pub ticket_id: TicketId,
    /// 当前执行轮次 ID。
    pub run_id: RunId,
    /// 对应的工单乐观锁版本号。
    pub revision: Revision,
    /// 对应的最新事件序号。
    pub last_event_seq: EventSeq,
    /// 当前已关联的远端目标设备 ID。
    pub target_device_id: Option<DeviceId>,
    /// 当前关联的远端会话 ID。
    pub session_id: Option<SessionId>,
    /// 当前关联的远端会话代际号。
    pub session_generation: Option<SessionGeneration>,
    /// 已验证的诊断事实摘要列表。
    pub verified_facts: Vec<VerifiedFact>,
    /// 累计步数、耗时、费用与连续同错统计。
    pub budget_spent: BudgetSpent,
    /// 尚未收敛到终态的未决动作清单（完整保留 `Unknown` 状态）。
    pub pending_actions: Vec<PendingActionSnapshot>,
    /// 已选用背景来源的版本与游标引用。
    pub context_refs: Vec<ContextRef>,
    /// 当前生效的模型配置档案 ID。
    pub active_model_profile: Option<ModelProfileId>,
    /// 快照最后更新的 UTC 时间。
    pub updated_at: DateTime<Utc>,
}

impl Checkpoint {
    /// 创建空白初始快照。
    #[must_use]
    pub const fn new(
        ticket_id: TicketId,
        run_id: RunId,
        revision: Revision,
        last_event_seq: EventSeq,
        updated_at: DateTime<Utc>,
    ) -> Self {
        Self {
            schema_version: CHECKPOINT_SCHEMA_VERSION,
            ticket_id,
            run_id,
            revision,
            last_event_seq,
            target_device_id: None,
            session_id: None,
            session_generation: None,
            verified_facts: Vec::new(),
            budget_spent: BudgetSpent {
                round_steps: 0,
                total_steps: 0,
                round_elapsed_ms: 0,
                total_elapsed_ms: 0,
                confirmed_cost_micros: 0,
                estimated_cost_micros: 0,
                consecutive_same_error_count: 0,
                last_error_signature: None,
            },
            pending_actions: Vec::new(),
            context_refs: Vec::new(),
            active_model_profile: None,
            updated_at,
        }
    }

    /// 检查快照中是否存在尚未核对的 `Unknown` 写动作。
    #[must_use]
    pub fn has_unreconciled_unknown_write(&self) -> bool {
        self.pending_actions
            .iter()
            .any(PendingActionSnapshot::requires_readonly_reconciliation)
    }

    /// 返回快照中所有需要先行只读核对的 `Unknown` 写动作。
    #[must_use]
    pub fn unreconciled_unknown_writes(&self) -> Vec<&PendingActionSnapshot> {
        self.pending_actions
            .iter()
            .filter(|action| action.requires_readonly_reconciliation())
            .collect()
    }
}
