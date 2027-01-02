//! 一次性审批模型、通用执行授权凭证（[`ExecutionGrant`]）与防重放、防跨会话复用纯校验函数。

use crate::action::ActionFingerprint;
use crate::ids::{ActionId, ApprovalId, IdempotencyKey, SessionGeneration, SessionId};
use chrono::{DateTime, Utc};
use core::fmt;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 通用执行授权依据分类（与任何具体远端传输协议解耦）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionGrantBasis {
    /// Autopilot 侧人工单次审批（对应远端逐项确认单次放行，不携带外部审批引用）。
    SingleApproval,
    /// 外部独立人工通道审批（必须携带脱敏保存的非空外部审批引用）。
    ExternalApproval,
}

/// 阶段 1 原子消费审批后签发给远端执行器的通用一次性执行凭证。
///
/// 手动实现安全 [`fmt::Debug`]，将 `external_ref` 脱敏输出为 `Some("[REDACTED]")` 或 `None`，
/// 防止外部审批引用落入明文日志。
#[derive(Clone, PartialEq, Eq)]
pub struct ExecutionGrant {
    /// 授权凭证唯一标识（对应已消费的一次性审批 ID）。
    pub grant_id: ApprovalId,
    /// 授权依据分类（单次审批或外部独立审批）。
    pub basis: ExecutionGrantBasis,
    /// 外部审批引用（`SingleApproval` 恒为 `None`，`ExternalApproval` 必须为非空引用）。
    pub external_ref: Option<String>,
    /// 批准时锁定的动作参数指纹。
    pub action_fingerprint: ActionFingerprint,
    /// 批准时绑定的远端会话 ID。
    pub session_id: SessionId,
    /// 批准时绑定的远端会话代际号。
    pub session_generation: SessionGeneration,
    /// 授权凭证截止有效期。
    pub expires_at: DateTime<Utc>,
}

impl ExecutionGrant {
    /// 构造并强校验通用一次性执行凭证。
    ///
    /// 严格不变量：
    /// - `SingleApproval` 严禁携带任何 `external_ref`；
    /// - `ExternalApproval` 必须携带非空白的 `external_ref`（首尾空白会被规范化裁剪）。
    ///
    /// # Errors
    ///
    /// 当 `basis` 与 `external_ref` 违反不变量时返回 [`ApprovalValidationError::InvalidExternalRef`]。
    pub fn new(
        grant_id: ApprovalId,
        basis: ExecutionGrantBasis,
        external_ref: Option<String>,
        action_fingerprint: ActionFingerprint,
        session_id: SessionId,
        session_generation: SessionGeneration,
        expires_at: DateTime<Utc>,
    ) -> Result<Self, ApprovalValidationError> {
        let normalized_ref = normalize_external_ref_for_basis(basis, external_ref)?;
        Ok(Self {
            grant_id,
            basis,
            external_ref: normalized_ref,
            action_fingerprint,
            session_id,
            session_generation,
            expires_at,
        })
    }

    /// 复核当前执行凭证的 `basis` 与 `external_ref` 不变量是否成立。
    ///
    /// # Errors
    ///
    /// 当 `SingleApproval` 携带了 `external_ref` 或 `ExternalApproval` 缺少非空 `external_ref` 时返回错误。
    pub fn validate_invariants(&self) -> Result<(), ApprovalValidationError> {
        let _ = normalize_external_ref_for_basis(self.basis, self.external_ref.clone())?;
        Ok(())
    }
}

impl fmt::Debug for ExecutionGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_ref = self.external_ref.as_ref().map(|_| "[REDACTED]");
        f.debug_struct("ExecutionGrant")
            .field("grant_id", &self.grant_id)
            .field("basis", &self.basis)
            .field("external_ref", &redacted_ref)
            .field("action_fingerprint", &self.action_fingerprint)
            .field("session_id", &self.session_id)
            .field("session_generation", &self.session_generation)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

