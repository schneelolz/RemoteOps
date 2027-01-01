//! 纯函数权限策略与多背景从严合并引擎。
//!
//! 本模块保持完全无副作用、无脚本 DSL、无动态插件注册表的纯函数设计。

use crate::action::ActionKind;
use crate::approval::{
    ApprovalRecord, ApprovalValidationContext, ApprovalValidationError, validate_approval,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// 三档远端操作权限等级，按从严到宽有序排列。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionLevel {
    /// 仅允许只读诊断与信息收集。
    ReadOnly,
    /// 允许写操作，但每次写操作/GUI 输入均须经合法一次性审批。
    ExternalApproval,
    /// 允许在策略允许范围内自主执行写操作（仍受禁区与 `Unknown` 核对门禁约束）。
    FullAccess,
}

/// 单个背景来源（全局规则或项目规则）声明的安全策略约束集合。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyRuleSet {
    /// 该背景允许的最高操作权限等级。
    pub max_permission: PermissionLevel,
    /// 是否禁止一切后台写操作与变更动作。
    pub forbid_write_actions: bool,
    /// 是否禁止一切交互式 GUI 键鼠输入。
    pub forbid_gui_input: bool,
    /// 是否禁止向外部发送数据（如外发敏感诊断内容到公网服务）。
    pub forbid_external_data_egress: bool,
    /// 显式禁止执行的命令或工具名称集合（比较时忽略首尾空白与 ASCII 大小写）。
    pub denied_commands: BTreeSet<String>,
}

impl Default for PolicyRuleSet {
    fn default() -> Self {
        Self {
            max_permission: PermissionLevel::ReadOnly,
            forbid_write_actions: false,
            forbid_gui_input: false,
            forbid_external_data_egress: false,
            denied_commands: BTreeSet::new(),
        }
    }
}

/// 经全局规则、多项目背景规则及候选识别模式从严合并后的最终生效策略。
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectivePolicy {
    /// 合并后的最高生效权限等级。
    pub effective_permission: PermissionLevel,
    /// 是否禁止一切写操作。
    pub forbid_write_actions: bool,
    /// 是否禁止一切 GUI 键鼠输入。
    pub forbid_gui_input: bool,
    /// 是否禁止外发数据。
    pub forbid_external_data_egress: bool,
    /// 合并后的禁止命令/工具集合（已规范化为小写）。
    pub denied_commands: BTreeSet<String>,
    /// 当前是否处于“多背景候选识别模式”的只读锁死状态。
    pub locked_readonly_for_candidate_identification: bool,
}

/// 待评估动作的输入上下文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionPolicyInput<'a> {
    /// 动作分类（只读、后台写或 GUI 输入）。
    pub action_kind: ActionKind,
    /// 命令或工具名称。
    pub command_name: &'a str,
    /// 该动作是否涉及向外部发送数据。
    pub requires_external_data_egress: bool,
    /// 当前工单是否存在尚未只读核对的 `Unknown` 写操作。
    pub has_unreconciled_unknown_write: bool,
}

/// 动作被策略拒绝的具体原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyDenyReason {
    /// 多背景归属尚未确认前强制锁死为只读模式，禁止任何写操作或 GUI 输入。
    CandidateIdentificationReadOnly,
    /// 目标命令或工具命中禁止清单。
    CommandDenied {
        /// 规范化后的被禁命令名称。
        command: String,
    },
    /// 当前合并策略禁止一切写操作。
    WriteActionsForbidden,
    /// 当前合并策略禁止 GUI 键鼠输入。
    GuiInputForbidden,
    /// 当前合并策略禁止外发数据。
    ExternalDataEgressForbidden,
    /// 当前生效权限为 `ReadOnly`，不允许执行写操作或 GUI 输入。
    ReadOnlyPermission,
    /// 附带的一次性审批校验未通过。
    InvalidApproval(ApprovalValidationError),
}

/// 动作权限评估结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyDecision {
    /// 允许执行。
    Allow,
    /// 需要人工或外部受信任审批通道签发合法的一次性审批后方可执行。
    RequireApproval,
    /// 存在未核对的 `Unknown` 写操作，禁止盲目重放，必须先执行只读核对动作。
    RequireReadonlyReconciliation,
    /// 明确拒绝执行。
    Deny(PolicyDenyReason),
}

fn normalize_command(command: &str) -> String {
    command.trim().to_ascii_lowercase()
}

