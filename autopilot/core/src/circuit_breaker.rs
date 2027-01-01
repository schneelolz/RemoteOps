//! 四道熔断阀纯函数治理引擎。
//!
//! 1. 单轮步数软上限 -> `PauseForTopUp(StepsExceeded)`（允许用户授权续杯）；
//! 2. 单轮耗时软上限 -> `PauseForTopUp(DurationExceeded)`（允许用户授权续杯）；
//! 3. 管理员设定的工单总费用硬上限 -> `HardStop(CostCapExceeded)`（按 `confirmed + estimated` 检查，严禁续杯突破）；
//! 4. 连续相同错误签名无进展（默认 3 次） -> `PauseNeedNewStrategyOrInfo`（禁止原样硬重试）。

use crate::checkpoint::BudgetSpent;
use serde::{Deserialize, Serialize};

/// 连续相同错误签名触发暂停的默认阈值。
pub const DEFAULT_MAX_CONSECUTIVE_SAME_ERRORS: u32 = 3;

/// 四道熔断阀阈值配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CircuitBreakerLimits {
    /// 单轮允许的最大执行步数（软上限，撞线后允许用户授权续杯）。
    pub round_step_soft_limit: u32,
    /// 单轮允许的最大耗时毫秒数（软上限，撞线后允许用户授权续杯）。
    pub round_duration_soft_limit_ms: u64,
    /// 管理员设定的工单总费用硬上限（微单位，撞线后严禁续杯突破）。
    pub ticket_cost_hard_cap_micros: u64,
    /// 连续相同错误签名无进展的最大容忍次数（默认 3 次）。
    pub max_consecutive_same_errors: u32,
}

impl CircuitBreakerLimits {
    /// 构造带默认连续同错阈值（3 次）的熔断阀配置。
    #[must_use]
    pub const fn new(
        round_step_soft_limit: u32,
        round_duration_soft_limit_ms: u64,
        ticket_cost_hard_cap_micros: u64,
    ) -> Self {
        Self {
            round_step_soft_limit,
            round_duration_soft_limit_ms,
            ticket_cost_hard_cap_micros,
            max_consecutive_same_errors: DEFAULT_MAX_CONSECUTIVE_SAME_ERRORS,
        }
    }
}

/// 软上限触达原因（允许用户授权续杯后继续下一轮）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum TopUpReason {
    /// 单轮执行步数达到或超过软上限。
    StepsExceeded {
        /// 当前轮次已消耗步数。
        spent_steps: u32,
        /// 单轮步数软上限。
        limit_steps: u32,
    },
    /// 单轮累计耗时达到或超过软上限。
    DurationExceeded {
        /// 当前轮次已耗时毫秒数。
        elapsed_ms: u64,
        /// 单轮耗时软上限毫秒数。
        limit_ms: u64,
    },
}

/// 硬上限触达原因（严禁任何续杯或绕过）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum HardStopReason {
    /// 工单已确认费用与待结算预估费用之和达到或超过管理员硬上限。
    CostCapExceeded {
        /// `confirmed_cost_micros + estimated_cost_micros`。
        committed_cost_micros: u64,
        /// 管理员设定的总费用硬上限。
        hard_cap_micros: u64,
    },
}

/// 四道熔断阀的综合评估决策。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum CircuitBreakerDecision {
    /// 未触达任何熔断条件，可继续执行。
    Continue,
    /// 触达单轮软上限，暂停等待用户授权续杯。
    PauseForTopUp(TopUpReason),
    /// 触达总费用硬上限，强制停机且禁止续杯突破。
    HardStop(HardStopReason),
    /// 连续出现相同错误签名且无进展，暂停并要求调整策略或补充信息。
    PauseNeedNewStrategyOrInfo {
        /// 重复出现的错误签名。
        error_signature: String,
        /// 当前连续出现次数。
        consecutive_count: u32,
        /// 触发暂停的阈值。
        threshold: u32,
    },
}

