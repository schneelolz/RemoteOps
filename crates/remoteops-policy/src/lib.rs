//! 远程操作风险分类、审批和人工接管策略。

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use regex::Regex;
use remoteops_domain::{
    ApprovalId, ApprovalState, EventSource, PermissionMode, RemoteOperation, SessionId, ShellKind,
};
use remoteops_serial::{
    MAX_BATCH_COMMANDS, SerialQueryRisk, classify_serial_batch, classify_serial_query,
};
use serde::{Deserialize, Serialize};

fn deny_invalid_serial_batch(operation: &RemoteOperation) -> Option<String> {
    let RemoteOperation::RunSerialBatch {
        commands,
        profile,
        expect_rules,
        readonly,
        ..
    } = operation
    else {
        return None;
    };
    if commands.is_empty() || commands.len() > MAX_BATCH_COMMANDS {
        return Some(format!(
            "串口批量命令条数必须在 1..={MAX_BATCH_COMMANDS} 之间，已拒绝执行"
        ));
    }
    if *readonly
        && (!expect_rules.is_empty()
            || classify_serial_batch(*profile, commands) != SerialQueryRisk::ReadOnly)
    {
        return Some(
            "串口批量命令包含未匹配设备只读白名单的项或携带交互应答规则，已拒绝执行".to_owned(),
        );
    }
    None
}

/// 操作风险等级。
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    /// 信息读取和连通性检查。
    ReadOnly,
    /// 可能改变远程状态。
    Mutating,
    /// 执行程序、重启、服务或安全策略等高风险动作。
    High,
}

/// 策略评估结果。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PolicyDecision {
    /// 可以立即执行。
    Allow,
    /// 必须由人工批准。
    RequireApproval {
        /// 风险等级。
        risk: RiskLevel,
        /// 面向人工的原因。
        reason: String,
    },
    /// 当前策略明确拒绝。
    Deny {
        /// 拒绝原因。
        reason: String,
    },
}

/// 判断一次已批准操作是否与待执行操作具有相同安全语义。
///
/// 分块上传的 `transfer_id` 只用于关联后续分块，不改变人工审批所关心的路径、
/// 大小、完整哈希和覆盖行为，因此允许旧上传审批与新的开始上传操作互相匹配。
#[must_use]
pub fn approval_operations_match(approved: &RemoteOperation, requested: &RemoteOperation) -> bool {
    match (approved, requested) {
        (
            RemoteOperation::UploadFile {
                remote_path: approved_path,
                size: approved_size,
                sha256: approved_sha256,
                overwrite: approved_overwrite,
                executable: approved_executable,
            },
            RemoteOperation::BeginUploadFile {
                remote_path: requested_path,
                size: requested_size,
                sha256: requested_sha256,
                overwrite: requested_overwrite,
                executable: requested_executable,
                ..
            },
        )
        | (
            RemoteOperation::BeginUploadFile {
                remote_path: approved_path,
                size: approved_size,
                sha256: approved_sha256,
                overwrite: approved_overwrite,
                executable: approved_executable,
                ..
            },
            RemoteOperation::UploadFile {
                remote_path: requested_path,
                size: requested_size,
                sha256: requested_sha256,
                overwrite: requested_overwrite,
                executable: requested_executable,
            },
        ) => {
            approved_path == requested_path
                && approved_size == requested_size
                && approved_sha256.eq_ignore_ascii_case(requested_sha256)
                && approved_overwrite == requested_overwrite
                && approved_executable == requested_executable
        }
        (
            RemoteOperation::DownloadFile {
                remote_path: approved_path,
                overwrite_local: approved_overwrite,
            },
            RemoteOperation::AuthorizeDownloadFile {
                remote_path: requested_path,
                overwrite_local: requested_overwrite,
            },
        )
        | (
            RemoteOperation::AuthorizeDownloadFile {
                remote_path: approved_path,
                overwrite_local: approved_overwrite,
            },
            RemoteOperation::DownloadFile {
                remote_path: requested_path,
                overwrite_local: requested_overwrite,
            },
        ) => approved_path == requested_path && approved_overwrite == requested_overwrite,
        _ => approved == requested,
    }
}

/// 审批记录。
#[derive(Clone, Debug)]
pub struct ApprovalRecord {
    /// 审批标识。
    pub approval_id: ApprovalId,
    /// 目标会话。
    pub session_id: SessionId,
    /// 被审批操作。
    pub operation: RemoteOperation,
    /// 当前状态。
    pub state: ApprovalState,
    /// 到期时间。
    pub expires_at: DateTime<Utc>,
}

/// 首版默认操作策略。
pub struct DefaultPolicy {
    high_risk_patterns: Vec<Regex>,
}

impl Default for DefaultPolicy {
    fn default() -> Self {
        Self {
            high_risk_patterns: compile_patterns(&[
                r"(?i)^(shutdown|restart-computer|stop-computer|reboot)(\.(exe|com|cmd|bat))?( |$)",
                r"(?i)^(sc(\.(exe|com|cmd|bat))?( \\\\[^ ]+)? (delete|stop|config)|set-service|stop-service)( |$)",
                r"(?i)^(reg(\.(exe|com|cmd|bat))? (add|delete)|set-executionpolicy)( |$)",
                r"(?i)^(format|diskpart|bcdedit)(\.(exe|com|cmd|bat))?( |$)",
                r"(?i)^cipher(\.(exe|com|cmd|bat))?( [^ ]+)* /w(:[^ ]*)?( |$)",
                r"(?i)^(invoke-expression|iex|start-process)( |$)",
                // Interpreter/wrapper arguments can themselves be commands. Do
                // not reinterpret their strings as harmless ordinary arguments.
                r"(?i)^(cmd|powershell|pwsh|sh|bash|dash|zsh|sudo|env)(\.(exe|com|cmd|bat))?( |$)",
                r"(?i)^(if|for|while|until|case|foreach|switch|call|start|exec|eval|command|nohup|time|nice|xargs|!|\.)( |$)",
            ]),
        }
    }
}

impl DefaultPolicy {
    /// 评估远程操作是否可以立即执行。
    ///
    /// 返回值只描述策略结果，不执行操作，也不代表网络端已经接受请求。调用
    /// 方仍需使用 Session、Owner 和 Relay 的认证结果完成后续校验。
    #[must_use]
    pub fn evaluate(&self, source: EventSource, operation: &RemoteOperation) -> PolicyDecision {
        self.evaluate_with_mode(PermissionMode::ApprovalRequired, source, operation)
    }

    /// 按会话权限模式评估远程操作。
    ///
    /// 只读声明会重新根据具体命令计算；命令与白名单不匹配时，即使调用方
    /// 声明 `readonly` 也会被拒绝。高风险操作通常返回需要审批的决定。
    #[must_use]
    pub fn evaluate_with_mode(
        &self,
        permission_mode: PermissionMode,
        source: EventSource,
        operation: &RemoteOperation,
    ) -> PolicyDecision {
        let risk = self.classify(operation);

        if matches!(
            operation,
            RemoteOperation::RunCommand {
                readonly: true,
                shell,
                command,
                ..
            } if self.classify_command(Some(*shell), command) != RiskLevel::ReadOnly
        ) {
            return PolicyDecision::Deny {
                reason: "命令未匹配结构化只读白名单，已拒绝执行。仅支持白名单中的单条查询，最长 4096 字节；命令文本不得包含换行、分号、管道、重定向、命令连接符或反引号。PowerShell 参数只接受字面量，不支持变量展开、子表达式、脚本块或会写入变量的参数；环境变量可单独查询（如 $env:LOCALAPPDATA），再用返回的实际路径进行下一次查询。请拆分查询，并在控制端筛选和格式化输出；完全控制也不会放宽只读白名单。".to_owned(),
            };
        }
        if matches!(
            operation,
            RemoteOperation::RunSerialQuery {
                readonly: true,
                profile,
                command,
                ..
            } if classify_serial_query(*profile, command) != SerialQueryRisk::ReadOnly
        ) {
            return PolicyDecision::Deny {
                reason: "串口命令未匹配设备只读白名单，已拒绝执行".to_owned(),
            };
        }
        if let Some(reason) = deny_invalid_serial_batch(operation) {
            return PolicyDecision::Deny { reason };
        }
        if matches!(
            operation,
            RemoteOperation::RunShellCommand { readonly: true, .. }
        ) {
            return PolicyDecision::Deny {
                reason: "持久 Shell 保留可变状态，不能声明为免确认只读命令".to_owned(),
            };
        }
        if matches!(
            operation,
            RemoteOperation::RunSsh {
                readonly: true,
                command,
                ..
            } if !is_ssh_readonly_command(command)
        ) {
            return PolicyDecision::Deny {
                reason: "SSH 命令未匹配结构化只读白名单，已拒绝执行".to_owned(),
            };
        }

        if matches!(
            operation,
            RemoteOperation::UploadFileChunk { .. } | RemoteOperation::CompleteUploadFile { .. }
        ) && permission_mode == PermissionMode::ReadOnly
        {
            return PolicyDecision::Deny {
                reason: "当前会话处于只读模式，已拒绝分块文件上传操作".to_owned(),
            };
        }

        if matches!(
            operation,
            RemoteOperation::OpenSerial { writable: true, .. }
                | RemoteOperation::WriteSerial { .. }
        ) {
            return match permission_mode {
                PermissionMode::ReadOnly => PolicyDecision::Deny {
                    reason: "当前会话处于只读模式，已拒绝可写串口操作".to_owned(),
                },
                PermissionMode::ControllerApproved => PolicyDecision::Allow,
                PermissionMode::ApprovalRequired | PermissionMode::FullAccess => {
                    PolicyDecision::RequireApproval {
                        risk: RiskLevel::Mutating,
                        reason: "可写串口操作始终需要人工确认".to_owned(),
                    }
                }
            };
        }

        match permission_mode {
            PermissionMode::ReadOnly if risk != RiskLevel::ReadOnly => PolicyDecision::Deny {
                reason: "当前会话处于只读模式，已拒绝非只读操作".to_owned(),
            },
            PermissionMode::ControllerApproved
            | PermissionMode::FullAccess
            | PermissionMode::ReadOnly => PolicyDecision::Allow,
            PermissionMode::ApprovalRequired => match (source, risk) {
                (_, RiskLevel::High) => PolicyDecision::RequireApproval {
                    risk,
                    reason: "该操作可能影响服务、系统启动、安全策略或执行未知程序".to_owned(),
                },
                (EventSource::Ai, RiskLevel::Mutating) => PolicyDecision::RequireApproval {
                    risk,
                    reason: "AI 发起的状态修改必须由人工确认".to_owned(),
                },
                _ => PolicyDecision::Allow,
            },
        }
    }