/// 纯函数：合并全局规则、多个项目背景规则、用户请求权限与多背景候选识别模式。
///
/// 合并原则（从严交集）：
/// 1. 全局背景规则为硬下限，任何项目背景都不得放宽全局限制；
/// 2. 同时选中多个项目背景时，最高权限取最小值，各类禁令取逻辑或，禁止命令取并集；
/// 3. 当 `candidate_identification_mode == true`（多背景归属尚未确认前），
///    强制锁死为 `ReadOnly`，同时禁止一切写操作与 GUI 键鼠输入。
#[must_use]
pub fn merge_effective_policy(
    global_rules: &PolicyRuleSet,
    project_rules_list: &[PolicyRuleSet],
    requested_permission: PermissionLevel,
    candidate_identification_mode: bool,
) -> EffectivePolicy {
    let mut effective_permission = global_rules.max_permission.min(requested_permission);
    let mut forbid_write_actions = global_rules.forbid_write_actions;
    let mut forbid_gui_input = global_rules.forbid_gui_input;
    let mut forbid_external_data_egress = global_rules.forbid_external_data_egress;
    let mut denied_commands: BTreeSet<String> = global_rules
        .denied_commands
        .iter()
        .map(|cmd| normalize_command(cmd))
        .filter(|cmd| !cmd.is_empty())
        .collect();

    for project_rules in project_rules_list {
        effective_permission = effective_permission.min(project_rules.max_permission);
        forbid_write_actions |= project_rules.forbid_write_actions;
        forbid_gui_input |= project_rules.forbid_gui_input;
        forbid_external_data_egress |= project_rules.forbid_external_data_egress;
        for cmd in &project_rules.denied_commands {
            let normalized = normalize_command(cmd);
            if !normalized.is_empty() {
                denied_commands.insert(normalized);
            }
        }
    }

    if candidate_identification_mode {
        effective_permission = PermissionLevel::ReadOnly;
        forbid_write_actions = true;
        forbid_gui_input = true;
    }

    EffectivePolicy {
        effective_permission,
        forbid_write_actions,
        forbid_gui_input,
        forbid_external_data_egress,
        denied_commands,
        locked_readonly_for_candidate_identification: candidate_identification_mode,
    }
}

/// 纯函数：根据合并后的生效策略、动作类型、`Unknown` 写动作门禁与一次性审批评估动作决策。
#[must_use]
pub fn evaluate_action_permission(
    policy: &EffectivePolicy,
    input: &ActionPolicyInput<'_>,
    approval: Option<(&ApprovalRecord, &ApprovalValidationContext)>,
) -> PolicyDecision {
    let normalized_cmd = normalize_command(input.command_name);
    if policy.denied_commands.contains(&normalized_cmd) {
        return PolicyDecision::Deny(PolicyDenyReason::CommandDenied {
            command: normalized_cmd,
        });
    }

    if input.requires_external_data_egress && policy.forbid_external_data_egress {
        return PolicyDecision::Deny(PolicyDenyReason::ExternalDataEgressForbidden);
    }

    // 只读动作用于诊断与 Unknown 写操作核对，只要未命中禁令清单或外发禁止，一律放行。
    if !input.action_kind.is_mutating() {
        return PolicyDecision::Allow;
    }

    if policy.locked_readonly_for_candidate_identification {
        return PolicyDecision::Deny(PolicyDenyReason::CandidateIdentificationReadOnly);
    }

    if matches!(input.action_kind, ActionKind::GuiInput) && policy.forbid_gui_input {
        return PolicyDecision::Deny(PolicyDenyReason::GuiInputForbidden);
    }

    if policy.forbid_write_actions {
        return PolicyDecision::Deny(PolicyDenyReason::WriteActionsForbidden);
    }

    if policy.effective_permission == PermissionLevel::ReadOnly {
        return PolicyDecision::Deny(PolicyDenyReason::ReadOnlyPermission);
    }

    // 存在尚未核对的 Unknown 写操作时，严禁盲目重放任何写动作或 GUI 输入。
    if input.has_unreconciled_unknown_write {
        return PolicyDecision::RequireReadonlyReconciliation;
    }

    match policy.effective_permission {
        PermissionLevel::ReadOnly => PolicyDecision::Deny(PolicyDenyReason::ReadOnlyPermission),
        PermissionLevel::FullAccess => PolicyDecision::Allow,
        PermissionLevel::ExternalApproval => match approval {
            None => PolicyDecision::RequireApproval,
            Some((record, ctx)) => match validate_approval(record, ctx) {
                Ok(()) => PolicyDecision::Allow,
                Err(err) => PolicyDecision::Deny(PolicyDenyReason::InvalidApproval(err)),
            },
        },
    }
}
