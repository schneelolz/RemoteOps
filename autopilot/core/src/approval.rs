//! 一次性审批模型与防重放、防跨会话复用纯校验函数。

use crate::action::ActionFingerprint;
use crate::ids::{ActionId, ApprovalId, IdempotencyKey, SessionGeneration, SessionId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 审批来源抽象。
///
/// 通过显式区分审批来源，避免核心层假设 Web 端或其他外部通道可以伪造
/// 或抢占单一的人工桌面通道槽位。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ApprovalSource {
    /// 来自桌面端人工控制器的直接确认。
    DesktopHuman,
    /// 来自经认证的人工交互通道（如已验签的 IM / 企业审批回调）。
    AuthenticatedHumanChannel {
        /// 已认证通道标识。
        channel_id: String,
    },
    /// 来自外部受信任自动化或工单审批系统。
    ExternalSystem {
        /// 外部审批系统标识。
        system_id: String,
    },
}

/// 强绑定动作、幂等键、会话代际与参数指纹的一次性审批记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRecord {
    /// 审批记录唯一标识。
    pub approval_id: ApprovalId,
    /// 被批准的目标动作 ID。
    pub action_id: ActionId,
    /// 被批准动作的幂等键。
    pub idempotency_key: IdempotencyKey,
    /// 批准时绑定的远端会话 ID。
    pub session_id: SessionId,
    /// 批准时绑定的远端会话代际号。
    pub session_generation: SessionGeneration,
    /// 批准时锁定的动作参数指纹。
    pub action_fingerprint: ActionFingerprint,
    /// 审批来源。
    pub source: ApprovalSource,
    /// 可选审批操作人或系统主体标识。
    pub approver_id: Option<String>,
    /// 审批签发时间。
    pub issued_at: DateTime<Utc>,
    /// 审批过期时间。
    pub expires_at: DateTime<Utc>,
    /// 审批消费时间；一旦消费则不可二次复用。
    pub consumed_at: Option<DateTime<Utc>>,
}

/// 执行前用于核验一次性审批的上下文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalValidationContext {
    /// 即将执行的动作 ID。
    pub action_id: ActionId,
    /// 即将执行动作的幂等键。
    pub idempotency_key: IdempotencyKey,
    /// 当前活跃远端会话 ID。
    pub session_id: SessionId,
    /// 当前活跃远端会话代际号。
    pub session_generation: SessionGeneration,
    /// 即将执行动作的参数指纹。
    pub action_fingerprint: ActionFingerprint,
    /// 核验时的当前 UTC 时间。
    pub now: DateTime<Utc>,
}

/// 一次性审批校验失败原因。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ApprovalValidationError {
    /// 审批已被消费，禁止重放。
    #[error("审批已于 {consumed_at} 被消费，禁止重复使用")]
    AlreadyConsumed {
        /// 审批首次消费时间。
        consumed_at: DateTime<Utc>,
    },
    /// 审批已超过有效期（或签发时间不早于过期时间）。
    #[error("审批已于 {expires_at} 过期（当前时间：{now}）")]
    Expired {
        /// 审批截止时间。
        expires_at: DateTime<Utc>,
        /// 当前核验时间。
        now: DateTime<Utc>,
    },
    /// 审批绑定的动作 ID 与待执行动作不一致。
    #[error("审批绑定的动作 ID（{expected}）与当前动作（{actual}）不匹配")]
    ActionMismatch {
        /// 审批绑定的动作 ID。
        expected: ActionId,
        /// 当前待执行动作 ID。
        actual: ActionId,
    },
    /// 审批绑定的幂等键不一致。
    #[error("审批绑定的幂等键（{expected}）与当前动作（{actual}）不匹配")]
    IdempotencyKeyMismatch {
        /// 审批绑定的幂等键。
        expected: IdempotencyKey,
        /// 当前待执行动作的幂等键。
        actual: IdempotencyKey,
    },
    /// 审批绑定的远端会话 ID 与当前会话不一致（防跨会话复用）。
    #[error("审批绑定的会话 ID（{expected}）与当前会话（{actual}）不匹配")]
    SessionMismatch {
        /// 审批绑定的会话 ID。
        expected: SessionId,
        /// 当前活跃会话 ID。
        actual: SessionId,
    },
    /// 审批绑定的会话代际号与当前会话代际不一致（防重连后跨代际复用）。
    #[error("审批绑定的会话代际（{expected}）与当前会话代际（{actual}）不匹配")]
    SessionGenerationMismatch {
        /// 审批绑定的会话代际号。
        expected: SessionGeneration,
        /// 当前活跃会话代际号。
        actual: SessionGeneration,
    },
    /// 审批绑定的动作指纹与待执行参数指纹不一致（防参数篡改）。
    #[error("审批绑定的动作指纹与当前待执行动作指纹不匹配")]
    FingerprintMismatch {
        /// 审批绑定的动作指纹。
        expected: ActionFingerprint,
        /// 当前动作计算出的指纹。
        actual: ActionFingerprint,
    },
}

/// 纯函数校验一次性审批记录是否合法可用。
///
/// 拦截条件包括：
/// - 已被消费（防重放）；
/// - 已过期；
/// - `action_id`、`idempotency_key`、`session_id`、`session_generation` 或 `action_fingerprint` 不匹配。
///
/// # Errors
///
/// 当任一校验条件不满足时返回对应的 [`ApprovalValidationError`]。
pub fn validate_approval(
    record: &ApprovalRecord,
    ctx: &ApprovalValidationContext,
) -> Result<(), ApprovalValidationError> {
    if let Some(consumed_at) = record.consumed_at {
        return Err(ApprovalValidationError::AlreadyConsumed { consumed_at });
    }

    if record.expires_at <= record.issued_at || ctx.now >= record.expires_at {
        return Err(ApprovalValidationError::Expired {
            expires_at: record.expires_at,
            now: ctx.now,
        });
    }

    if record.action_id != ctx.action_id {
        return Err(ApprovalValidationError::ActionMismatch {
            expected: record.action_id.clone(),
            actual: ctx.action_id.clone(),
        });
    }

    if record.idempotency_key != ctx.idempotency_key {
        return Err(ApprovalValidationError::IdempotencyKeyMismatch {
            expected: record.idempotency_key.clone(),
            actual: ctx.idempotency_key.clone(),
        });
    }

    if record.session_id != ctx.session_id {
        return Err(ApprovalValidationError::SessionMismatch {
            expected: record.session_id.clone(),
            actual: ctx.session_id.clone(),
        });
    }

    if record.session_generation != ctx.session_generation {
        return Err(ApprovalValidationError::SessionGenerationMismatch {
            expected: record.session_generation,
            actual: ctx.session_generation,
        });
    }

    if record.action_fingerprint != ctx.action_fingerprint {
        return Err(ApprovalValidationError::FingerprintMismatch {
            expected: record.action_fingerprint.clone(),
            actual: ctx.action_fingerprint.clone(),
        });
    }

    Ok(())
}

impl ApprovalRecord {
    /// 校验审批并返回标记为已消费的新审批记录副本（纯函数语义，不修改原记录）。
    ///
    /// # Errors
    ///
    /// 当审批校验失败时返回 [`ApprovalValidationError`]。
    pub fn consume(
        &self,
        ctx: &ApprovalValidationContext,
    ) -> Result<Self, ApprovalValidationError> {
        validate_approval(self, ctx)?;
        let mut consumed = self.clone();
        consumed.consumed_at = Some(ctx.now);
        Ok(consumed)
    }
}