    /// 返回操作风险等级。
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn classify(&self, operation: &RemoteOperation) -> RiskLevel {
        match operation {
            RemoteOperation::RunCommand { shell, command, .. } => {
                self.classify_command(Some(*shell), command)
            }
            RemoteOperation::DescribeHostCapabilities
            | RemoteOperation::QueryHostCapability { .. }
            | RemoteOperation::GetTargetContext
            | RemoteOperation::ListResourceTools
            | RemoteOperation::StopResourceTool { .. }
            | RemoteOperation::OpenShell { .. }
            | RemoteOperation::CloseShell { .. }
            | RemoteOperation::TestPort { .. }
            | RemoteOperation::GetFileMetadata { .. }
            | RemoteOperation::UploadFileChunk { .. }
            | RemoteOperation::CompleteUploadFile { .. }
            | RemoteOperation::AbortUploadFile { .. }
            | RemoteOperation::DownloadFileChunk { .. }
            | RemoteOperation::ListProcesses
            | RemoteOperation::ListServices
            | RemoteOperation::ListSerial
            | RemoteOperation::CloseSerial { .. }
            | RemoteOperation::CloseConnection
            | RemoteOperation::HumanTakeover
            | RemoteOperation::ReleaseHumanTakeover
            | RemoteOperation::EmergencyStop
            | RemoteOperation::CancelRequest { .. }
            | RemoteOperation::VisualObserve { .. }
            | RemoteOperation::VisualWaitFor { .. }
            | RemoteOperation::VisualStop => RiskLevel::ReadOnly,
            RemoteOperation::VisualSendInput { .. }
            | RemoteOperation::StartResourceTool { .. }
            | RemoteOperation::CallResourceTool { .. }
            | RemoteOperation::ValidateResourceTool { .. }
            | RemoteOperation::PrepareBrowserPassword { .. }
            | RemoteOperation::CreateTcpForward { .. }
            | RemoteOperation::ControlService { .. }
            | RemoteOperation::PowerControl { .. }
            | RemoteOperation::FillBrowserPassword { .. } => RiskLevel::High,
            RemoteOperation::RunSsh {
                command, readonly, ..
            } => {
                let risk = if is_ssh_readonly_command(command) {
                    RiskLevel::ReadOnly
                } else {
                    RiskLevel::High
                };
                if *readonly && risk != RiskLevel::ReadOnly {
                    RiskLevel::High
                } else {
                    risk
                }
            }
            RemoteOperation::OpenSerial { writable, .. } => {
                if *writable {
                    RiskLevel::Mutating
                } else {
                    RiskLevel::ReadOnly
                }
            }
            RemoteOperation::UploadFile { overwrite, .. }
            | RemoteOperation::BeginUploadFile { overwrite, .. }
            | RemoteOperation::MoveFile { overwrite, .. } => {
                if *overwrite {
                    RiskLevel::High
                } else {
                    RiskLevel::Mutating
                }
            }
            RemoteOperation::DownloadFile {
                overwrite_local, ..
            }
            | RemoteOperation::AuthorizeDownloadFile {
                overwrite_local, ..
            } => {
                if *overwrite_local {
                    RiskLevel::Mutating
                } else {
                    RiskLevel::ReadOnly
                }
            }
            RemoteOperation::VisualInvoke { .. }
            | RemoteOperation::VisualTypeText { .. }
            | RemoteOperation::VisualFocusWindow { .. }
            | RemoteOperation::RunShellCommand { .. }
            | RemoteOperation::DeleteFile { .. }
            | RemoteOperation::TcpExchange { .. }
            | RemoteOperation::TerminateProcess { .. }
            | RemoteOperation::WriteSerial { .. } => RiskLevel::Mutating,
            RemoteOperation::RunSerialQuery {
                command, profile, ..
            } => match classify_serial_query(*profile, command) {
                SerialQueryRisk::ReadOnly => RiskLevel::ReadOnly,
                SerialQueryRisk::Mutating => RiskLevel::Mutating,
                SerialQueryRisk::Unknown => RiskLevel::High,
            },
            RemoteOperation::RunSerialBatch {
                commands,
                profile,
                expect_rules,
                ..
            } => match classify_serial_batch(*profile, commands) {
                SerialQueryRisk::ReadOnly if expect_rules.is_empty() => RiskLevel::ReadOnly,
                SerialQueryRisk::ReadOnly | SerialQueryRisk::Mutating => RiskLevel::Mutating,
                SerialQueryRisk::Unknown => RiskLevel::High,
            },
        }
    }

    fn classify_command(&self, shell: Option<ShellKind>, command: &str) -> RiskLevel {
        if is_structured_readonly_command(shell, command) {
            return RiskLevel::ReadOnly;
        }
        let Some(invocations) = risk_invocations(shell, command) else {
            // Unknown quoting/expansion is not evidence of a low-risk command.
            return RiskLevel::High;
        };
        if invocations.iter().any(|invocation| {
            self.high_risk_patterns
                .iter()
                .any(|pattern| pattern.is_match(invocation))
        }) {
            return RiskLevel::High;
        }
        RiskLevel::Mutating
    }
}

// This is a conservative risk scanner, not an execution parser and never a
// readonly allowlist. Inspect command positions, not filenames or quoted data.
// Compound syntax remains outside the readonly grammar even when no known
// high-risk invocation occurs. Ambiguous syntax falls back to High.
fn risk_invocations(shell: Option<ShellKind>, command: &str) -> Option<Vec<String>> {
    if command.len() > 4_096 {
        return None;
    }
    let mut invocations = Vec::new();
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut chars = command.chars().peekable();
    while let Some(character) = chars.next() {
        if is_powershell_smart_quote(character) {
            return None;
        }
        match quote {
            Some(delimiter) if character == delimiter => {
                if chars.peek() == Some(&delimiter) {
                    return None;
                }
                quote = None;
            }
            Some('"') if matches!(character, '$' | '`' | '%' | '!' | '\\') => return None,
            None if character == '"' || (character == '\'' && shell != Some(ShellKind::Cmd)) => {
                quote = Some(character);
            }
            None if matches!(
                character,
                '`' | '^' | '$' | '>' | '<' | '=' | '@' | '#' | '[' | ']'
            ) =>
            {
                return None;
            }
            None if (shell == Some(ShellKind::System) && character == '\\')
                || (shell == Some(ShellKind::Cmd) && matches!(character, '%' | '!')) =>
            {
                return None;
            }
            None if matches!(
                character,
                ';' | '|' | '&' | '\r' | '\n' | '(' | ')' | '{' | '}'
            ) =>
            {
                finish_risk_word(&mut words, &mut word);
                finish_risk_invocation(&mut invocations, &mut words);
            }
            None if character.is_whitespace() => finish_risk_word(&mut words, &mut word),
            Some(_) | None => word.push(character),
        }
    }
    if quote.is_some() {
        return None;
    }
    finish_risk_word(&mut words, &mut word);
    finish_risk_invocation(&mut invocations, &mut words);
    Some(invocations)
}

fn finish_risk_word(words: &mut Vec<String>, word: &mut String) {
    if !word.is_empty() {
        words.push(std::mem::take(word));
    }
}

fn finish_risk_invocation(invocations: &mut Vec<String>, words: &mut Vec<String>) {
    if let Some(program) = words.first_mut() {
        // Basenames may raise risk, but never establish readonly trust.
        *program = program
            .rsplit(['\\', '/', ':'])
            .next()
            .unwrap_or(program)
            .trim_end_matches(['.', ' '])
            .to_owned();
        invocations.push(words.join(" "));
        words.clear();
    }
}

fn is_structured_readonly_command(shell: Option<ShellKind>, command: &str) -> bool {
    if shell == Some(ShellKind::Cmd) {
        return remoteops_domain::CmdQuery::parse(command).is_some();
    }
    let command = command.trim();
    if command.is_empty()
        || command.len() > 4_096
        || command.contains(['\r', '\n', ';', '|', '&', '>', '<', '`'])
        || command.contains("$(")
        || command.contains("@(")
    {
        return false;
    }

    let Some(program) = command.split_whitespace().next() else {
        return false;
    };
    let posix_unsafe = shell == Some(ShellKind::System)
        && if matches!(program, "grep" | "journalctl") {
            // `grep` 模式与 `journalctl` 的 `--since`/`--until` 仅允许经过严格词法校验的单引号字面量，
            // 仍全局禁止其余元字符和通配符。
            command.contains(['$', '"', '*', '?', '[', ']'])
        } else {
            command.contains(['$', '\'', '"', '*', '?', '[', ']'])
        };
    if posix_unsafe {
        return false;
    }
    match shell {
        Some(ShellKind::WindowsPowerShell | ShellKind::PowerShell) => {
            is_literal_read(command)
                || is_environment_read(command)
                || remoteops_domain::PowerShellQuery::parse(command).is_some()
        }
        Some(ShellKind::System) => {
            posix_program_name(program).is_some_and(|program| is_posix_readonly(program, command))
        }
        Some(ShellKind::Cmd) | None => false,
    }
}

fn posix_program_name(program: &str) -> Option<&str> {
    let program = program
        .strip_prefix('"')
        .and_then(|quoted| quoted.strip_suffix('"'))
        .unwrap_or(program);
    if program.is_empty()
        || !program
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
    {
        return None;
    }
    Some(program)
}

fn is_literal_read(command: &str) -> bool {
    let mut chars = command.chars().peekable();
    let Some(quote @ ('\'' | '"')) = chars.next() else {
        return false;
    };
    while let Some(character) = chars.next() {
        // PowerShell treats smart quotes as delimiters too. They are deliberately
        // unsupported rather than interpreted differently from the target shell.
        if is_powershell_smart_quote(character)
            || character == '`'
            || (quote == '"' && matches!(character, '$' | '%'))
        {
            return false;
        }
        if character == quote {
            if chars.peek() == Some(&quote) {
                let _ = chars.next();
            } else {
                // The first unescaped closing quote must end the entire input.
                return chars.next().is_none();
            }
        }
    }
    false
}

fn is_powershell_smart_quote(character: char) -> bool {
    matches!(character, '\u{2018}'..='\u{201f}')
}

fn is_environment_read(command: &str) -> bool {
    let Some(name) = command.strip_prefix("$env:") else {
        return false;
    };
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn is_posix_readonly(program: &str, command: &str) -> bool {
    let mut arguments = command.split_whitespace().skip(1);
    match program {
        "hostname" | "date" | "whoami" | "uptime" | "pwd" => arguments.count() == 0,
        "echo" => arguments.all(|argument| argument == "-n" || is_native_query_atom(argument)),
        // `printf` 禁止 `-v` 等赋值选项，只接受纯字面格式与参数。
        "printf" => arguments.all(is_native_query_atom),
        "uname" => arguments.all(|argument| {
            matches!(
                argument,
                "-a" | "-s" | "-n" | "-r" | "-v" | "-m" | "-p" | "-i" | "-o" | "--all"
            )
        }),
        "id" => arguments.all(|argument| {
            is_short_flag_bundle(argument, b"ugGnr") || is_native_query_atom(argument)
        }),
        "ls" => arguments.all(|argument| {
            is_short_flag_bundle(argument, b"aAdFhlnrSt1")
                || matches!(argument, "--all" | "--almost-all" | "--human-readable")
                || is_native_query_atom(argument)
        }),
        // `head`/`tail` 仅允许行数或字节数切片，明确禁止 `-f`/`-F`/`--follow` 持续挂起选项。
        "head" | "tail" => is_posix_line_slice_readonly(&mut arguments),
        // `grep` 明确禁止递归扫描（`-r`/`-R`/`--recursive`）与外部模式文件（`-f`/`--file`）。
        "grep" => is_posix_grep_readonly(command),
        "ps" => is_posix_ps_readonly(&mut arguments),
        "netstat" => arguments.all(|argument| is_short_flag_bundle(argument, b"aeilnpstuwr46")),
        "df" => arguments.all(|argument| {
            is_short_flag_bundle(argument, b"ahiklmPT")
                || matches!(argument, "--all" | "--human-readable" | "--print-type")
                || is_native_query_atom(argument)
        }),
        "ss" => is_posix_ss_readonly(command),
        // `cat` 的选项会改变输出语义，尤其不能把带引号的 `-n` 当作普通路径。
        "cat" => {
            arguments.all(|argument| !argument.starts_with('-') && is_native_query_atom(argument))
        }
        "ip" => is_posix_ip_readonly(command),
        "systemctl" => is_posix_systemctl_readonly(&mut arguments),
        "journalctl" => is_posix_journalctl_readonly(command),
        _ => false,
    }
}

fn is_safe_systemd_unit(unit: &str) -> bool {
    !unit.is_empty()
        && unit.len() <= 128
        && !unit.starts_with('-')
        && !unit.contains("..")
        && !unit.contains('/')
        && unit.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'@' | b'.' | b'_' | b':' | b'-')
        })
}

fn is_bounded_log_lines(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 3
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && value
            .parse::<u16>()
            .is_ok_and(|count| (1..=200).contains(&count))
}

fn is_journalctl_priority(value: &str) -> bool {
    matches!(
        value,
        "0" | "1"
            | "2"
            | "3"
            | "4"
            | "5"
            | "6"
            | "7"
            | "emerg"
            | "alert"
            | "crit"
            | "err"
            | "warning"
            | "notice"
            | "info"
            | "debug"
    )
}

fn is_safe_journalctl_time(value: &str) -> bool {
    if value.is_empty() || value.len() > 64 || value.trim().is_empty() {
        return false;
    }
    if value.starts_with("--") {
        return false;
    }
    // 仅允许形如 `-1h`/`-30min` 的相对时间负号前缀，拒绝把 `-f`/`-D` 等选项伪装成时间值。
    if let Some(rest) = value.strip_prefix('-')
        && !rest.as_bytes().first().is_some_and(u8::is_ascii_digit)
    {
        return false;
    }
    value.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b':' | b'.' | b'+' | b'_' | b' ')
    })
}