impl CircuitBreakerDecision {
    /// 当前决策是否允许用户通过续杯恢复执行。
    #[must_use]
    pub const fn allows_top_up(&self) -> bool {
        matches!(self, Self::PauseForTopUp(_))
    }

    /// 当前决策是否属于不可续杯突破的硬停机。
    #[must_use]
    pub const fn is_hard_stop(&self) -> bool {
        matches!(self, Self::HardStop(_))
    }
}

/// 纯函数：按从严优先级评估四道熔断阀。
///
/// 判定优先级：
/// 1. 工单总费用硬上限（`confirmed + estimated >= hard_cap`）-> `HardStop(CostCapExceeded)`；
/// 2. 连续相同错误签名达到阈值 -> `PauseNeedNewStrategyOrInfo`；
/// 3. 单轮步数达到软上限 -> `PauseForTopUp(StepsExceeded)`；
/// 4. 单轮耗时达到软上限 -> `PauseForTopUp(DurationExceeded)`；
/// 5. 否则 -> `Continue`。
#[must_use]
pub fn evaluate_circuit_breakers(
    spent: &BudgetSpent,
    limits: &CircuitBreakerLimits,
) -> CircuitBreakerDecision {
    let committed_cost_micros = spent.total_committed_cost_micros();
    if committed_cost_micros >= limits.ticket_cost_hard_cap_micros {
        return CircuitBreakerDecision::HardStop(HardStopReason::CostCapExceeded {
            committed_cost_micros,
            hard_cap_micros: limits.ticket_cost_hard_cap_micros,
        });
    }

    if limits.max_consecutive_same_errors > 0
        && spent.consecutive_same_error_count >= limits.max_consecutive_same_errors
    {
        return CircuitBreakerDecision::PauseNeedNewStrategyOrInfo {
            error_signature: spent.last_error_signature.clone().unwrap_or_default(),
            consecutive_count: spent.consecutive_same_error_count,
            threshold: limits.max_consecutive_same_errors,
        };
    }

    if spent.round_steps >= limits.round_step_soft_limit {
        return CircuitBreakerDecision::PauseForTopUp(TopUpReason::StepsExceeded {
            spent_steps: spent.round_steps,
            limit_steps: limits.round_step_soft_limit,
        });
    }

    if spent.round_elapsed_ms >= limits.round_duration_soft_limit_ms {
        return CircuitBreakerDecision::PauseForTopUp(TopUpReason::DurationExceeded {
            elapsed_ms: spent.round_elapsed_ms,
            limit_ms: limits.round_duration_soft_limit_ms,
        });
    }

    CircuitBreakerDecision::Continue
}

/// 纯函数：记录一次错误签名观察（传入 `None` 表示本次取得进展，将清零连续同错计数）。
#[must_use]
pub fn record_error_observation(spent: &BudgetSpent, error_signature: Option<&str>) -> BudgetSpent {
    match error_signature {
        Some(sig) => spent.with_error_signature(sig),
        None => spent.without_error_streak(),
    }
}

/// 纯函数：在用户授权续杯后开启新一轮单轮软预算。
///
/// 续杯仅清零 `round_steps` 与 `round_elapsed_ms`，绝不清零累计费用或总步数；
/// 若当前总费用（`confirmed + estimated`）已触达或超过管理员硬上限，则拒绝续杯。
///
/// # Errors
///
/// 当工单总费用已达到管理员硬上限时返回 [`HardStopReason::CostCapExceeded`]。
pub fn apply_round_top_up(
    spent: &BudgetSpent,
    limits: &CircuitBreakerLimits,
) -> Result<BudgetSpent, HardStopReason> {
    let committed_cost_micros = spent.total_committed_cost_micros();
    if committed_cost_micros >= limits.ticket_cost_hard_cap_micros {
        return Err(HardStopReason::CostCapExceeded {
            committed_cost_micros,
            hard_cap_micros: limits.ticket_cost_hard_cap_micros,
        });
    }

    let mut next = spent.clone();
    next.round_steps = 0;
    next.round_elapsed_ms = 0;
    Ok(next)
}