fn normalize_external_ref_for_basis(
    basis: ExecutionGrantBasis,
    external_ref: Option<String>,
) -> Result<Option<String>, ApprovalValidationError> {
    match (basis, external_ref) {
        (ExecutionGrantBasis::SingleApproval, None) => Ok(None),
        (ExecutionGrantBasis::SingleApproval, Some(_)) => {
            Err(ApprovalValidationError::InvalidExternalRef {
                reason: "SingleApproval 不允许携带 external_ref".to_owned(),
            })
        }
        (ExecutionGrantBasis::ExternalApproval, Some(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Err(ApprovalValidationError::InvalidExternalRef {
                    reason: "ExternalApproval 的 external_ref 不能为空白".to_owned(),
                })
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        (ExecutionGrantBasis::ExternalApproval, None) => {
            Err(ApprovalValidationError::InvalidExternalRef {
                reason: "ExternalApproval 必须携带非空 external_ref".to_owned(),
            })
        }
    }
}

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
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// 可选外部独立人工通道审批引用（缺省为 `None`，保持与历史 JSON/SQLite 数据完全兼容）。
    #[serde(default)]
    pub external_ref: Option<String>,
    /// 审批签发时间。
    pub issued_at: DateTime<Utc>,
    /// 审批过期时间。
    pub expires_at: DateTime<Utc>,
    /// 审批消费时间；一旦消费则不可二次复用。
    pub consumed_at: Option<DateTime<Utc>>,
}

impl fmt::Debug for ApprovalRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_ref = self.external_ref.as_ref().map(|_| "[REDACTED]");
        f.debug_struct("ApprovalRecord")
            .field("approval_id", &self.approval_id)
            .field("action_id", &self.action_id)
            .field("idempotency_key", &self.idempotency_key)
            .field("session_id", &self.session_id)
            .field("session_generation", &self.session_generation)
            .field("action_fingerprint", &self.action_fingerprint)
            .field("source", &self.source)
            .field("approver_id", &self.approver_id)
            .field("external_ref", &redacted_ref)
            .field("issued_at", &self.issued_at)
            .field("expires_at", &self.expires_at)
            .field("consumed_at", &self.consumed_at)
            .finish()
    }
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
    /// 外部审批引用缺失、为空白或与授权依据不兼容。
    #[error("外部审批引用无效：{reason}")]
    InvalidExternalRef {
        /// 脱敏后的校验失败原因（绝不含原始引用明文）。
        reason: String,
    },
}

/// 纯函数校验一次性审批记录是否合法可用。
///
/// 拦截条件包括：
/// - 已被消费（防重放）；
/// - 已过期；
/// - `action_id`、`idempotency_key`、`session_id`、`session_generation` 或 `action_fingerprint` 不匹配；
/// - `external_ref` 为空白字符串。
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

    if let Some(raw_ref) = &record.external_ref
        && raw_ref.trim().is_empty()
    {
        return Err(ApprovalValidationError::InvalidExternalRef {
            reason: "external_ref 不能为空白字符串".to_owned(),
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

    /// 按审批来源与 `external_ref` 映射为通用执行授权依据及规范化后的外部引用。
    ///
    /// 映射规则：
    /// - `DesktopHuman` 且携带非空 `external_ref` -> `ExternalApproval`；
    /// - `AuthenticatedHumanChannel` / `ExternalSystem` 或历史 `DesktopHuman` 且无 `external_ref` -> `SingleApproval`；
    /// - 任何来源携带空白 `external_ref` 均直接拒绝；
    /// - `AuthenticatedHumanChannel` / `ExternalSystem` 携带非空 `external_ref` -> `ExternalApproval`。
    ///
    /// # Errors
    ///
    /// 当 `external_ref` 为空白字符串时返回 [`ApprovalValidationError::InvalidExternalRef`]。
    pub fn resolve_grant_basis(
        &self,
    ) -> Result<(ExecutionGrantBasis, Option<String>), ApprovalValidationError> {
        match (&self.source, self.external_ref.as_deref()) {
            (
                ApprovalSource::DesktopHuman
                | ApprovalSource::AuthenticatedHumanChannel { .. }
                | ApprovalSource::ExternalSystem { .. },
                Some(raw),
            ) => {
                let normalized = normalize_external_ref_for_basis(
                    ExecutionGrantBasis::ExternalApproval,
                    Some(raw.to_owned()),
                )?;
                Ok((ExecutionGrantBasis::ExternalApproval, normalized))
            }
            (
                ApprovalSource::DesktopHuman
                | ApprovalSource::AuthenticatedHumanChannel { .. }
                | ApprovalSource::ExternalSystem { .. },
                None,
            ) => Ok((ExecutionGrantBasis::SingleApproval, None)),
        }
    }

    /// 基于当前审批记录构造通用 [`ExecutionGrant`]。
    ///
    /// 若调用方显式指定 `expected_basis`：
    /// - 指定 `SingleApproval` 时，记录严禁携带 `external_ref`；
    /// - 指定 `ExternalApproval` 时，记录必须携带非空 `external_ref`。
    ///
    /// # Errors
    ///
    /// 当审批记录的 `external_ref` 与目标授权依据不兼容时返回 [`ApprovalValidationError::InvalidExternalRef`]。
    pub fn to_execution_grant(
        &self,
        expected_basis: Option<ExecutionGrantBasis>,
    ) -> Result<ExecutionGrant, ApprovalValidationError> {
        let (basis, external_ref) = match expected_basis {
            Some(basis) => (
                basis,
                normalize_external_ref_for_basis(basis, self.external_ref.clone())?,
            ),
            None => self.resolve_grant_basis()?,
        };
        ExecutionGrant::new(
            self.approval_id.clone(),
            basis,
            external_ref,
            self.action_fingerprint.clone(),
            self.session_id.clone(),
            self.session_generation,
            self.expires_at,
        )
    }
}