fn is_posix_systemctl_readonly<'a>(arguments: &mut impl Iterator<Item = &'a str>) -> bool {
    let mut expects_lines = false;
    let mut seen_status = false;
    let mut unit_count = 0usize;
    for argument in arguments {
        if expects_lines {
            if !is_bounded_log_lines(argument) {
                return false;
            }
            expects_lines = false;
            continue;
        }
        if matches!(argument, "--no-pager" | "--full" | "--no-legend") {
            continue;
        }
        if matches!(argument, "-n" | "--lines") {
            expects_lines = true;
            continue;
        }
        if let Some(lines) = argument.strip_prefix("--lines=") {
            if !is_bounded_log_lines(lines) {
                return false;
            }
            continue;
        }
        if argument.starts_with('-') {
            return false;
        }
        if !seen_status {
            if argument == "status" {
                seen_status = true;
                continue;
            }
            return false;
        }
        if unit_count == 0 && is_safe_systemd_unit(argument) {
            unit_count = 1;
            continue;
        }
        return false;
    }
    !expects_lines && seen_status && unit_count == 1
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum JournalctlExpect {
    None,
    Unit,
    Lines,
    Priority,
    Time,
}

fn is_posix_journalctl_readonly(command: &str) -> bool {
    let Some(tokens) = tokenize_posix_grep(command) else {
        return false;
    };
    if !matches!(tokens.first(), Some(PosixGrepToken::Unquoted("journalctl"))) {
        return false;
    }
    let mut expects = JournalctlExpect::None;
    let mut unit_count = 0usize;
    for token in &tokens[1..] {
        if expects == JournalctlExpect::Time {
            let value = match token {
                PosixGrepToken::Unquoted(value) | PosixGrepToken::SingleQuoted(value) => value,
            };
            if !is_safe_journalctl_time(value) {
                return false;
            }
            expects = JournalctlExpect::None;
            continue;
        }
        let PosixGrepToken::Unquoted(argument) = token else {
            return false;
        };
        match expects {
            JournalctlExpect::Unit => {
                if unit_count > 0 || !is_safe_systemd_unit(argument) {
                    return false;
                }
                unit_count = 1;
                expects = JournalctlExpect::None;
                continue;
            }
            JournalctlExpect::Lines => {
                if !is_bounded_log_lines(argument) {
                    return false;
                }
                expects = JournalctlExpect::None;
                continue;
            }
            JournalctlExpect::Priority => {
                if !is_journalctl_priority(argument) {
                    return false;
                }
                expects = JournalctlExpect::None;
                continue;
            }
            JournalctlExpect::Time => unreachable!(),
            JournalctlExpect::None => {}
        }
        if matches!(*argument, "-u" | "--unit") {
            if unit_count > 0 {
                return false;
            }
            expects = JournalctlExpect::Unit;
        } else if let Some(unit) = argument.strip_prefix("--unit=") {
            if unit_count > 0 || !is_safe_systemd_unit(unit) {
                return false;
            }
            unit_count = 1;
        } else if matches!(*argument, "--no-pager" | "--utc" | "-r" | "--reverse") {
            // 无参只读显示选项。
        } else if matches!(*argument, "-n" | "--lines") {
            expects = JournalctlExpect::Lines;
        } else if let Some(lines) = argument.strip_prefix("--lines=") {
            if !is_bounded_log_lines(lines) {
                return false;
            }
        } else if *argument == "-p" {
            expects = JournalctlExpect::Priority;
        } else if matches!(*argument, "--since" | "--until") {
            expects = JournalctlExpect::Time;
        } else if let Some(time_spec) = argument
            .strip_prefix("--since=")
            .or_else(|| argument.strip_prefix("--until="))
        {
            if !is_safe_journalctl_time(time_spec) {
                return false;
            }
        } else {
            return false;
        }
    }
    expects == JournalctlExpect::None && unit_count == 1
}

fn is_short_flag_bundle(argument: &str, allowed: &[u8]) -> bool {
    let Some(flags) = argument.strip_prefix('-') else {
        return false;
    };
    !flags.is_empty()
        && !flags.starts_with('-')
        && flags.bytes().all(|byte| allowed.contains(&byte))
}

fn is_posix_line_slice_readonly<'a>(arguments: &mut impl Iterator<Item = &'a str>) -> bool {
    let mut expects_count = false;
    for argument in arguments {
        if expects_count {
            if !is_posix_slice_count(argument) {
                return false;
            }
            expects_count = false;
            continue;
        }
        if matches!(argument, "-n" | "-c" | "--lines" | "--bytes") {
            expects_count = true;
            continue;
        }
        if let Some(count) = argument
            .strip_prefix("-n")
            .or_else(|| argument.strip_prefix("-c"))
            .or_else(|| argument.strip_prefix("--lines="))
            .or_else(|| argument.strip_prefix("--bytes="))
            && is_posix_slice_count(count)
        {
            continue;
        }
        if !is_native_query_atom(argument) {
            return false;
        }
    }
    !expects_count
}

fn is_posix_slice_count(value: &str) -> bool {
    let digits = value.strip_prefix('+').unwrap_or(value);
    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_posix_ps_readonly<'a>(arguments: &mut impl Iterator<Item = &'a str>) -> bool {
    let mut expects_format = false;
    let mut expects_pid = false;
    for argument in arguments {
        if expects_format {
            if !is_ps_format_spec(argument) {
                return false;
            }
            expects_format = false;
            continue;
        }
        if expects_pid {
            if !is_ps_pid_list(argument) {
                return false;
            }
            expects_pid = false;
            continue;
        }
        if matches!(argument, "-o" | "--format") {
            expects_format = true;
            continue;
        }
        if argument == "-p" {
            expects_pid = true;
            continue;
        }
        if let Some(format_spec) = argument.strip_prefix("--format=") {
            if !is_ps_format_spec(format_spec) {
                return false;
            }
            continue;
        }
        if let Some(flags) = argument.strip_prefix('-')
            && !flags.is_empty()
            && !flags.starts_with('-')
        {
            if flags.bytes().all(|byte| b"aefhjlwxuH".contains(&byte)) {
                continue;
            }
            if let Some(prefix) = flags.strip_suffix('o')
                && prefix.bytes().all(|byte| b"aefhjlwxuH".contains(&byte))
            {
                expects_format = true;
                continue;
            }
            return false;
        }
        if matches!(argument, "aux" | "ax" | "ef") || is_native_query_atom(argument) {
            continue;
        }
        return false;
    }
    !expects_format && !expects_pid
}

fn is_ps_format_spec(argument: &str) -> bool {
    !argument.is_empty()
        && argument.split(',').all(|field| {
            let name = field.strip_prefix('%').unwrap_or(field);
            !name.is_empty()
                && !name.starts_with('-')
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        })
}

fn is_ps_pid_list(argument: &str) -> bool {
    !argument.is_empty()
        && argument
            .split(',')
            .all(|pid| !pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit()))
}

enum PosixGrepToken<'a> {
    Unquoted(&'a str),
    SingleQuoted(&'a str),
}

fn tokenize_posix_grep(command: &str) -> Option<Vec<PosixGrepToken<'_>>> {
    let mut tokens = Vec::new();
    let bytes = command.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        while index < bytes.len() && bytes[index] == b' ' {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        if bytes[index] == b'\'' {
            let content_start = index + 1;
            let closing_offset = command[content_start..].find('\'')?;
            let content_end = content_start + closing_offset;
            let next_index = content_end + 1;
            // 单引号模式必须是独立词，禁止与相邻字符或嵌套单引号拼接。
            if next_index < bytes.len() && bytes[next_index] != b' ' {
                return None;
            }
            tokens.push(PosixGrepToken::SingleQuoted(
                &command[content_start..content_end],
            ));
            index = next_index;
        } else {
            let start = index;
            while index < bytes.len() && bytes[index] != b' ' {
                if bytes[index] == b'\'' {
                    return None;
                }
                index += 1;
            }
            tokens.push(PosixGrepToken::Unquoted(&command[start..index]));
        }
    }
    Some(tokens)
}

fn is_safe_grep_quoted_pattern(pattern: &str) -> bool {
    !pattern.is_empty()
        && !pattern.starts_with('-')
        && !pattern.chars().any(char::is_control)
        && !pattern.contains([
            '\'', '"', '$', '`', '\\', ';', '|', '&', '>', '<', '*', '?', '[', ']', '(', ')', '{',
            '}', '#',
        ])
}

fn is_positive_ascii_int(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 9
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && value.bytes().any(|byte| byte != b'0')
}

fn is_grep_count_option(argument: &str) -> bool {
    if matches!(
        argument,
        "-m" | "-A"
            | "-B"
            | "-C"
            | "--max-count"
            | "--after-context"
            | "--before-context"
            | "--context"
    ) {
        return true;
    }
    let Some(flags) = argument.strip_prefix('-') else {
        return false;
    };
    if flags.len() < 2 || flags.starts_with('-') {
        return false;
    }
    let Some((last, prefix)) = flags.as_bytes().split_last() else {
        return false;
    };
    b"mABC".contains(last) && prefix.iter().all(|byte| b"cinvwEFHLoq".contains(byte))
}

fn is_grep_inline_count_option(argument: &str) -> bool {
    argument
        .strip_prefix("-m")
        .or_else(|| argument.strip_prefix("-A"))
        .or_else(|| argument.strip_prefix("-B"))
        .or_else(|| argument.strip_prefix("-C"))
        .or_else(|| argument.strip_prefix("--max-count="))
        .or_else(|| argument.strip_prefix("--after-context="))
        .or_else(|| argument.strip_prefix("--before-context="))
        .or_else(|| argument.strip_prefix("--context="))
        .is_some_and(is_positive_ascii_int)
}

fn is_posix_grep_readonly(command: &str) -> bool {
    let Some(tokens) = tokenize_posix_grep(command) else {
        return false;
    };
    if !matches!(tokens.first(), Some(PosixGrepToken::Unquoted("grep"))) {
        return false;
    }
    let mut expects_positive_int = false;
    let mut has_pattern = false;
    for token in &tokens[1..] {
        if expects_positive_int {
            match token {
                PosixGrepToken::Unquoted(value) if is_positive_ascii_int(value) => {
                    expects_positive_int = false;
                    continue;
                }
                _ => return false,
            }
        }
        match token {
            PosixGrepToken::SingleQuoted(pattern) => {
                // 仅在模式位允许安全单引号字面量，路径位禁止引号。
                if has_pattern || !is_safe_grep_quoted_pattern(pattern) {
                    return false;
                }
                has_pattern = true;
            }
            PosixGrepToken::Unquoted(argument) => {
                if argument.starts_with('-') {
                    if is_grep_count_option(argument) {
                        expects_positive_int = true;
                    } else if !(is_grep_inline_count_option(argument)
                        || is_short_flag_bundle(argument, b"cinvwEFHLoq")
                        || matches!(
                            *argument,
                            "--ignore-case"
                                | "--line-number"
                                | "--invert-match"
                                | "--word-regexp"
                                | "--fixed-strings"
                                | "--extended-regexp"
                                | "--count"
                                | "--quiet"
                                | "--only-matching"
                        ))
                    {
                        return false;
                    }
                } else if is_native_query_atom(argument) {
                    has_pattern = true;
                } else {
                    return false;
                }
            }
        }
    }
    !expects_positive_int && has_pattern
}

fn is_posix_ip_readonly(command: &str) -> bool {
    let mut arguments = command.split_whitespace().skip(1).peekable();
    // Exact spellings only: ip accepts option abbreviations, and -b means batch,
    // not brief. Never search past unknown global options for a safe-looking object.
    while arguments
        .peek()
        .is_some_and(|argument| argument.starts_with('-'))
    {
        match arguments.next() {
            Some(
                "-4" | "-6" | "-0" | "-br" | "-brief" | "-j" | "-json" | "-p" | "-pretty" | "-o"
                | "-oneline" | "-s" | "-stats" | "-statistics" | "-d" | "-details" | "-r"
                | "-resolve",
            ) => {}
            Some("-f" | "-family") => {
                if !matches!(arguments.next(), Some("inet" | "inet6" | "link")) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    if !matches!(
        arguments.next(),
        Some("address" | "addr" | "a" | "route" | "r" | "link" | "l")
    ) {
        return false;
    }
    match arguments.next() {
        None => true,
        // Once the dispatch action is explicitly a read, remaining arguments are
        // query filters. Keep them literal and reject options/expansion syntax.
        Some("show" | "list" | "lst") => arguments.all(is_native_query_atom),
        _ => false,
    }
}

fn is_native_query_atom(argument: &str) -> bool {
    !argument.is_empty()
        && !argument.starts_with('-')
        && argument.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':' | b'/' | b',')
        })
}

fn is_posix_ss_readonly(command: &str) -> bool {
    // Only no-argument diagnostic flags are accepted. In particular, never
    // lowercase short options: -K closes sockets and -D writes a dump file.
    command.split_whitespace().skip(1).all(|argument| {
        if argument.starts_with("--") {
            matches!(
                argument,
                "--help"
                    | "--version"
                    | "--no-header"
                    | "--no-queues"
                    | "--oneline"
                    | "--numeric"
                    | "--resolve"
                    | "--all"
                    | "--listening"
                    | "--options"
                    | "--extended"
                    | "--memory"
                    | "--processes"
                    | "--info"
                    | "--summary"
                    | "--ipv4"
                    | "--ipv6"
                    | "--packet"
                    | "--tcp"
                    | "--udp"
                    | "--raw"
                    | "--unix"
                    | "--sctp"
                    | "--tipc"
                    | "--vsock"
                    | "--xdp"
                    | "--mptcp"
                    | "--tos"
                    | "--cgroup"
                    | "--inet-sockopt"
            )
        } else {
            argument.strip_prefix('-').is_some_and(|flags| {
                !flags.is_empty()
                    && flags
                        .bytes()
                        .all(|flag| b"hVHQOnraloempsituwxS046M".contains(&flag))
            })
        }
    })
}

/// 判断命令是否属于受约束的网络设备只读查询。
///
/// 该门禁供 Agent 在旧 Relay 尚未识别设备命令时执行最终本地校验，不改变协议风险分类。
#[must_use]
pub fn is_network_device_readonly_command(command: &str) -> bool {
    if !is_safe_ssh_query_text(command) {
        return false;
    }
    let normalized = command
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let lower = normalized.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "display version"
            | "display current-configuration"
            | "display saved-configuration"
            | "display device"
            | "display interface brief"
            | "display ip interface brief"
            | "display vlan"
            | "display mac-address"
            | "display arp"
            | "display lldp neighbor brief"
            | "display clock"
            | "display users"
            | "display cpu-usage"
            | "display memory-usage"
            | "show version"
            | "show running-config"
            | "show startup-config"
            | "show interfaces status"
            | "show ip interface brief"
            | "show vlan brief"
            | "show mac address-table"
            | "show arp"
            | "show clock"
    )
}

/// 判断 SSH 命令是否为明确允许的单条只读查询；只分类，不改写原始命令。
#[must_use]
pub fn is_ssh_readonly_command(command: &str) -> bool {
    if !is_safe_ssh_query_text(command) {
        return false;
    }
    let words = command.split_ascii_whitespace().collect::<Vec<_>>();
    matches!(words.as_slice(), ["hostname" | "whoami"] | ["uname", "-a"])
        || is_network_device_readonly_command(command)
}

fn is_safe_ssh_query_text(command: &str) -> bool {
    !command.is_empty()
        && command.len() <= 512
        && !command.chars().any(char::is_control)
        && !command.contains([';', '|', '&', '>', '<', '`', '$', '(', ')', '\\'])
}

fn compile_patterns(patterns: &[&str]) -> Vec<Regex> {
    patterns
        .iter()
        .map(|pattern| Regex::new(pattern).expect("内置策略正则必须有效"))
        .collect()
}

/// 内存审批存储；未来壳子可以替换为持久化实现。
#[derive(Default)]
pub struct ApprovalStore {
    records: BTreeMap<ApprovalId, ApprovalRecord>,
}

impl ApprovalStore {
    /// 创建等待人工处理的审批。
    pub fn create(
        &mut self,
        session_id: SessionId,
        operation: RemoteOperation,
        now: DateTime<Utc>,
        lifetime: Duration,
    ) -> ApprovalRecord {
        let record = ApprovalRecord {
            approval_id: ApprovalId::new(),
            session_id,
            operation,
            state: ApprovalState::Pending,
            expires_at: now + lifetime,
        };
        self.records.insert(record.approval_id, record.clone());
        record
    }

    /// 为匹配的会话和完整操作消费一次已经批准的审批。
    ///
    /// 返回 `Approved` 时记录已从存储中移除，后续不能再次使用；过期记录也会在
    /// 本次检查后移除。会话或操作不匹配时返回 `None`，且不会消耗合法审批。
    pub fn consume(
        &mut self,
        session_id: SessionId,
        approval_id: ApprovalId,
        operation: &RemoteOperation,
        now: DateTime<Utc>,
    ) -> Option<ApprovalRecord> {
        let mut record = self.records.get(&approval_id)?.clone();
        if record.session_id != session_id
            || !approval_operations_match(&record.operation, operation)
        {
            return None;
        }
        match record.state {
            ApprovalState::Approved if now < record.expires_at => {
                self.records.remove(&approval_id);
                Some(record)
            }
            ApprovalState::Approved | ApprovalState::Pending if now >= record.expires_at => {
                record.state = ApprovalState::Expired;
                self.records.remove(&approval_id);
                Some(record)
            }
            _ => Some(record),
        }
    }

    /// 只在审批属于指定会话时批准或拒绝。
    pub fn decide_for_session(
        &mut self,
        session_id: SessionId,
        approval_id: ApprovalId,
        approved: bool,
        now: DateTime<Utc>,
    ) -> Option<ApprovalRecord> {
        let mut record = self.records.get(&approval_id)?.clone();
        if record.session_id != session_id {
            return None;
        }
        if now >= record.expires_at {
            record.state = ApprovalState::Expired;
            self.records.remove(&approval_id);
            return Some(record);
        }
        if record.state != ApprovalState::Pending {
            return Some(record);
        }
        record.state = if approved {
            ApprovalState::Approved
        } else {
            ApprovalState::Rejected
        };
        if approved {
            self.records.insert(approval_id, record.clone());
        } else {
            self.records.remove(&approval_id);
        }
        Some(record)
    }
}

#[cfg(test)]
mod resource_policy_tests {
    use super::*;
    #[test]
    fn resource_execution_is_always_high_risk_even_for_readonly_arguments() {
        let policy = DefaultPolicy::default();
        for operation in [
            RemoteOperation::StartResourceTool {
                tool_id: "fixture".into(),
                version: "1".into(),
                sha256: "a".repeat(64),
            },
            RemoteOperation::CallResourceTool {
                instance_id: "fixture".into(),
                tool_name: "readonly_query".into(),
                arguments: serde_json::json!({"readonly":true}),
            },
        ] {
            assert_eq!(policy.classify(&operation), RiskLevel::High);
            assert!(matches!(
                policy.evaluate(EventSource::Ai, &operation),
                PolicyDecision::RequireApproval { .. }
            ));
            assert!(matches!(
                policy.evaluate_with_mode(PermissionMode::ReadOnly, EventSource::Ai, &operation),
                PolicyDecision::Deny { .. }
            ));
            assert!(matches!(
                policy.evaluate_with_mode(
                    PermissionMode::ControllerApproved,
                    EventSource::Ai,
                    &operation
                ),
                PolicyDecision::Allow
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use remoteops_domain::{SerialLineEnding, SerialSettings, SerialTerminalProfile, ShellKind};

    use super::*;

    const PERMISSION_MODES: [PermissionMode; 4] = [
        PermissionMode::ReadOnly,
        PermissionMode::ApprovalRequired,
        PermissionMode::ControllerApproved,
        PermissionMode::FullAccess,
    ];

    // Every regression below is string-only. No shell, device or native network
    // utility is invoked, including for examples that describe modifying flags.
    fn assert_readonly_query(shell: ShellKind, command: &str, accepted: bool) {
        let policy = DefaultPolicy::default();
        let operation = RemoteOperation::RunCommand {
            shell,
            command: command.to_owned(),
            readonly: true,
            timeout_secs: None,
        };
        assert_eq!(
            policy.classify(&operation) == RiskLevel::ReadOnly,
            accepted,
            "classification: {shell:?}: {command}"
        );
        for mode in PERMISSION_MODES {
            for source in [EventSource::Ai, EventSource::Human] {
                let decision = policy.evaluate_with_mode(mode, source, &operation);
                if accepted {
                    assert_eq!(decision, PolicyDecision::Allow, "{mode:?}: {command}");
                } else {
                    assert!(
                        matches!(decision, PolicyDecision::Deny { .. }),
                        "{mode:?}: {command}: {decision:?}"
                    );
                }
            }
        }
        if !accepted {
            let operation = RemoteOperation::RunCommand {
                shell,
                command: command.to_owned(),
                readonly: false,
                timeout_secs: None,
            };
            assert!(matches!(
                policy.evaluate_with_mode(PermissionMode::ReadOnly, EventSource::Ai, &operation),
                PolicyDecision::Deny { .. }
            ));
            assert!(matches!(
                policy.evaluate_with_mode(
                    PermissionMode::ApprovalRequired,
                    EventSource::Ai,
                    &operation
                ),
                PolicyDecision::RequireApproval { .. }
            ));
            for mode in [
                PermissionMode::ControllerApproved,
                PermissionMode::FullAccess,
            ] {
                assert_eq!(
                    policy.evaluate_with_mode(mode, EventSource::Ai, &operation),
                    PolicyDecision::Allow
                );
            }
        }
    }

    #[test]
    fn powershell_literals_must_be_one_complete_nonexpanding_string() {
        for shell in [ShellKind::WindowsPowerShell, ShellKind::PowerShell] {
            for command in [
                "''",
                "\"\"",
                "'SAFE_REVIEW'",
                "'prefix''suffix'",
                "\"prefix\"\"suffix\"",
                "'format shutdown reboot'",
                "'a (parenthesized) literal'",
                "'C:\\review\\shutdown.log'",
                "'literal $name'",
            ] {
                assert_readonly_query(shell, command, true);
            }
            for command in [
                "'prefix' + (Write-Output SAFE_REVIEW) + 'suffix'",
                "\"prefix\" + (Write-Output SAFE_REVIEW) + \"suffix\"",
                "'prefix' + 'suffix'",
                "'' (Write-Output SAFE_REVIEW) ''",
                "'prefix' 'suffix'",
                "'prefix' SAFE_REVIEW 'suffix'",
                "'unterminated",
                "\"unterminated",
                "'prefix''",
                "\"$env:COMPUTERNAME\"",
                "\"$(Write-Output SAFE_REVIEW)\"",
                "\"prefix`\"suffix\"",
                "'prefix’ + (Write-Output SAFE_REVIEW) + ‘suffix'",
                "Write-Output 'prefix’ (Write-Output SAFE_REVIEW) ‘suffix'",
            ] {
                assert_readonly_query(shell, command, false);
            }
            for smart_quote in '\u{2018}'..='\u{201f}' {
                for quote in ['\'', '"'] {
                    let literal = format!(
                        "{quote}prefix{smart_quote} + (Write-Output SAFE_REVIEW) + {smart_quote}suffix{quote}"
                    );
                    assert_readonly_query(shell, &literal, false);
                    assert_readonly_query(shell, &format!("Write-Output {literal}"), false);
                }
            }
        }
    }

    #[test]
    fn cmd_readonly_plan_accepts_only_complete_literal_invocations() {
        use remoteops_domain::CmdQuery;
        assert_eq!(
            CmdQuery::parse("IPCONFIG /all"),
            Some(CmdQuery::SystemTool {
                executable: "ipconfig.exe",
                arguments: vec!["/all"]
            })
        );
        for text in [
            "whoami\n",
            "echo %PATH%",
            "hostname %OPTIONS%",
            "ver /?",
            "echo ^word",
            "ipconfig /all & ver",
            "\u{2002}whoami",
            r".\hostname",
        ] {
            assert_readonly_query(ShellKind::Cmd, text, false);
        }
    }

    #[test]
    fn arp_queries_use_only_explicit_display_options() {
        for command in [
            "arp",
            "arp /?",
            "arp -a",
            "ARP -g 192.0.2.1",
            "arp.exe -a -N 192.0.2.2 -v",
            "arp -a 192.0.2.1 -v -N 192.0.2.2",
        ] {
            assert_readonly_query(ShellKind::Cmd, command, true);
        }
        for command in [
            "arp -d 192.0.2.1",
            "arp -s 192.0.2.1 00-00-5e-00-53-01",
            "arp -a -d 192.0.2.1",
            "arp -ad",
            "arp -a -N -d",
            "arp -a -N",
            "arp -a --unknown",
            "arp -a %REVIEW_OPTIONS%",
            "arp -a 192.0.2.1 -N 999.0.0.1",
            "arp /? -d 192.0.2.1",
        ] {
            assert_readonly_query(ShellKind::Cmd, command, false);
        }
    }

    #[test]
    fn ss_queries_allow_only_diagnostic_flags() {
        for command in [
            "ss",
            "ss -lntup",
            "ss -s",
            "ss -H -4 -m -i",
            "ss --tcp --numeric --listening --processes",
            "ss --summary",
        ] {
            assert_readonly_query(ShellKind::System, command, true);
        }
        for command in [
            "ss -K",
            "ss --kill",
            "ss --kil",
            "ss --ki",
            "ss --k",
            "ss -ntK",
            "ss -Knt",
            "ss -n -K",
            "ss -D /tmp/SAFE_REVIEW_MISSING",
            "ss -nD/tmp/SAFE_REVIEW_MISSING",
            "ss --diag=/tmp/SAFE_REVIEW_MISSING",
            "ss --filter=/tmp/SAFE_REVIEW_MISSING",
            "ss --unknown",
            "ss -f inet",
            "ss $REVIEW_OPTIONS",
            "ss '-K'",
            "ss -- -K",
        ] {
            assert_readonly_query(ShellKind::System, command, false);
        }
    }

    #[test]
    fn posix_readonly_commands_reject_expansion_quotes_and_wildcards() {
        for command in [
            "cat \"-n\"",
            "cat '-n'",
            "ls $HOME",
            "grep '*.log' /tmp/SAFE_REVIEW_MISSING",
            "echo $(whoami)",
            "tail -f /var/log/syslog",
            "tail -F /var/log/syslog",
            "tail --follow /var/log/syslog",
            "grep -r secret /etc",
            "grep -R secret /etc",
            "grep -f /tmp/patterns /etc/hosts",
            "printf -v leaked hello",
            "head -n abc /etc/hosts",
        ] {
            assert_readonly_query(ShellKind::System, command, false);
        }
        for command in [
            "uname -a",
            "ls -la /tmp",
            "ps aux",
            "ps -ef",
            "netstat -tulnp",
            "df -hT",
            "head -n 20 /etc/hosts",
            "tail -n 50 /etc/hosts",
            "grep -in error /var/log/app.log",
        ] {
            assert_readonly_query(ShellKind::System, command, true);
        }
    }

    #[test]
    fn posix_readonly_tightens_ls_and_supports_common_diagnostic_forms() {
        for command in [
            "ls -R /",
            "ls -L /",
            "ls -laR /tmp",
            "ls -laL /tmp",
            "ps -eo",
            "ps -o",
            "ps %cpu",
            "ps -eo -pid",
            "ps -p",
            "tail -n + /var/log/app.log",
            "tail -n ++2 /var/log/app.log",
            "grep -m 0 error /var/log/app.log",
            "grep -A abc error /var/log/app.log",
            "grep -C 2",
            "grep '-r' /etc",
            "grep 'foo'bar /var/log/app.log",
            "grep 'foo''bar' /var/log/app.log",
            "grep 'error' '/var/log/app.log'",
            "grep 'error;id' /var/log/app.log",
            "grep 'error\nid' /var/log/app.log",
            "cat '/etc/hosts'",
        ] {
            assert_readonly_query(ShellKind::System, command, false);
        }
        for command in [
            "id -un",
            "id -Gn",
            "ps -eo pid,ppid,cmd",
            "ps -eo pid,pcpu,pmem,cmd",
            "ps -eo pid,%cpu,%mem,cmd",
            "ps -o pid,%cpu,%mem,cmd",
            "ps -p 1234",
            "tail -n +2 /var/log/app.log",
            "tail -n+2 /var/log/app.log",
            "head -n +5 /var/log/app.log",
            "grep -m 20 -A 2 -B 1 -C 3 'connection refused' /var/log/app.log",
            "grep -m10 -C2 'HTTP 500' /var/log/app.log",
            "grep -inm 5 'status=503' /var/log/app.log",
        ] {
            assert_readonly_query(ShellKind::System, command, true);
        }
    }

    #[test]
    fn ip_queries_require_ordered_options_and_read_dispatch() {
        for command in [
            "ip addr",
            "ip address show",
            "ip a",
            "ip r",
            "ip l",
            "ip -br addr",
            "ip -j -4 address show dev eth0",
            "ip -f inet6 route show table all",
            "ip -s link show dev eth0",
            "ip route list",
            "ip addr lst scope global",
            "ip addr show to 192.0.2.0/24",
        ] {
            assert_readonly_query(ShellKind::System, command, true);
        }
        for command in [
            "ip addr add 192.0.2.1/24 dev eth0",
            "ip addr a 192.0.2.1/24 dev eth0",
            "ip addr del 192.0.2.1/24 dev eth0",
            "ip addr d 192.0.2.1/24 dev eth0",
            "ip route replace default via 192.0.2.1",
            "ip route r default via 192.0.2.1",
            "ip link set dev eth0 down",
            "ip link s dev eth0 down",
            "ip -batch /tmp/SAFE_REVIEW_MISSING addr show",
            "ip -b /tmp/SAFE_REVIEW_MISSING link",
            "ip -ba /tmp/SAFE_REVIEW_MISSING route",
            "ip --batch /tmp/SAFE_REVIEW_MISSING address show",
            "ip -br -b /tmp/SAFE_REVIEW_MISSING addr",
            "ip -j --unknown addr show",
            "ip -f -batch /tmp/SAFE_REVIEW_MISSING addr show",
            "ip -f inet",
            "ip -j",
            "ip addr show -batch /tmp/SAFE_REVIEW_MISSING",
            "ip addr show $REVIEW_FILTER",
            "ip addr 'show'",
            "ip -BR addr",
            "ip addr s",
            "ip address unknown",
        ] {
            assert_readonly_query(ShellKind::System, command, false);
        }
    }

    #[test]
    fn readonly_programs_do_not_trust_arbitrary_paths_or_module_names() {
        for (shell, command) in [
            (ShellKind::System, "ls /tmp/SAFE_REVIEW_MISSING"),
            (ShellKind::Cmd, "whoami"),
            (ShellKind::PowerShell, "Get-Process"),
            (ShellKind::Cmd, "appcmd.exe list site"),
            (
                ShellKind::Cmd,
                r"C:\Windows\System32\inetsrv\appcmd.exe list site",
            ),
            (
                ShellKind::Cmd,
                r#""C:\Windows\System32\inetsrv\appcmd.exe" list site"#,
            ),
        ] {
            assert_readonly_query(shell, command, true);
        }
        for (shell, command) in [
            (ShellKind::System, "/tmp/SAFE_REVIEW_MISSING/ls"),
            (ShellKind::System, "./ls"),
            (ShellKind::System, "../ls"),
            (ShellKind::System, "/usr/bin/ls"),
            (ShellKind::System, "LS"),
            (ShellKind::Cmd, r"C:\SAFE_REVIEW_MISSING\whoami"),
            (ShellKind::Cmd, r".\whoami"),
            (ShellKind::Cmd, r"C:whoami"),
            (ShellKind::Cmd, "C:/SAFE_REVIEW_MISSING/whoami"),
            (ShellKind::Cmd, r"\\SAFE_REVIEW_MISSING\tools\whoami"),
            (
                ShellKind::Cmd,
                r"C:\SAFE_REVIEW_MISSING\appcmd.exe list site",
            ),
            (
                ShellKind::Cmd,
                r"D:\Windows\System32\inetsrv\appcmd.exe list site",
            ),
            (
                ShellKind::Cmd,
                r"C:\Windows\System32\inetsrv\..\appcmd.exe list site",
            ),
            (ShellKind::PowerShell, r"ReviewModule\Get-Process"),
            (ShellKind::PowerShell, r"C:\SAFE_REVIEW_MISSING\Get-Process"),
        ] {
            assert_readonly_query(shell, command, false);
        }
    }

    #[test]
    fn high_risk_words_in_query_data_are_not_command_invocations() {
        for (shell, command) in [
            (
                ShellKind::PowerShell,
                "Get-Content C:\\review\\shutdown.log",
            ),
            (
                ShellKind::PowerShell,
                "Write-Output 'format diskpart reboot'",
            ),
            (ShellKind::PowerShell, "Get-Command Format-Table"),
            (ShellKind::PowerShell, "Get-Service -Name shutdown"),
            (ShellKind::Cmd, "echo restart-computer format"),
            (ShellKind::System, "cat /tmp/shutdown.log"),
            (ShellKind::System, "grep format /tmp/SAFE_REVIEW_MISSING"),
        ] {
            assert_readonly_query(shell, command, true);
        }
        let policy = DefaultPolicy::default();
        for command in [
            "Format-Table -AutoSize",
            "Format-List Name",
            "Get-Process | Format-Table",
            "Get-Process; Get-Service",
        ] {
            let operation = RemoteOperation::RunCommand {
                shell: ShellKind::PowerShell,
                command: command.to_owned(),
                readonly: true,
                timeout_secs: None,
            };
            assert_eq!(
                policy.classify(&operation),
                RiskLevel::Mutating,
                "{command}"
            );
            assert_readonly_query(ShellKind::PowerShell, command, false);
        }
    }

    #[test]
    fn genuine_high_risk_invocations_still_require_human_approval() {
        let policy = DefaultPolicy::default();
        for (shell, command) in [
            (ShellKind::Cmd, "format X:"),
            (ShellKind::Cmd, "FORMAT.EXE X:"),
            (ShellKind::Cmd, "format.com X:"),
            (ShellKind::Cmd, "format. X:"),
            (ShellKind::Cmd, "C:format.exe X:"),
            (ShellKind::Cmd, r"C:\Windows\System32\format.exe X:"),
            (ShellKind::Cmd, "diskpart"),
            (ShellKind::Cmd, "bcdedit /enum"),
            (ShellKind::Cmd, "cipher.exe /w:X:\\SAFE_REVIEW_MISSING"),
            (ShellKind::Cmd, "sc.exe stop SAFE_REVIEW_MISSING"),
            (
                ShellKind::Cmd,
                r"sc.exe \\review.example stop SAFE_REVIEW_MISSING",
            ),
            (ShellKind::Cmd, "reg.exe delete HKCU\\SAFE_REVIEW_MISSING"),
            (ShellKind::Cmd, "echo SAFE_REVIEW & shutdown /?"),
            (ShellKind::Cmd, "if exist SAFE_REVIEW_MISSING shutdown /?"),
            (ShellKind::PowerShell, "Restart-Computer -WhatIf"),
            (ShellKind::PowerShell, "Get-Process | Stop-Service -WhatIf"),
            (ShellKind::PowerShell, "& 'Restart-Computer' -WhatIf"),
            (
                ShellKind::PowerShell,
                "Write-Output (Restart-Computer -WhatIf)",
            ),
            (
                ShellKind::PowerShell,
                "Set-ExecutionPolicy Restricted -WhatIf",
            ),
            (
                ShellKind::PowerShell,
                "Invoke-Expression 'Write-Output SAFE_REVIEW'",
            ),
            (ShellKind::System, "echo SAFE_REVIEW; reboot --help"),
            (ShellKind::System, "/sbin/reboot --help"),
            (ShellKind::System, "sh -c 'echo SAFE_REVIEW'"),
            (ShellKind::System, "REVIEW=value reboot --help"),
        ] {
            let operation = RemoteOperation::RunCommand {
                shell,
                command: command.to_owned(),
                readonly: false,
                timeout_secs: None,
            };
            assert_eq!(policy.classify(&operation), RiskLevel::High, "{command}");
            for source in [EventSource::Ai, EventSource::Human] {
                assert!(
                    matches!(
                        policy.evaluate_with_mode(
                            PermissionMode::ApprovalRequired,
                            source,
                            &operation
                        ),
                        PolicyDecision::RequireApproval {
                            risk: RiskLevel::High,
                            ..
                        }
                    ),
                    "{command}"
                );
            }
            assert_readonly_query(shell, command, false);
        }
    }

    #[test]
    fn ai_readonly_command_is_allowed() {
        let policy = DefaultPolicy::default();
        let operation = RemoteOperation::RunCommand {
            shell: ShellKind::WindowsPowerShell,
            command: "Get-Process".to_owned(),
            readonly: true,
            timeout_secs: None,
        };

        assert_eq!(
            policy.evaluate(EventSource::Ai, &operation),
            PolicyDecision::Allow
        );
    }

    #[test]
    fn false_readonly_declaration_is_denied() {
        let policy = DefaultPolicy::default();
        let operation = RemoteOperation::RunCommand {
            shell: ShellKind::WindowsPowerShell,
            command: "Remove-Item C:\\temp\\a.txt".to_owned(),
            readonly: true,
            timeout_secs: None,
        };

        assert!(matches!(
            policy.evaluate(EventSource::Ai, &operation),
            PolicyDecision::Deny { .. }
        ));
    }

    #[test]
    fn unknown_readonly_commands_are_denied() {
        let policy = DefaultPolicy::default();
        for command in [
            "Set-ItemProperty HKCU:\\Software\\RemoteOps Enabled 1",
            "Clear-Content C:\\temp\\remoteops.txt",
            "net user remoteops Temp123! /add",
            "schtasks /create /tn RemoteOps /tr calc.exe /sc once /st 23:59",
            "Invoke-WebRequest https://example.test/tool.exe -OutFile C:\\temp\\tool.exe",
        ] {
            let operation = RemoteOperation::RunCommand {
                shell: ShellKind::WindowsPowerShell,
                command: command.to_owned(),
                readonly: true,
                timeout_secs: None,
            };
            assert!(
                matches!(
                    policy.evaluate(EventSource::Ai, &operation),
                    PolicyDecision::Deny { .. }
                ),
                "未知命令必须拒绝：{command}"
            );
        }
    }

    #[test]
    fn structured_readonly_commands_are_allowed() {
        let policy = DefaultPolicy::default();
        for (shell, command) in [
            (ShellKind::WindowsPowerShell, "Get-NetTCPConnection"),
            (
                ShellKind::WindowsPowerShell,
                "Get-CimInstance Win32_OperatingSystem",
            ),
            (ShellKind::WindowsPowerShell, "Get-Host"),
            (ShellKind::WindowsPowerShell, "$env:COMPUTERNAME"),
            (ShellKind::Cmd, "ipconfig /all"),
            (ShellKind::Cmd, "echo %COMPUTERNAME%"),
            (ShellKind::Cmd, "appcmd list site"),
            (
                ShellKind::Cmd,
                "C:\\Windows\\System32\\inetsrv\\appcmd.exe list apppool /text:name",
            ),
            (ShellKind::System, "printf REMOTEOPS_OK"),
        ] {
            let operation = RemoteOperation::RunCommand {
                shell,
                command: command.to_owned(),
                readonly: true,
                timeout_secs: None,
            };
            assert_eq!(
                policy.evaluate(EventSource::Ai, &operation),
                PolicyDecision::Allow,
                "白名单命令应允许：{command}"
            );
        }
    }

    #[test]
    fn directory_diagnostic_can_be_split_into_readonly_queries() {
        let policy = DefaultPolicy::default();
        for shell in [ShellKind::WindowsPowerShell, ShellKind::PowerShell] {
            for command in [
                "$env:LOCALAPPDATA",
                r"Get-ChildItem -LiteralPath 'C:\Users\example\AppData\Local\A HUB' -Recurse -Depth 2 -ErrorAction SilentlyContinue",
                r"Get-ChildItem -LiteralPath 'C:\Program Files' -Directory -ErrorAction SilentlyContinue",
                r"Get-ChildItem -LiteralPath 'C:\Program Files (x86)' -Directory -ErrorAction SilentlyContinue",
            ] {
                let operation = RemoteOperation::RunCommand {
                    shell,
                    command: command.to_owned(),
                    readonly: true,
                    timeout_secs: None,
                };
                assert_eq!(
                    policy.evaluate(EventSource::Ai, &operation),
                    PolicyDecision::Allow,
                    "拆分后的目录查询应允许：{shell:?} {command}"
                );
            }
        }
    }

    #[test]
    fn composite_directory_diagnostic_is_denied_in_every_permission_mode() {
        let policy = DefaultPolicy::default();
        let command = r#"Write-Output '=== A HUB in LOCALAPPDATA ==='; Get-ChildItem "$env:LOCALAPPDATA\A HUB" -Recurse -Depth 2 -ErrorAction SilentlyContinue | Select-Object FullName,Length | Format-Table -AutoSize | Out-String -Width 300; Write-Output '=== A HUB install dirs ==='; Get-ChildItem -Path 'C:\Program Files','C:\Program Files (x86)' -Directory -ErrorAction SilentlyContinue | Where-Object { $_.Name -match 'HUB|Rapoo|雷柏' } | Select-Object FullName"#;
        for shell in [ShellKind::WindowsPowerShell, ShellKind::PowerShell] {
            let operation = RemoteOperation::RunCommand {
                shell,
                command: command.to_owned(),
                readonly: true,
                timeout_secs: None,
            };
            for mode in [
                PermissionMode::ReadOnly,
                PermissionMode::ApprovalRequired,
                PermissionMode::ControllerApproved,
                PermissionMode::FullAccess,
            ] {
                assert!(
                    matches!(
                        policy.evaluate_with_mode(mode, EventSource::Ai, &operation),
                        PolicyDecision::Deny { .. }
                    ),
                    "复合查询不能通过权限切换绕过只读校验：{shell:?} {mode:?}"
                );
            }
        }
    }

    #[test]
    fn appcmd_only_allows_constrained_list_queries() {
        let policy = DefaultPolicy::default();
        for command in [
            "appcmd add site /name:test",
            "appcmd delete site test",
            "appcmd set site test /serverAutoStart:false",
            "appcmd start site test",
            "appcmd stop site test",
            "appcmd recycle apppool test",
            "appcmd list site > C:\\temp\\sites.txt",
            "appcmd list site & whoami",
        ] {
            let operation = RemoteOperation::RunCommand {
                shell: ShellKind::Cmd,
                command: command.to_owned(),
                readonly: true,
                timeout_secs: None,
            };
            assert!(
                matches!(
                    policy.evaluate(EventSource::Ai, &operation),
                    PolicyDecision::Deny { .. }
                ),
                "非受约束 appcmd 查询必须拒绝：{command}"
            );
        }
    }

    #[test]
    fn shell_specific_literal_and_environment_reads_do_not_cross_interpreters() {
        let policy = DefaultPolicy::default();
        for (shell, command) in [
            (ShellKind::Cmd, "\"calc.exe\""),
            (ShellKind::Cmd, "$env:COMPUTERNAME"),
            (ShellKind::System, "'touch /tmp/remoteops-policy-test'"),
        ] {
            let operation = RemoteOperation::RunCommand {
                shell,
                command: command.to_owned(),
                readonly: true,
                timeout_secs: None,
            };
            assert!(matches!(
                policy.evaluate(EventSource::Ai, &operation),
                PolicyDecision::Deny { .. }
            ));
        }
    }

    #[test]
    fn powershell_readonly_commands_reject_nested_expressions_and_side_effect_parameters() {
        let policy = DefaultPolicy::default();
        for command in [
            "Write-Output (Set-Content -LiteralPath C:\\temp\\a.txt -Value bypass)",
            "Get-Item (Remove-Item -LiteralPath C:\\temp\\a.txt -PassThru)",
            "Get-Process ([System.IO.File]::WriteAllText('C:\\temp\\a.txt','bypass'))",
            "Get-Process -OutVariable captured",
            "Get-Process -OutVariable:captured",
            "Get-Process $pid",
        ] {
            let operation = RemoteOperation::RunCommand {
                shell: ShellKind::WindowsPowerShell,
                command: command.to_owned(),
                readonly: true,
                timeout_secs: None,
            };
            assert!(
                matches!(
                    policy.evaluate(EventSource::Ai, &operation),
                    PolicyDecision::Deny { .. }
                ),
                "包含表达式或变量副作用的命令必须拒绝：{command}"
            );
        }
    }

    #[test]
    fn persistent_shell_classification_uses_bound_shell_kind() {
        let policy = DefaultPolicy::default();
        let operation = RemoteOperation::RunShellCommand {
            shell_id: remoteops_domain::ShellId::new(),
            shell: ShellKind::PowerShell,
            command: "sc query C:\\temp\\unexpected.txt".to_owned(),
            readonly: true,
            timeout_secs: None,
        };

        assert!(matches!(
            policy.evaluate(EventSource::Ai, &operation),
            PolicyDecision::Deny { .. }
        ));

        let stateful_read = RemoteOperation::RunShellCommand {
            shell_id: remoteops_domain::ShellId::new(),
            shell: ShellKind::PowerShell,
            command: "Get-Process".to_owned(),
            readonly: true,
            timeout_secs: None,
        };
        assert!(matches!(
            policy.evaluate(EventSource::Ai, &stateful_read),
            PolicyDecision::Deny { .. }
        ));
    }

    #[test]
    fn structured_huawei_display_query_is_allowed_without_raw_write_approval() {
        let policy = DefaultPolicy::default();
        let operation = RemoteOperation::RunSerialQuery {
            serial_session_id: "serial-1".to_owned(),
            command: "display interface brief".to_owned(),
            line_ending: SerialLineEnding::Cr,
            profile: SerialTerminalProfile::HuaweiVrp,
            overall_timeout_millis: 30_000,
            idle_timeout_millis: 1_200,
            max_bytes: 128 * 1024,
            max_pages: 50,
            readonly: true,
        };
        assert_eq!(
            policy.evaluate(EventSource::Ai, &operation),
            PolicyDecision::Allow
        );
    }

    #[test]
    fn network_device_readonly_commands_are_strictly_bounded() {
        for command in [
            "display version",
            "display current-configuration",
            "show running-config",
            "show ip interface brief",
        ] {
            assert!(is_network_device_readonly_command(command), "{command}");
        }
        for command in [
            "system-view",
            "reboot",
            "display version | save flash:/version.txt",
            "show running-config; reload",
            "undo interface GigabitEthernet1/0/1",
        ] {
            assert!(!is_network_device_readonly_command(command), "{command}");
        }
    }

    #[test]
    fn ssh_readonly_queries_preserve_case_and_reject_raw_injection() {
        for command in [
            "hostname",
            "whoami",
            "uname -a",
            "  uname   -a  ",
            "display version",
        ] {
            assert!(is_ssh_readonly_command(command), "{command:?}");
        }
        for command in [
            "Hostname",
            "WHOAMI",
            "UNAME -a",
            "uname -A",
            "uname",
            "hostname -f",
            "whoami /all",
            "uname -a -r",
            "hostname\n",
            "display\nversion",
            "display\rversion",
            "display\tversion",
            "hostname;whoami",
            "hostname && whoami",
            "hostname | whoami",
            "hostname > file",
            "hostname $(whoami)",
            "hostname `whoami`",
            "hostname\0",
            "hostname\u{1b}",
            "uname\u{a0}-a",
        ] {
            assert!(!is_ssh_readonly_command(command), "{command:?}");
        }
        assert!(!is_ssh_readonly_command(&format!(
            "{}hostname",
            " ".repeat(513)
        )));
        assert!(!is_network_device_readonly_command("display\nversion"));
    }

    #[test]
    fn ssh_policy_uses_only_network_device_readonly_allowlist() {
        let policy = DefaultPolicy::default();
        for (command, expected) in [
            ("display version", RiskLevel::ReadOnly),
            ("hostname", RiskLevel::ReadOnly),
            ("ip route", RiskLevel::High),
            ("ip link set eth0 down", RiskLevel::High),
        ] {
            let operation = RemoteOperation::RunSsh {
                host: "192.0.2.10".to_owned(),
                port: 22,
                username: "admin".to_owned(),
                identity_file: None,
                known_hosts_file: None,
                command: command.to_owned(),
                readonly: false,
            };
            assert_eq!(policy.classify(&operation), expected, "{command}");
        }
    }

    #[test]
    fn posix_readonly_classifier_rejects_mutating_arguments() {
        let policy = DefaultPolicy::default();
        for command in [
            "hostname new-name",
            "date -s 2030-01-01",
            "ip link set eth0 down",
            "ip route add default via 192.0.2.1",
            "cat --output=/tmp/remoteops-policy-test /etc/hosts",
        ] {
            let operation = RemoteOperation::RunCommand {
                shell: ShellKind::System,
                command: command.to_owned(),
                readonly: true,
                timeout_secs: None,
            };
            assert!(
                matches!(
                    policy.evaluate(EventSource::Ai, &operation),
                    PolicyDecision::Deny { .. }
                ),
                "包含修改参数的 POSIX 命令必须拒绝：{command}"
            );
        }
    }

    #[test]
    fn false_readonly_serial_query_is_denied_and_mutating_query_requires_approval() {
        let policy = DefaultPolicy::default();
        let readonly_lie = RemoteOperation::RunSerialQuery {
            serial_session_id: "serial-1".to_owned(),
            command: "system-view".to_owned(),
            line_ending: SerialLineEnding::Cr,
            profile: SerialTerminalProfile::HuaweiVrp,
            overall_timeout_millis: 30_000,
            idle_timeout_millis: 1_200,
            max_bytes: 128 * 1024,
            max_pages: 50,
            readonly: true,
        };
        assert!(matches!(
            policy.evaluate(EventSource::Ai, &readonly_lie),
            PolicyDecision::Deny { .. }
        ));

        let mutating = RemoteOperation::RunSerialQuery {
            serial_session_id: "serial-1".to_owned(),
            command: "system-view".to_owned(),
            line_ending: SerialLineEnding::Cr,
            profile: SerialTerminalProfile::HuaweiVrp,
            overall_timeout_millis: 30_000,
            idle_timeout_millis: 1_200,
            max_bytes: 128 * 1024,
            max_pages: 50,
            readonly: false,
        };
        assert!(matches!(
            policy.evaluate(EventSource::Ai, &mutating),
            PolicyDecision::RequireApproval {
                risk: RiskLevel::Mutating,
                ..
            }
        ));
    }

    #[test]
    fn readonly_serial_batch_denies_mixed_write_command_and_allows_pure_display() {
        let policy = DefaultPolicy::default();
        let pure_readonly = RemoteOperation::RunSerialBatch {
            serial_session_id: "serial-1".to_owned(),
            commands: vec![
                "display version".to_owned(),
                "display ip interface brief".to_owned(),
            ],
            line_ending: SerialLineEnding::Cr,
            profile: SerialTerminalProfile::HuaweiVrp,
            stop_on_error: true,
            expect_rules: Vec::new(),
            max_expect_rounds: 6,
            per_command_timeout_millis: 30_000,
            overall_timeout_millis: 180_000,
            idle_timeout_millis: 1_200,
            max_bytes_per_command: 128 * 1024,
            max_pages_per_command: 50,
            readonly: true,
        };
        assert_eq!(
            policy.evaluate_with_mode(PermissionMode::ReadOnly, EventSource::Ai, &pure_readonly),
            PolicyDecision::Allow
        );

        let mixed_readonly = RemoteOperation::RunSerialBatch {
            serial_session_id: "serial-1".to_owned(),
            commands: vec!["display version".to_owned(), "system-view".to_owned()],
            line_ending: SerialLineEnding::Cr,
            profile: SerialTerminalProfile::HuaweiVrp,
            stop_on_error: true,
            expect_rules: Vec::new(),
            max_expect_rounds: 6,
            per_command_timeout_millis: 30_000,
            overall_timeout_millis: 180_000,
            idle_timeout_millis: 1_200,
            max_bytes_per_command: 128 * 1024,
            max_pages_per_command: 50,
            readonly: true,
        };
        assert!(matches!(
            policy
                .evaluate_with_mode(PermissionMode::FullAccess, EventSource::Ai, &mixed_readonly,),
            PolicyDecision::Deny { .. }
        ));

        let mutating = RemoteOperation::RunSerialBatch {
            serial_session_id: "serial-1".to_owned(),
            commands: vec!["system-view".to_owned(), "stp disable".to_owned()],
            line_ending: SerialLineEnding::Cr,
            profile: SerialTerminalProfile::HuaweiVrp,
            stop_on_error: true,
            expect_rules: vec![remoteops_domain::SerialExpectRule {
                pattern: "[Y/N]:".to_owned(),
                reply: "Y".to_owned(),
                is_regex: false,
                append_line_ending: true,
            }],
            max_expect_rounds: 6,
            per_command_timeout_millis: 30_000,
            overall_timeout_millis: 180_000,
            idle_timeout_millis: 1_200,
            max_bytes_per_command: 128 * 1024,
            max_pages_per_command: 50,
            readonly: false,
        };
        assert!(matches!(
            policy.evaluate(EventSource::Ai, &mutating),
            PolicyDecision::RequireApproval {
                risk: RiskLevel::High,
                ..
            }
        ));
        assert_eq!(
            policy.evaluate_with_mode(PermissionMode::FullAccess, EventSource::Ai, &mutating),
            PolicyDecision::Allow
        );
    }

    #[test]
    fn writable_serial_always_requires_approval_outside_readonly_mode() {
        let policy = DefaultPolicy::default();
        let operation = RemoteOperation::WriteSerial {
            serial_session_id: "serial-1".to_owned(),
            byte_count: 2,
            sha256: "00".repeat(32),
        };

        for permission_mode in [PermissionMode::ApprovalRequired, PermissionMode::FullAccess] {
            for source in [EventSource::Human, EventSource::Ai] {
                assert!(matches!(
                    policy.evaluate_with_mode(permission_mode, source, &operation),
                    PolicyDecision::RequireApproval {
                        risk: RiskLevel::Mutating,
                        ..
                    }
                ));
            }
        }
        assert!(matches!(
            policy.evaluate_with_mode(PermissionMode::ReadOnly, EventSource::Human, &operation),
            PolicyDecision::Deny { .. }
        ));
    }

    #[test]
    fn high_risk_human_command_still_requires_approval() {
        let policy = DefaultPolicy::default();
        let operation = RemoteOperation::RunCommand {
            shell: ShellKind::WindowsPowerShell,
            command: "Restart-Computer".to_owned(),
            readonly: false,
            timeout_secs: None,
        };

        assert!(matches!(
            policy.evaluate(EventSource::Human, &operation),
            PolicyDecision::RequireApproval {
                risk: RiskLevel::High,
                ..
            }
        ));
    }

    #[test]
    fn permission_modes_enforce_readonly_approval_and_full_access() {
        let policy = DefaultPolicy::default();
        let operation = RemoteOperation::RunCommand {
            shell: ShellKind::WindowsPowerShell,
            command: "Set-Content -Path C:\\temp\\remoteops.txt -Value ok".to_owned(),
            readonly: false,
            timeout_secs: None,
        };

        assert!(matches!(
            policy.evaluate_with_mode(PermissionMode::ReadOnly, EventSource::Ai, &operation),
            PolicyDecision::Deny { .. }
        ));
        assert!(matches!(
            policy.evaluate_with_mode(
                PermissionMode::ApprovalRequired,
                EventSource::Ai,
                &operation
            ),
            PolicyDecision::RequireApproval { .. }
        ));
        assert_eq!(
            policy.evaluate_with_mode(
                PermissionMode::ControllerApproved,
                EventSource::Ai,
                &operation
            ),
            PolicyDecision::Allow
        );
        assert_eq!(
            policy.evaluate_with_mode(PermissionMode::FullAccess, EventSource::Ai, &operation),
            PolicyDecision::Allow
        );
    }

    #[test]
    fn ssh_permission_modes_enforce_readonly_approval_and_full_access() {
        let policy = DefaultPolicy::default();
        let operation = RemoteOperation::RunSsh {
            host: "192.0.2.10".to_owned(),
            port: 22,
            username: "operator".to_owned(),
            identity_file: None,
            known_hosts_file: None,
            command: "system-view".to_owned(),
            readonly: false,
        };

        assert!(matches!(
            policy.evaluate_with_mode(PermissionMode::ReadOnly, EventSource::Ai, &operation),
            PolicyDecision::Deny { .. }
        ));
        assert!(matches!(
            policy.evaluate_with_mode(
                PermissionMode::ApprovalRequired,
                EventSource::Ai,
                &operation,
            ),
            PolicyDecision::RequireApproval {
                risk: RiskLevel::High,
                ..
            }
        ));
        assert_eq!(
            policy.evaluate_with_mode(
                PermissionMode::ControllerApproved,
                EventSource::Ai,
                &operation,
            ),
            PolicyDecision::Allow
        );
        assert_eq!(
            policy.evaluate_with_mode(PermissionMode::FullAccess, EventSource::Ai, &operation),
            PolicyDecision::Allow
        );
    }

    #[test]
    fn controller_approved_allows_writable_serial_after_local_confirmation() {
        let operation = RemoteOperation::WriteSerial {
            serial_session_id: "serial-1".to_owned(),
            byte_count: 2,
            sha256: "00".repeat(32),
        };

        assert_eq!(
            DefaultPolicy::default().evaluate_with_mode(
                PermissionMode::ControllerApproved,
                EventSource::Ai,
                &operation
            ),
            PolicyDecision::Allow
        );
    }

    #[test]
    fn ai_local_download_overwrite_requires_approval() {
        let policy = DefaultPolicy::default();
        let safe_download = RemoteOperation::DownloadFile {
            remote_path: "logs/diagnostic.txt".to_owned(),
            overwrite_local: false,
        };
        let overwrite = RemoteOperation::DownloadFile {
            remote_path: "logs/diagnostic.txt".to_owned(),
            overwrite_local: true,
        };

        assert_eq!(
            policy.evaluate(EventSource::Ai, &safe_download),
            PolicyDecision::Allow
        );
        assert!(matches!(
            policy.evaluate(EventSource::Ai, &overwrite),
            PolicyDecision::RequireApproval {
                risk: RiskLevel::Mutating,
                ..
            }
        ));
    }

    #[test]
    fn approved_record_is_checked_for_expiry_and_consumed_once() {
        let mut approvals = ApprovalStore::default();
        let session_id = SessionId::new();
        let now = Utc::now();
        let operation = RemoteOperation::RunCommand {
            shell: ShellKind::WindowsPowerShell,
            command: "Restart-Computer".to_owned(),
            readonly: false,
            timeout_secs: None,
        };
        let record = approvals.create(session_id, operation.clone(), now, Duration::minutes(5));

        assert_eq!(
            approvals
                .consume(session_id, record.approval_id, &operation, now)
                .expect("待审批记录应存在")
                .state,
            ApprovalState::Pending
        );
        assert_eq!(
            approvals
                .decide_for_session(session_id, record.approval_id, true, now)
                .expect("人工审批应成功")
                .state,
            ApprovalState::Approved
        );
        assert_eq!(
            approvals
                .consume(session_id, record.approval_id, &operation, now)
                .expect("首次消费应成功")
                .state,
            ApprovalState::Approved
        );
        assert!(
            approvals
                .consume(session_id, record.approval_id, &operation, now)
                .is_none()
        );
    }

    #[test]
    fn approved_record_cannot_be_consumed_after_expiry() {
        let mut approvals = ApprovalStore::default();
        let session_id = SessionId::new();
        let now = Utc::now();
        let operation = RemoteOperation::RunCommand {
            shell: ShellKind::WindowsPowerShell,
            command: "Restart-Computer".to_owned(),
            readonly: false,
            timeout_secs: None,
        };
        let record = approvals.create(session_id, operation.clone(), now, Duration::seconds(1));
        approvals
            .decide_for_session(session_id, record.approval_id, true, now)
            .expect("人工审批应成功");

        assert_eq!(
            approvals
                .consume(
                    session_id,
                    record.approval_id,
                    &operation,
                    now + Duration::seconds(2),
                )
                .expect("过期状态应返回")
                .state,
            ApprovalState::Expired
        );
        assert!(
            approvals
                .consume(
                    session_id,
                    record.approval_id,
                    &operation,
                    now + Duration::seconds(2),
                )
                .is_none()
        );
    }

    #[test]
    fn upload_approval_matches_chunked_begin_only_for_same_security_fields() {
        let approved = RemoteOperation::UploadFile {
            remote_path: "nested/file.bin".to_owned(),
            size: 123,
            sha256: "a".repeat(64),
            overwrite: true,
            executable: false,
        };
        let requested = RemoteOperation::BeginUploadFile {
            transfer_id: remoteops_domain::FileTransferId::new(),
            remote_path: "nested/file.bin".to_owned(),
            size: 123,
            sha256: "A".repeat(64),
            overwrite: true,
            executable: false,
        };

        assert!(approval_operations_match(&approved, &requested));
        let mut different = requested.clone();
        if let RemoteOperation::BeginUploadFile { size, .. } = &mut different {
            *size += 1;
        }
        assert!(!approval_operations_match(&approved, &different));

        let mut different_exec = requested.clone();
        if let RemoteOperation::BeginUploadFile { executable, .. } = &mut different_exec {
            *executable = true;
        }
        assert!(!approval_operations_match(&approved, &different_exec));
    }

    #[test]
    fn expired_pending_record_cannot_be_approved_later() {
        let mut approvals = ApprovalStore::default();
        let session_id = SessionId::new();
        let now = Utc::now();
        let operation = RemoteOperation::UploadFile {
            remote_path: "C:\\temp\\remoteops.txt".to_owned(),
            size: 9,
            sha256: "a".repeat(64),
            overwrite: false,
            executable: false,
        };
        let record = approvals.create(session_id, operation.clone(), now, Duration::seconds(1));

        assert_eq!(
            approvals
                .decide_for_session(
                    session_id,
                    record.approval_id,
                    true,
                    now + Duration::seconds(1),
                )
                .expect("首次触达过期审批时应返回过期状态")
                .state,
            ApprovalState::Expired
        );
        assert!(
            approvals
                .decide_for_session(
                    session_id,
                    record.approval_id,
                    true,
                    now + Duration::seconds(2),
                )
                .is_none(),
            "过期审批从存储移除后不得再次批准"
        );
        assert!(
            approvals
                .consume(
                    session_id,
                    record.approval_id,
                    &operation,
                    now + Duration::seconds(2),
                )
                .is_none(),
            "过期审批不得用于执行"
        );
    }

    #[test]
    fn rejected_record_is_terminal_and_cannot_be_reused() {
        let mut approvals = ApprovalStore::default();
        let session_id = SessionId::new();
        let now = Utc::now();
        let operation = RemoteOperation::OpenSerial {
            port_name: "COM3".to_owned(),
            settings: SerialSettings::default(),
            writable: true,
        };
        let record = approvals.create(session_id, operation.clone(), now, Duration::minutes(5));

        assert_eq!(
            approvals
                .decide_for_session(session_id, record.approval_id, false, now)
                .expect("拒绝决定应成功")
                .state,
            ApprovalState::Rejected
        );
        assert!(
            approvals
                .decide_for_session(session_id, record.approval_id, true, now)
                .is_none(),
            "被拒绝的审批不得改为批准"
        );
        assert!(
            approvals
                .consume(session_id, record.approval_id, &operation, now)
                .is_none(),
            "被拒绝的审批不得用于执行"
        );
    }

    #[test]
    fn mismatched_target_does_not_consume_valid_approval() {
        let mut approvals = ApprovalStore::default();
        let session_id = SessionId::new();
        let now = Utc::now();
        let operation = RemoteOperation::UploadFile {
            remote_path: "C:\\temp\\remoteops.txt".to_owned(),
            size: 9,
            sha256: "a".repeat(64),
            overwrite: false,
            executable: false,
        };
        let record = approvals.create(session_id, operation.clone(), now, Duration::minutes(5));
        approvals
            .decide_for_session(session_id, record.approval_id, true, now)
            .expect("人工审批应成功");
        let different_operation = RemoteOperation::UploadFile {
            remote_path: "C:\\temp\\other.txt".to_owned(),
            size: 9,
            sha256: "a".repeat(64),
            overwrite: false,
            executable: false,
        };

        assert!(
            approvals
                .consume(SessionId::new(), record.approval_id, &operation, now,)
                .is_none(),
            "不同 session_id 不得消费审批"
        );
        assert!(
            approvals
                .consume(session_id, record.approval_id, &different_operation, now,)
                .is_none(),
            "不同操作不得消费审批"
        );
        assert_eq!(
            approvals
                .consume(session_id, record.approval_id, &operation, now)
                .expect("匹配的审批仍应可以消费")
                .state,
            ApprovalState::Approved
        );
    }

    #[test]
    fn visual_observation_is_read_only_but_input_requires_approval() {
        let policy = DefaultPolicy::default();
        let observe = RemoteOperation::VisualObserve {
            include_screenshot: true,
            include_ui_tree: true,
            display_id: None,
        };
        assert_eq!(
            policy.evaluate(EventSource::Ai, &observe),
            PolicyDecision::Allow
        );

        let focus = RemoteOperation::VisualFocusWindow {
            window_fingerprint: "a".repeat(64),
        };
        assert_eq!(policy.classify(&focus), RiskLevel::Mutating);
        assert!(matches!(
            policy.evaluate(EventSource::Ai, &focus),
            PolicyDecision::RequireApproval {
                risk: RiskLevel::Mutating,
                ..
            }
        ));
        assert!(matches!(
            policy.evaluate_with_mode(PermissionMode::ReadOnly, EventSource::Ai, &focus),
            PolicyDecision::Deny { .. }
        ));
        assert_eq!(
            policy.evaluate_with_mode(PermissionMode::FullAccess, EventSource::Ai, &focus),
            PolicyDecision::Allow
        );

        let input = RemoteOperation::VisualSendInput {
            target: remoteops_domain::VisualTarget::Coordinate {
                window_fingerprint: "window".to_owned(),
                display_id: "display-0".to_owned(),
                x: 1,
                y: 1,
                screenshot_scale_percent: 100,
                end_x: None,
                end_y: None,
            },
            input: "click".to_owned(),
        };
        assert!(matches!(
            policy.evaluate(EventSource::Ai, &input),
            PolicyDecision::RequireApproval {
                risk: RiskLevel::High,
                ..
            }
        ));
    }

    #[test]
    fn readonly_mode_denies_chunked_upload_write_and_complete_for_human_and_ai() {
        let policy = DefaultPolicy::default();
        let transfer_id = remoteops_domain::FileTransferId::new();
        let operations = [
            RemoteOperation::UploadFileChunk {
                transfer_id,
                offset: 0,
                size: 16,
                sha256: "a".repeat(64),
            },
            RemoteOperation::CompleteUploadFile { transfer_id },
        ];

        for operation in &operations {
            for source in [EventSource::Human, EventSource::Ai] {
                assert!(
                    matches!(
                        policy.evaluate_with_mode(PermissionMode::ReadOnly, source, operation),
                        PolicyDecision::Deny { .. }
                    ),
                    "只读模式必须拒绝 {source:?} 发起的 {operation:?}"
                );
            }
            for mode in [
                PermissionMode::ApprovalRequired,
                PermissionMode::ControllerApproved,
                PermissionMode::FullAccess,
            ] {
                for source in [EventSource::Human, EventSource::Ai] {
                    assert_eq!(
                        policy.evaluate_with_mode(mode, source, operation),
                        PolicyDecision::Allow,
                        "{mode:?} 模式下应保持既有分块上传放行行为"
                    );
                }
            }
        }
    }

    #[test]
    fn posix_systemctl_status_allows_only_safe_single_unit_queries() {
        for command in [
            "systemctl status remoteops-agent.service",
            "systemctl status nginx",
            "systemctl status postgresql@16-main.service --no-pager --full --no-legend -n 50",
            "systemctl --no-pager status app_v1:prod.service --lines 200",
            "systemctl status remoteops-agent --lines=1",
        ] {
            assert_readonly_query(ShellKind::System, command, true);
        }

        let long_unit = format!("systemctl status {}", "a".repeat(129));
        for command in [
            "systemctl status",
            "systemctl status a.service b.service",
            "systemctl restart remoteops-agent.service",
            "systemctl stop remoteops-agent.service",
            "systemctl start remoteops-agent.service",
            "systemctl edit remoteops-agent.service",
            "systemctl cat remoteops-agent.service",
            "systemctl status --host=root@10.0.0.1 nginx",
            "systemctl -H root@10.0.0.1 status nginx",
            "systemctl status --root=/mnt nginx",
            "systemctl status --machine=box nginx",
            "systemctl -M box status nginx",
            "systemctl status -n 0 nginx",
            "systemctl status -n 201 nginx",
            "systemctl status --lines=0 nginx",
            "systemctl status --lines=201 nginx",
            "systemctl status -n nginx",
            "systemctl status -bad-unit",
            "systemctl status ../etc/passwd",
            "systemctl status foo..bar",
            "systemctl status a/b.service",
            "systemctl status *.service",
            "systemctl status nginx | head -n 5",
            "systemctl status nginx; id",
            "systemctl status $(whoami)",
            "systemctl status 'nginx'",
            long_unit.as_str(),
        ] {
            assert_readonly_query(ShellKind::System, command, false);
        }
    }

    #[test]
    fn posix_journalctl_allows_only_bounded_single_unit_queries() {
        for command in [
            "journalctl -u remoteops-agent.service",
            "journalctl --unit remoteops-agent --no-pager --utc -r -n 50",
            "journalctl --unit=postgresql@16-main.service --reverse --lines 200 -p err",
            "journalctl -u nginx --lines=1 -p 3 --since 2026-12-27 --until 2026-12-28",
            "journalctl -u nginx --since=2026-12-27T10:00:00Z --until=2026-12-27T12:00:00+08:00",
            "journalctl -u nginx --since -1h --no-pager",
            "journalctl -u nginx --since '1 hour ago' --until '2026-12-27 12:00:00' -p warning",
            "journalctl -u nginx -p emerg",
            "journalctl -u nginx -p debug",
        ] {
            assert_readonly_query(ShellKind::System, command, true);
        }

        for command in [
            "journalctl",
            "journalctl --no-pager -n 50",
            "journalctl -u nginx -u sshd",
            "journalctl -u nginx --unit=sshd",
            "journalctl -u nginx -f",
            "journalctl -u nginx --follow",
            "journalctl -u nginx -D /var/log/journal",
            "journalctl -u nginx --directory /var/log/journal",
            "journalctl -u nginx --file /var/log/journal/a.journal",
            "journalctl -u nginx --root /mnt",
            "journalctl -u nginx --vacuum-time=1d",
            "journalctl -u nginx --vacuum-size=10M",
            "journalctl -u nginx --rotate",
            "journalctl -u nginx --flush",
            "journalctl -u nginx --sync",
            "journalctl -u nginx --setup-keys",
            "journalctl -u nginx --update-catalog",
            "journalctl -u nginx -n 0",
            "journalctl -u nginx -n 201",
            "journalctl -u nginx --lines=201",
            "journalctl -u nginx -p 8",
            "journalctl -u nginx -p trace",
            "journalctl -u -bad",
            "journalctl -u ../etc/passwd",
            "journalctl -u 'nginx'",
            "journalctl -u nginx --since -f",
            "journalctl -u nginx --since --follow",
            "journalctl -u nginx --since '$(id)'",
            "journalctl -u nginx --since '1h;id'",
            "journalctl -u nginx --since '1h'extra",
            "journalctl -u nginx --since \"1 hour ago\"",
            "journalctl -u nginx | grep err",
            "journalctl -u nginx > /tmp/out",
            "journalctl -u nginx extra-arg",
        ] {
            assert_readonly_query(ShellKind::System, command, false);
        }
    }
}
