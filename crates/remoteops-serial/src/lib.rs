//! 与表现层和具体串口驱动无关的串口交互核心。
#![allow(clippy::missing_errors_doc)]

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use regex::RegexBuilder;
pub use remoteops_domain::{SerialExpectRule, SerialLineEnding, SerialTerminalProfile};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 默认保留的串口记录条数。
pub const DEFAULT_TRANSCRIPT_ENTRIES: usize = 2_000;
/// 默认保留的串口记录字节数。
pub const DEFAULT_TRANSCRIPT_BYTES: usize = 128 * 1024;
/// 批量串口单次允许的最大命令条数。
pub const MAX_BATCH_COMMANDS: usize = 100;
/// 批量串口单次允许的最大交互应答规则数。
pub const MAX_EXPECT_RULES: usize = 32;
/// 批量串口单条命令允许的最大交互应答轮次。
pub const MAX_EXPECT_ROUNDS: u16 = 20;

/// 串口数据方向。
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SerialDirection {
    /// 设备发往控制端。
    Receive,
    /// 控制端发往设备。
    Transmit,
}

/// 一条带顺序号的串口记录。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SerialTranscriptEntry {
    /// 会话内单调递增顺序号。
    pub sequence: u64,
    /// 数据方向。
    pub direction: SerialDirection,
    /// 发生时间。
    pub occurred_at: DateTime<Utc>,
    /// 原始串口字节。
    pub bytes: Vec<u8>,
}

/// 有界的内存串口记录。
pub struct SerialTranscript {
    entries: VecDeque<SerialTranscriptEntry>,
    byte_count: usize,
    next_sequence: u64,
    max_entries: usize,
    max_bytes: usize,
}

impl Default for SerialTranscript {
    fn default() -> Self {
        Self::with_limits(DEFAULT_TRANSCRIPT_ENTRIES, DEFAULT_TRANSCRIPT_BYTES)
    }
}

impl SerialTranscript {
    /// 使用指定的记录数和字节数上限创建缓冲。
    #[must_use]
    pub fn with_limits(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            byte_count: 0,
            next_sequence: 1,
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(1),
        }
    }

    /// 追加一条记录并返回其顺序号。
    pub fn push(&mut self, direction: SerialDirection, bytes: Vec<u8>) -> u64 {
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.saturating_add(1);
        self.byte_count = self.byte_count.saturating_add(bytes.len());
        self.entries.push_back(SerialTranscriptEntry {
            sequence,
            direction,
            occurred_at: Utc::now(),
            bytes,
        });
        while self.entries.len() > self.max_entries || self.byte_count > self.max_bytes {
            if let Some(entry) = self.entries.pop_front() {
                self.byte_count = self.byte_count.saturating_sub(entry.bytes.len());
            }
        }
        sequence
    }

    /// 返回当前最新顺序号；空缓冲返回零。
    #[must_use]
    pub fn latest_sequence(&self) -> u64 {
        self.next_sequence.saturating_sub(1)
    }

    /// 返回指定顺序号之后的记录。
    #[must_use]
    pub fn entries_after(&self, sequence: u64) -> Vec<SerialTranscriptEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.sequence > sequence)
            .cloned()
            .collect()
    }

    /// 从最新记录向前选择不超过指定字节数的记录。
    #[must_use]
    pub fn recent_entries(&self, max_bytes: usize) -> Vec<SerialTranscriptEntry> {
        let max_bytes = max_bytes.max(1);
        let mut selected = Vec::new();
        let mut count = 0_usize;
        for entry in self.entries.iter().rev() {
            if count.saturating_add(entry.bytes.len()) > max_bytes && !selected.is_empty() {
                break;
            }
            count = count.saturating_add(entry.bytes.len());
            selected.push(entry.clone());
            if count >= max_bytes {
                break;
            }
        }
        selected.reverse();
        selected
    }

    /// 清空记录但保留顺序号单调性。
    pub fn clear(&mut self) {
        self.entries.clear();
        self.byte_count = 0;
    }
}

/// 与具体控制台库无关的终端按键。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SerialTerminalKey {
    /// 回车。
    Enter,
    /// Tab。
    Tab,
    /// Shift+Tab。
    BackTab,
    /// 退格。
    Backspace,
    /// 向前删除。
    Delete,
    /// Escape。
    Escape,
    /// 上方向键。
    Up,
    /// 下方向键。
    Down,
    /// 左方向键。
    Left,
    /// 右方向键。
    Right,
    /// Home。
    Home,
    /// End。
    End,
    /// Insert。
    Insert,
    /// `PageUp`。
    PageUp,
    /// `PageDown`。
    PageDown,
}

/// 将终端按键编码为设备需要的字节。
#[must_use]
pub fn encode_terminal_key(
    profile: SerialTerminalProfile,
    key: SerialTerminalKey,
    line_ending: SerialLineEnding,
) -> Vec<u8> {
    match (profile, key) {
        (_, SerialTerminalKey::Enter) => line_ending.bytes().to_vec(),
        (_, SerialTerminalKey::Tab) => vec![b'\t'],
        (_, SerialTerminalKey::BackTab) => b"\x1B[Z".to_vec(),
        (
            SerialTerminalProfile::HuaweiVrp,
            SerialTerminalKey::Backspace | SerialTerminalKey::Delete,
        ) => {
            vec![0x08]
        }
        (SerialTerminalProfile::HuaweiVrp, SerialTerminalKey::Up) => vec![0x10],
        (SerialTerminalProfile::HuaweiVrp, SerialTerminalKey::Down) => vec![0x0E],
        (SerialTerminalProfile::HuaweiVrp, SerialTerminalKey::Left) => vec![0x02],
        (SerialTerminalProfile::HuaweiVrp, SerialTerminalKey::Right) => vec![0x06],
        (SerialTerminalProfile::HuaweiVrp, SerialTerminalKey::Home) => vec![0x01],
        (SerialTerminalProfile::HuaweiVrp, SerialTerminalKey::End) => vec![0x05],
        (_, SerialTerminalKey::Backspace) => vec![0x7F],
        (_, SerialTerminalKey::Delete) => b"\x1B[3~".to_vec(),
        (_, SerialTerminalKey::Escape) => vec![0x1B],
        (_, SerialTerminalKey::Up) => b"\x1B[A".to_vec(),
        (_, SerialTerminalKey::Down) => b"\x1B[B".to_vec(),
        (_, SerialTerminalKey::Right) => b"\x1B[C".to_vec(),
        (_, SerialTerminalKey::Left) => b"\x1B[D".to_vec(),
        (_, SerialTerminalKey::Home) => b"\x1B[H".to_vec(),
        (_, SerialTerminalKey::End) => b"\x1B[F".to_vec(),
        (_, SerialTerminalKey::Insert) => b"\x1B[2~".to_vec(),
        (_, SerialTerminalKey::PageUp) => b"\x1B[5~".to_vec(),
        (_, SerialTerminalKey::PageDown) => b"\x1B[6~".to_vec(),
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum EscapeState {
    #[default]
    Text,
    Escape,
    Csi,
    Osc,
    OscEscape,
}

/// 允许表现层安全执行的终端渲染动作。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TerminalRenderAction {
    /// 输出普通文本。
    Text(String),
    /// 光标左移。
    MoveLeft(u16),
    /// 光标右移。
    MoveRight(u16),
    /// 移动到指定零基列。
    MoveToColumn(u16),
    /// 清除光标到行尾。
    ClearUntilNewLine,
    /// 清除当前行。
    ClearCurrentLine,
}

/// 过滤不可信设备控制序列并生成有限终端动作。
#[derive(Default)]
pub struct TerminalDecoder {
    state: EscapeState,
    csi_parameters: String,
}

impl TerminalDecoder {
    /// 解析一个可能被分片的设备输出块。
    pub fn push(&mut self, bytes: &[u8]) -> Vec<TerminalRenderAction> {
        let mut output = Vec::new();
        for value in String::from_utf8_lossy(bytes).chars() {
            match self.state {
                EscapeState::Text => match value {
                    '\u{001B}' => self.state = EscapeState::Escape,
                    '\u{0007}' => {}
                    '\u{0008}' => output.push(TerminalRenderAction::MoveLeft(1)),
                    '\r' | '\n' | '\t' => append_terminal_text(&mut output, value),
                    value if value.is_control() => append_terminal_string(
                        &mut output,
                        format!("\\u{{{:04X}}}", u32::from(value)),
                    ),
                    value => append_terminal_text(&mut output, value),
                },
                EscapeState::Escape => match value {
                    '[' => {
                        self.csi_parameters.clear();
                        self.state = EscapeState::Csi;
                    }
                    ']' => self.state = EscapeState::Osc,
                    '\u{001B}' => {}
                    _ => self.state = EscapeState::Text,
                },
                EscapeState::Csi => {
                    if ('@'..='~').contains(&value) {
                        self.render_safe_csi(value, &mut output);
                        self.csi_parameters.clear();
                        self.state = EscapeState::Text;
                    } else if (value.is_ascii_digit() || matches!(value, ';' | '?'))
                        && self.csi_parameters.len() < 32
                    {
                        self.csi_parameters.push(value);
                    } else {
                        self.csi_parameters.clear();
                        self.state = EscapeState::Text;
                    }
                }
                EscapeState::Osc => match value {
                    '\u{0007}' => self.state = EscapeState::Text,
                    '\u{001B}' => self.state = EscapeState::OscEscape,
                    _ => {}
                },
                EscapeState::OscEscape => match value {
                    '\\' => self.state = EscapeState::Text,
                    '\u{001B}' => {}
                    _ => self.state = EscapeState::Osc,
                },
            }
        }
        output
    }

    fn render_safe_csi(&self, final_byte: char, output: &mut Vec<TerminalRenderAction>) {
        let parameter = first_csi_parameter(&self.csi_parameters, u16::from(final_byte != 'K'));
        match final_byte {
            'D' => output.push(TerminalRenderAction::MoveLeft(parameter.max(1))),
            'C' => output.push(TerminalRenderAction::MoveRight(parameter.max(1))),
            'G' => output.push(TerminalRenderAction::MoveToColumn(
                parameter.max(1).saturating_sub(1),
            )),
            'K' if parameter == 0 => output.push(TerminalRenderAction::ClearUntilNewLine),
            'K' if parameter == 2 => output.push(TerminalRenderAction::ClearCurrentLine),
            _ => {}
        }
    }
}

fn append_terminal_text(output: &mut Vec<TerminalRenderAction>, value: char) {
    let mut encoded = [0_u8; 4];
    append_terminal_string(output, value.encode_utf8(&mut encoded));
}

fn append_terminal_string(output: &mut Vec<TerminalRenderAction>, value: impl AsRef<str>) {
    let value = value.as_ref();
    if let Some(TerminalRenderAction::Text(text)) = output.last_mut() {
        text.push_str(value);
    } else {
        output.push(TerminalRenderAction::Text(value.to_owned()));
    }
}

fn first_csi_parameter(value: &str, default: u16) -> u16 {
    value
        .trim_start_matches('?')
        .split(';')
        .next()
        .and_then(|item| item.parse::<u16>().ok())
        .unwrap_or(default)
}

/// 结构化串口查询的风险等级。
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SerialQueryRisk {
    /// 已知只读查询。
    ReadOnly,
    /// 已知会修改会话或设备状态。
    Mutating,
    /// 无法可靠判断。
    Unknown,
}

/// 根据设备配置和完整命令判断查询风险。
#[must_use]
pub fn classify_serial_query(profile: SerialTerminalProfile, command: &str) -> SerialQueryRisk {
    let command = command.trim();
    if command.is_empty()
        || command
            .chars()
            .any(|value| matches!(value, '\r' | '\n' | '\0'))
    {
        return SerialQueryRisk::Unknown;
    }
    let lower = command.to_ascii_lowercase();
    match profile {
        SerialTerminalProfile::HuaweiVrp if is_huawei_readonly_display(&lower) => {
            SerialQueryRisk::ReadOnly
        }
        SerialTerminalProfile::HuaweiVrp
            if [
                "system-view",
                "sys",
                "save",
                "reboot",
                "reset",
                "undo",
                "quit",
                "return",
                "screen-length",
            ]
            .iter()
            .any(|prefix| lower == *prefix || lower.starts_with(&format!("{prefix} "))) =>
        {
            SerialQueryRisk::Mutating
        }
        _ => SerialQueryRisk::Unknown,
    }
}

/// 聚合评估批量串口命令列表的最高风险等级。
///
/// 仅当命令列表非空且每一条命令都属于结构化只读查询时，才返回 `ReadOnly`。
#[must_use]
pub fn classify_serial_batch(
    profile: SerialTerminalProfile,
    commands: &[String],
) -> SerialQueryRisk {
    if commands.is_empty() || commands.len() > MAX_BATCH_COMMANDS {
        return SerialQueryRisk::Unknown;
    }
    let mut highest = SerialQueryRisk::ReadOnly;
    for command in commands {
        match classify_serial_query(profile, command) {
            SerialQueryRisk::ReadOnly => {}
            SerialQueryRisk::Mutating => {
                if highest == SerialQueryRisk::ReadOnly {
                    highest = SerialQueryRisk::Mutating;
                }
            }
            SerialQueryRisk::Unknown => return SerialQueryRisk::Unknown,
        }
    }
    highest
}

fn is_huawei_readonly_display(command: &str) -> bool {
    if !command.starts_with("display ")
        || command
            .chars()
            .any(|value| matches!(value, ';' | '&' | '>' | '<' | '`'))
    {
        return false;
    }
    let mut segments = command.split('|');
    let Some(display) = segments.next() else {
        return false;
    };
    if display.trim().len() <= "display".len() {
        return false;
    }
    segments.all(|segment| {
        let filter = segment.trim_start();
        ["begin ", "exclude ", "include ", "count", "no-more"]
            .iter()
            .any(|prefix| filter == prefix.trim_end() || filter.starts_with(prefix))
    })
}

/// 有界只读授权检查结果。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SerialGrantDecision {
    /// 已授权并消耗一次额度。
    Authorized { remaining_commands: u32 },
    /// 授权不属于当前串口会话。
    SessionMismatch,
    /// 授权已经过期。
    Expired,
    /// 授权次数已经耗尽。
    Exhausted,
    /// 命令不属于结构化只读查询。
    NotReadOnly,
}

/// 绑定串口会话、设备配置、期限和次数的只读授权。
#[derive(Clone, Debug)]
pub struct SerialReadOnlyGrant {
    session_key: String,
    profile: SerialTerminalProfile,
    expires_at: DateTime<Utc>,
    remaining_commands: u32,
}

impl SerialReadOnlyGrant {
    /// 创建一个只读串口查询授权。
    #[must_use]
    pub fn new(
        session_key: impl Into<String>,
        profile: SerialTerminalProfile,
        expires_at: DateTime<Utc>,
        max_commands: u32,
    ) -> Self {
        Self {
            session_key: session_key.into(),
            profile,
            expires_at,
            remaining_commands: max_commands.max(1),
        }
    }

    /// 检查并消耗一次查询额度。
    pub fn authorize(
        &mut self,
        session_key: &str,
        command: &str,
        now: DateTime<Utc>,
    ) -> SerialGrantDecision {
        if self.session_key != session_key {
            return SerialGrantDecision::SessionMismatch;
        }
        if now >= self.expires_at {
            return SerialGrantDecision::Expired;
        }
        if self.remaining_commands == 0 {
            return SerialGrantDecision::Exhausted;
        }
        if classify_serial_query(self.profile, command) != SerialQueryRisk::ReadOnly {
            return SerialGrantDecision::NotReadOnly;
        }
        self.remaining_commands -= 1;
        SerialGrantDecision::Authorized {
            remaining_commands: self.remaining_commands,
        }
    }

    /// 返回授权到期时间。
    #[must_use]
    pub const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }

    /// 返回剩余命令次数。
    #[must_use]
    pub const fn remaining_commands(&self) -> u32 {
        self.remaining_commands
    }
}

/// 串口查询运行参数。
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SerialQueryPlan {
    /// 不含行结束符的完整命令。
    pub command: String,
    /// 命令行结束符。
    pub line_ending: SerialLineEnding,
    /// 设备终端配置。
    pub profile: SerialTerminalProfile,
    /// 总超时毫秒数。
    pub overall_timeout_millis: u64,
    /// 收到部分结果后的空闲完成时间。
    pub idle_timeout_millis: u64,
    /// 最大接收字节数。
    pub max_bytes: usize,
    /// 最多自动翻页次数。
    pub max_pages: u16,
}

impl SerialQueryPlan {
    /// 返回约束到安全范围后的参数。
    #[must_use]
    pub fn normalized(mut self) -> Self {
        self.command = self.command.trim().to_owned();
        self.overall_timeout_millis = self.overall_timeout_millis.clamp(500, 120_000);
        self.idle_timeout_millis = self
            .idle_timeout_millis
            .clamp(100, self.overall_timeout_millis);
        self.max_bytes = self.max_bytes.clamp(1, 1024 * 1024);
        self.max_pages = self.max_pages.min(200);
        self
    }
}

/// 查询完成原因。
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SerialQueryCompletion {
    /// 已观察到设备提示符。
    Prompt,
    /// 设备输出停止并达到空闲时间。
    Idle,
    /// 达到总超时。
    Timeout,
    /// 达到最大输出字节数。
    MaxBytes,
    /// 达到最大分页次数。
    MaxPages,
    /// 达到单条命令最大交互应答轮次上限。
    MaxExpectRounds,
}

/// 批量串口运行参数。
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SerialBatchPlan {
    /// 按顺序逐条执行的完整命令列表（不含行结束符）。
    pub commands: Vec<String>,
    /// 命令行结束符。
    pub line_ending: SerialLineEnding,
    /// 设备终端配置。
    pub profile: SerialTerminalProfile,
    /// 命中设备报错或异常超时后是否立即中止后续命令。
    pub stop_on_error: bool,
    /// 可选的交互提示自动应答规则。
    pub expect_rules: Vec<SerialExpectRule>,
    /// 单条命令允许的最大自动应答轮次。
    pub max_expect_rounds: u16,
    /// 单条命令超时毫秒数。
    pub per_command_timeout_millis: u64,
    /// 整批执行总超时毫秒数。
    pub overall_timeout_millis: u64,
    /// 收到部分结果后的空闲完成时间。
    pub idle_timeout_millis: u64,
    /// 单条命令最大接收字节数。
    pub max_bytes_per_command: usize,
    /// 单条命令最多自动翻页次数。
    pub max_pages_per_command: u16,
}

impl SerialBatchPlan {
    /// 返回约束到安全范围后的批量参数。
    #[must_use]
    pub fn normalized(mut self) -> Self {
        for command in &mut self.commands {
            *command = command.trim().to_owned();
        }
        self.max_expect_rounds = self.max_expect_rounds.clamp(1, MAX_EXPECT_ROUNDS);
        self.overall_timeout_millis = self.overall_timeout_millis.clamp(500, 600_000);
        self.per_command_timeout_millis = self
            .per_command_timeout_millis
            .clamp(500, self.overall_timeout_millis.min(120_000));
        self.idle_timeout_millis = self
            .idle_timeout_millis
            .clamp(100, self.per_command_timeout_millis);
        self.max_bytes_per_command = self.max_bytes_per_command.clamp(1, 1024 * 1024);
        self.max_pages_per_command = self.max_pages_per_command.min(200);
        self
    }
}

/// 批量串口执行中单条命令的结构化结果。
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SerialBatchStepResult {
    /// 命令在批量列表中的零基索引。
    pub index: usize,
    /// 经按行脱敏后的命令文本。
    pub command: String,
    /// 本机内存中的原始输出文本。
    pub text: String,
    /// 可发送给 AI 的按行脱敏输出文本。
    pub redacted_text: String,
    /// 本条命令的完成原因。
    pub completion: SerialQueryCompletion,
    /// 本条命令是否命中设备报错特征。
    pub error_detected: bool,
    /// 命中的设备报错行（已脱敏）。
    pub error_line: Option<String>,
    /// 本条命令触发交互自动应答的次数。
    pub expect_replies: u16,
    /// 本条命令自动翻页次数。
    pub pages: u16,
    /// 本条命令接收字节数。
    pub received_bytes: usize,
    /// 本条命令实际耗时毫秒数。
    pub elapsed_millis: u64,
}

/// 一次批量串口执行的结构化结果。
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SerialBatchResult {
    /// 已执行步骤的逐条结果。
    pub steps: Vec<SerialBatchStepResult>,
    /// 请求中的命令总条数。
    pub total_commands: usize,
    /// 实际已执行的命令条数。
    pub completed_commands: usize,
    /// 是否因错误或异常提前刹车中止。
    pub stopped_on_error: bool,
    /// 触发中止的命令零基索引。
    pub failed_index: Option<usize>,
    /// 触发中止的命令文本（已按行脱敏）。
    pub failed_command: Option<String>,
    /// 提前刹车后尚未执行的剩余命令列表（已按行脱敏）。
    pub remaining_commands: Vec<String>,
    /// 整批执行总耗时毫秒数。
    pub elapsed_millis: u64,
}

/// 一次结构化串口查询结果。
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SerialQueryResult {
    /// 本机内存中的原始文本。
    pub text: String,
    /// 可发送给 AI 的脱敏文本。
    pub redacted_text: String,
    /// 完成原因。
    pub completion: SerialQueryCompletion,
    /// 接收字节数。
    pub received_bytes: usize,
    /// 自动翻页次数。
    pub pages: u16,
    /// 实际耗时毫秒数。
    pub elapsed_millis: u64,
}

/// 查询执行器观察到的一条串口记录。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SerialObservedChunk {
    /// 会话内顺序号。
    pub sequence: u64,
    /// 数据方向。
    pub direction: SerialDirection,
    /// 原始字节。
    pub bytes: Vec<u8>,
}

/// 结构化查询所需的最小串口传输能力。
#[async_trait]
pub trait SerialQueryTransport: Send + Sync {
    /// 完整写入全部字节。
    async fn write_all(&self, bytes: &[u8]) -> Result<(), SerialQueryError>;
    /// 返回当前最新记录顺序号。
    async fn latest_sequence(&self) -> Result<u64, SerialQueryError>;
    /// 等待指定顺序号之后的新记录。
    async fn wait_for_chunks(
        &self,
        after_sequence: u64,
        timeout: Duration,
    ) -> Result<Vec<SerialObservedChunk>, SerialQueryError>;
}

/// 串口查询失败。
#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum SerialQueryError {
    /// 查询命令无效。
    #[error("串口查询命令不能为空")]
    EmptyCommand,
    /// 批量命令列表为空。
    #[error("串口批量命令列表不能为空")]
    EmptyBatch,
    /// 批量命令超出安全上限。
    #[error("串口批量命令超出上限（最多 {limit} 条）")]
    TooManyCommands {
        /// 允许的最大命令条数。
        limit: usize,
    },
    /// 命令文本包含不允许的控制字符（如换行）。
    #[error("串口命令不能包含换行或空字符")]
    InvalidCommand,
    /// 交互应答规则数量超出安全上限。
    #[error("串口交互应答规则超出上限（最多 {limit} 条）")]
    TooManyExpectRules {
        /// 允许的最大规则条数。
        limit: usize,
    },
    /// 交互应答规则无效。
    #[error("串口交互应答规则无效：{0}")]
    InvalidExpectRule(String),
    /// 传输层失败。
    #[error("串口传输失败：{0}")]
    Transport(String),
}

/// 确定性执行写入、等待、分页和提示符识别的查询编排器。
#[derive(Default)]
pub struct SerialQueryRunner;

impl SerialQueryRunner {
    /// 执行一次完整串口查询。
    pub async fn run<T: SerialQueryTransport>(
        &self,
        transport: &T,
        plan: SerialQueryPlan,
    ) -> Result<SerialQueryResult, SerialQueryError> {
        let plan = plan.normalized();
        if plan.command.is_empty() {
            return Err(SerialQueryError::EmptyCommand);
        }
        let started = Instant::now();
        let mut cursor = transport.latest_sequence().await?;
        let mut command = plan.command.as_bytes().to_vec();
        command.extend_from_slice(plan.line_ending.bytes());
        transport.write_all(&command).await?;

        let overall_timeout = Duration::from_millis(plan.overall_timeout_millis);
        let idle_timeout = Duration::from_millis(plan.idle_timeout_millis);
        let mut received = Vec::new();
        let mut pages = 0_u16;
        let mut handled_pagers = 0_usize;

        loop {
            let elapsed = started.elapsed();
            if elapsed >= overall_timeout {
                return Ok(query_result(
                    &received,
                    SerialQueryCompletion::Timeout,
                    pages,
                    elapsed,
                ));
            }
            let wait = idle_timeout.min(overall_timeout.saturating_sub(elapsed));
            let chunks = transport.wait_for_chunks(cursor, wait).await?;
            if chunks.is_empty() {
                return Ok(query_result(
                    &received,
                    SerialQueryCompletion::Idle,
                    pages,
                    started.elapsed(),
                ));
            }
            for chunk in chunks {
                cursor = cursor.max(chunk.sequence);
                if chunk.direction == SerialDirection::Receive {
                    let remaining = plan.max_bytes.saturating_sub(received.len());
                    received.extend(chunk.bytes.into_iter().take(remaining));
                    if received.len() >= plan.max_bytes {
                        return Ok(query_result(
                            &received,
                            SerialQueryCompletion::MaxBytes,
                            pages,
                            started.elapsed(),
                        ));
                    }
                }
            }

            let visible = visible_terminal_text(&received);
            let pager_count = visible.matches("---- More ----").count();
            while handled_pagers < pager_count {
                if pages >= plan.max_pages {
                    return Ok(query_result(
                        &received,
                        SerialQueryCompletion::MaxPages,
                        pages,
                        started.elapsed(),
                    ));
                }
                transport.write_all(b" ").await?;
                pages = pages.saturating_add(1);
                handled_pagers += 1;
            }
            if detects_prompt(plan.profile, &visible) {
                return Ok(query_result(
                    &received,
                    SerialQueryCompletion::Prompt,
                    pages,
                    started.elapsed(),
                ));
            }
        }
    }
}

enum CompiledExpectMatcher {
    Literal(String),
    Regex(regex::Regex),
}

impl CompiledExpectMatcher {
    fn is_match(&self, text: &str) -> bool {
        match self {
            Self::Literal(pattern) => text.contains(pattern),
            Self::Regex(regex) => regex.is_match(text),
        }
    }
}

struct CompiledExpectRule {
    matcher: CompiledExpectMatcher,
    reply: String,
    append_line_ending: bool,
}

fn compile_expect_rules(
    rules: &[SerialExpectRule],
) -> Result<Vec<CompiledExpectRule>, SerialQueryError> {
    if rules.len() > MAX_EXPECT_RULES {
        return Err(SerialQueryError::TooManyExpectRules {
            limit: MAX_EXPECT_RULES,
        });
    }
    let mut compiled = Vec::with_capacity(rules.len());
    for (index, rule) in rules.iter().enumerate() {
        if rule.pattern.is_empty() || rule.pattern.len() > 256 {
            return Err(SerialQueryError::InvalidExpectRule(format!(
                "第 {} 条规则 pattern 长度必须在 1..=256 字节之间",
                index + 1
            )));
        }
        if rule.reply.len() > 1024
            || rule
                .reply
                .chars()
                .any(|value| matches!(value, '\r' | '\n' | '\0'))
        {
            return Err(SerialQueryError::InvalidExpectRule(format!(
                "第 {} 条规则 reply 无效或包含换行字符",
                index + 1
            )));
        }
        let matcher = if rule.is_regex {
            let regex = RegexBuilder::new(&rule.pattern)
                .size_limit(64 * 1024)
                .dfa_size_limit(64 * 1024)
                .build()
                .map_err(|error| {
                    SerialQueryError::InvalidExpectRule(format!(
                        "第 {} 条规则正则无效：{error}",
                        index + 1
                    ))
                })?;
            CompiledExpectMatcher::Regex(regex)
        } else {
            CompiledExpectMatcher::Literal(rule.pattern.clone())
        };
        compiled.push(CompiledExpectRule {
            matcher,
            reply: rule.reply.clone(),
            append_line_ending: rule.append_line_ending,
        });
    }
    Ok(compiled)
}

/// 确定性逐条执行批量串口命令、分页、交互自动应答与错误刹车的编排器。
#[derive(Default)]
pub struct SerialBatchRunner;

impl SerialBatchRunner {
    /// 逐条串行执行批量串口命令；绝不一次性灌入全部命令。
    pub async fn run<T: SerialQueryTransport>(
        &self,
        transport: &T,
        plan: SerialBatchPlan,
    ) -> Result<SerialBatchResult, SerialQueryError> {
        let plan = plan.normalized();
        if plan.commands.is_empty() {
            return Err(SerialQueryError::EmptyBatch);
        }
        if plan.commands.len() > MAX_BATCH_COMMANDS {
            return Err(SerialQueryError::TooManyCommands {
                limit: MAX_BATCH_COMMANDS,
            });
        }
        for command in &plan.commands {
            if command.is_empty() {
                return Err(SerialQueryError::EmptyCommand);
            }
            if command
                .chars()
                .any(|value| matches!(value, '\r' | '\n' | '\0'))
            {
                return Err(SerialQueryError::InvalidCommand);
            }
        }
        let rules = compile_expect_rules(&plan.expect_rules)?;
        let batch_started = Instant::now();
        let overall_timeout = Duration::from_millis(plan.overall_timeout_millis);
        let per_command_timeout = Duration::from_millis(plan.per_command_timeout_millis);
        let idle_timeout = Duration::from_millis(plan.idle_timeout_millis);

        let total_commands = plan.commands.len();
        let mut steps = Vec::with_capacity(total_commands);
        let mut stopped_on_error = false;
        let mut failed_index = None;
        let mut failed_command = None;
        let mut remaining_commands = Vec::new();

        for (index, command) in plan.commands.iter().enumerate() {
            let batch_elapsed = batch_started.elapsed();
            if batch_elapsed >= overall_timeout {
                stopped_on_error = true;
                failed_index = Some(index);
                failed_command = Some(redact_serial_text(command));
                remaining_commands = plan.commands[index..]
                    .iter()
                    .map(|item| redact_serial_text(item))
                    .collect();
                break;
            }
            let step_timeout =
                per_command_timeout.min(overall_timeout.saturating_sub(batch_elapsed));
            let step = run_batch_step(
                transport,
                index,
                command,
                plan.line_ending,
                plan.profile,
                &rules,
                plan.max_expect_rounds,
                step_timeout,
                idle_timeout,
                plan.max_bytes_per_command,
                plan.max_pages_per_command,
            )
            .await?;

            let should_stop = plan.stop_on_error
                && (step.error_detected
                    || matches!(
                        step.completion,
                        SerialQueryCompletion::Timeout | SerialQueryCompletion::MaxExpectRounds
                    ));
            steps.push(step);
            if should_stop {
                stopped_on_error = true;
                failed_index = Some(index);
                failed_command = Some(redact_serial_text(command));
                remaining_commands = plan.commands[index + 1..]
                    .iter()
                    .map(|item| redact_serial_text(item))
                    .collect();
                break;
            }
        }

        let completed_commands = steps.len();
        Ok(SerialBatchResult {
            steps,
            total_commands,
            completed_commands,
            stopped_on_error,
            failed_index,
            failed_command,
            remaining_commands,
            elapsed_millis: u64::try_from(batch_started.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_batch_step<T: SerialQueryTransport>(
    transport: &T,
    index: usize,
    command: &str,
    line_ending: SerialLineEnding,
    profile: SerialTerminalProfile,
    rules: &[CompiledExpectRule],
    max_expect_rounds: u16,
    step_timeout: Duration,
    idle_timeout: Duration,
    max_bytes: usize,
    max_pages: u16,
) -> Result<SerialBatchStepResult, SerialQueryError> {
    let started = Instant::now();
    let mut cursor = transport.latest_sequence().await?;
    let mut wire = command.as_bytes().to_vec();
    wire.extend_from_slice(line_ending.bytes());
    transport.write_all(&wire).await?;

    let mut received = Vec::new();
    let mut pages = 0_u16;
    let mut expect_replies = 0_u16;
    let mut handled_visible_len = 0_usize;

    let completion = loop {
        let elapsed = started.elapsed();
        if elapsed >= step_timeout {
            break SerialQueryCompletion::Timeout;
        }
        let wait = idle_timeout.min(step_timeout.saturating_sub(elapsed));
        let chunks = transport.wait_for_chunks(cursor, wait).await?;
        if chunks.is_empty() {
            break SerialQueryCompletion::Idle;
        }
        let mut hit_max_bytes = false;
        for chunk in chunks {
            cursor = cursor.max(chunk.sequence);
            if chunk.direction == SerialDirection::Receive {
                let remaining = max_bytes.saturating_sub(received.len());
                received.extend(chunk.bytes.into_iter().take(remaining));
                if received.len() >= max_bytes {
                    hit_max_bytes = true;
                    break;
                }
            }
        }
        if hit_max_bytes {
            break SerialQueryCompletion::MaxBytes;
        }

        let visible = visible_terminal_text(&received);
        let pending = visible.get(handled_visible_len..).unwrap_or_default();

        if pending.contains("---- More ----") {
            if pages >= max_pages {
                break SerialQueryCompletion::MaxPages;
            }
            transport.write_all(b" ").await?;
            pages = pages.saturating_add(1);
            handled_visible_len = visible.len();
            continue;
        }

        if let Some(rule) = rules.iter().find(|rule| rule.matcher.is_match(pending)) {
            if expect_replies >= max_expect_rounds {
                break SerialQueryCompletion::MaxExpectRounds;
            }
            let mut reply_bytes = rule.reply.as_bytes().to_vec();
            if rule.append_line_ending {
                reply_bytes.extend_from_slice(line_ending.bytes());
            }
            transport.write_all(&reply_bytes).await?;
            expect_replies = expect_replies.saturating_add(1);
            handled_visible_len = visible.len();
            continue;
        }

        if !pending.is_empty() && detects_prompt(profile, &visible) {
            break SerialQueryCompletion::Prompt;
        }
    };

    let visible = visible_terminal_text(&received);
    let error_line = detect_serial_error_line(profile, &visible).map(redact_serial_text);
    let error_detected = error_line.is_some();
    let text = String::from_utf8_lossy(&received).into_owned();
    let redacted_text = redact_serial_text(&text);

    Ok(SerialBatchStepResult {
        index,
        command: redact_serial_text(command),
        received_bytes: received.len(),
        text,
        redacted_text,
        completion,
        error_detected,
        error_line,
        expect_replies,
        pages,
        elapsed_millis: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

fn query_result(
    bytes: &[u8],
    completion: SerialQueryCompletion,
    pages: u16,
    elapsed: Duration,
) -> SerialQueryResult {
    let text = String::from_utf8_lossy(bytes).into_owned();
    let redacted_text = redact_serial_text(&text);
    SerialQueryResult {
        received_bytes: bytes.len(),
        text,
        redacted_text,
        completion,
        pages,
        elapsed_millis: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
    }
}

fn visible_terminal_text(bytes: &[u8]) -> String {
    let mut decoder = TerminalDecoder::default();
    decoder
        .push(bytes)
        .into_iter()
        .filter_map(|action| match action {
            TerminalRenderAction::Text(value) => Some(value),
            _ => None,
        })
        .collect()
}

fn detects_prompt(profile: SerialTerminalProfile, visible: &str) -> bool {
    let last = visible
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    match profile {
        SerialTerminalProfile::HuaweiVrp => is_huawei_prompt_line(last),
        SerialTerminalProfile::Ansi => {
            !last.ends_with(':') && (last.ends_with(['>', '#', '$']) || last.ends_with("% "))
        }
    }
}

/// 识别华为 VRP 命令提示符（适配任意改名后的 `sysname` 与视图），排除交互确认和脱敏占位符。
#[must_use]
pub fn is_huawei_prompt_line(line: &str) -> bool {
    let trimmed = line.trim();
    let inner = if let Some(rest) = trimmed.strip_prefix('<').and_then(|s| s.strip_suffix('>')) {
        rest
    } else if let Some(rest) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let lower = rest.to_ascii_lowercase();
        if matches!(lower.as_str(), "y/n" | "yes/no" | "more") {
            return false;
        }
        rest
    } else {
        return false;
    };
    if inner.is_empty() {
        return false;
    }
    inner.bytes().all(|byte| {
        byte.is_ascii_graphic() && !matches!(byte, b'?' | b':' | b'=' | b'<' | b'>' | b'[' | b']')
    })
}

/// 检测设备原始可见输出中是否命中已知 CLI 错误特征行。
#[must_use]
pub fn detect_serial_error_line(profile: SerialTerminalProfile, visible: &str) -> Option<&str> {
    visible.lines().map(str::trim).find(|line| {
        if line.is_empty() {
            return false;
        }
        let lower = line.to_ascii_lowercase();
        match profile {
            SerialTerminalProfile::HuaweiVrp => {
                lower.starts_with("error:")
                    || lower.contains("error: unrecognized command")
                    || lower.contains("error: wrong parameter")
                    || lower.contains("error: incomplete command")
                    || lower.contains("error: too many parameters")
                    || lower.contains("error: invalid file name")
            }
            SerialTerminalProfile::Ansi => lower.starts_with("error:"),
        }
    })
}

/// 遮盖常见网络设备凭据行，仅对命中的当前行脱敏，不影响同一会话后续普通输出。
#[must_use]
pub fn redact_serial_text(text: &str) -> String {
    let mut output = String::new();
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        let trimmed = lower.trim_start();
        let sensitive = [
            " password ",
            " password=",
            " cipher ",
            " secret ",
            " community ",
            " authentication-key",
            " privacy-key",
            " private-key",
            " passphrase ",
            " passphrase=",
            " pre-shared-key",
            " shared-key",
            " key-string",
        ]
        .iter()
        .any(|pattern| lower.contains(pattern))
            || [
                "password ",
                "password=",
                "cipher ",
                "secret ",
                "community ",
                "authentication-key",
                "privacy-key",
                "private-key",
                "passphrase ",
                "passphrase=",
                "pre-shared-key",
                "shared-key",
                "key-string",
            ]
            .iter()
            .any(|prefix| trimmed.starts_with(prefix))
            || has_inline_password_prompt_value(trimmed);
        if sensitive {
            output.push_str("[敏感行已遮盖]");
        } else {
            output.push_str(line);
        }
        output.push('\n');
    }
    if !text.ends_with(['\r', '\n']) {
        output.pop();
    }
    output
}

fn has_inline_password_prompt_value(trimmed_lower: &str) -> bool {
    for label in ["password:", "passwd:", "passphrase:", "secret:"] {
        if let Some((_, rest)) = trimmed_lower.split_once(label)
            && !rest.trim().is_empty()
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use chrono::Duration as ChronoDuration;

    use super::*;

    #[derive(Default)]
    struct FakeTransport {
        state: Mutex<FakeState>,
    }

    #[derive(Default)]
    struct FakeState {
        sequence: u64,
        batches: VecDeque<Vec<Vec<u8>>>,
        writes: Vec<Vec<u8>>,
    }

    impl FakeTransport {
        fn with_batches(batches: Vec<Vec<Vec<u8>>>) -> Self {
            Self {
                state: Mutex::new(FakeState {
                    batches: batches.into(),
                    ..FakeState::default()
                }),
            }
        }

        fn writes(&self) -> Vec<Vec<u8>> {
            self.state.lock().expect("测试锁").writes.clone()
        }
    }

    #[async_trait]
    impl SerialQueryTransport for FakeTransport {
        async fn write_all(&self, bytes: &[u8]) -> Result<(), SerialQueryError> {
            self.state
                .lock()
                .expect("测试锁")
                .writes
                .push(bytes.to_vec());
            Ok(())
        }

        async fn latest_sequence(&self) -> Result<u64, SerialQueryError> {
            Ok(self.state.lock().expect("测试锁").sequence)
        }

        async fn wait_for_chunks(
            &self,
            _after_sequence: u64,
            _timeout: Duration,
        ) -> Result<Vec<SerialObservedChunk>, SerialQueryError> {
            let mut state = self.state.lock().expect("测试锁");
            let Some(batch) = state.batches.pop_front() else {
                return Ok(Vec::new());
            };
            Ok(batch
                .into_iter()
                .map(|bytes| {
                    state.sequence += 1;
                    SerialObservedChunk {
                        sequence: state.sequence,
                        direction: SerialDirection::Receive,
                        bytes,
                    }
                })
                .collect())
        }
    }

    fn huawei_plan(command: &str) -> SerialQueryPlan {
        SerialQueryPlan {
            command: command.to_owned(),
            line_ending: SerialLineEnding::Cr,
            profile: SerialTerminalProfile::HuaweiVrp,
            overall_timeout_millis: 5_000,
            idle_timeout_millis: 500,
            max_bytes: 64 * 1024,
            max_pages: 10,
        }
    }

    #[test]
    fn terminal_profile_maps_huawei_line_editing_keys() {
        assert_eq!(
            encode_terminal_key(
                SerialTerminalProfile::HuaweiVrp,
                SerialTerminalKey::Backspace,
                SerialLineEnding::Cr
            ),
            vec![0x08]
        );
        assert_eq!(
            encode_terminal_key(
                SerialTerminalProfile::HuaweiVrp,
                SerialTerminalKey::Left,
                SerialLineEnding::Cr
            ),
            vec![0x02]
        );
        assert_eq!(
            encode_terminal_key(
                SerialTerminalProfile::HuaweiVrp,
                SerialTerminalKey::Right,
                SerialLineEnding::Cr
            ),
            vec![0x06]
        );
    }

    #[test]
    fn decoder_preserves_safe_cursor_actions_and_filters_osc() {
        let mut decoder = TerminalDecoder::default();
        assert_eq!(
            decoder.push(b"abc\x1b[2D!\x1b]52;c;bad\x07ok"),
            vec![
                TerminalRenderAction::Text("abc".to_owned()),
                TerminalRenderAction::MoveLeft(2),
                TerminalRenderAction::Text("!ok".to_owned())
            ]
        );
    }

    #[test]
    fn query_classifier_only_auto_authorizes_full_display_commands() {
        assert_eq!(
            classify_serial_query(SerialTerminalProfile::HuaweiVrp, "display version"),
            SerialQueryRisk::ReadOnly
        );
        assert_eq!(
            classify_serial_query(
                SerialTerminalProfile::HuaweiVrp,
                "display interface | include CRC:.*[1-9]"
            ),
            SerialQueryRisk::ReadOnly
        );
        assert_eq!(
            classify_serial_query(SerialTerminalProfile::HuaweiVrp, "dis version"),
            SerialQueryRisk::Unknown
        );
        for command in [
            "display version; reboot",
            "display version > flash:/version.txt",
            "display version | redirect flash:/version.txt",
        ] {
            assert_eq!(
                classify_serial_query(SerialTerminalProfile::HuaweiVrp, command),
                SerialQueryRisk::Unknown,
                "不受支持的复合 display 命令不得自动授权：{command}"
            );
        }
        assert_eq!(
            classify_serial_query(SerialTerminalProfile::HuaweiVrp, "system-view"),
            SerialQueryRisk::Mutating
        );
    }

    #[test]
    fn readonly_grant_is_session_bound_bounded_and_does_not_cover_unknown_commands() {
        let now = Utc::now();
        let mut grant = SerialReadOnlyGrant::new(
            "COM7",
            SerialTerminalProfile::HuaweiVrp,
            now + ChronoDuration::minutes(10),
            1,
        );
        assert_eq!(
            grant.authorize("COM8", "display version", now),
            SerialGrantDecision::SessionMismatch
        );
        assert_eq!(
            grant.authorize("COM7", "system-view", now),
            SerialGrantDecision::NotReadOnly
        );
        assert_eq!(
            grant.authorize("COM7", "display version", now),
            SerialGrantDecision::Authorized {
                remaining_commands: 0
            }
        );
        assert_eq!(
            grant.authorize("COM7", "display interface brief", now),
            SerialGrantDecision::Exhausted
        );
    }

    #[tokio::test]
    async fn query_runner_handles_fragmented_echo_and_prompt_in_one_tool_execution() {
        let transport = FakeTransport::with_batches(vec![
            vec![b"d".to_vec()],
            vec![b"isplay version\r\nHuawei VRP\r\n".to_vec()],
            vec![b"<HUAWEI>".to_vec()],
        ]);
        let result = SerialQueryRunner
            .run(&transport, huawei_plan("display version"))
            .await
            .expect("查询应完成");
        assert_eq!(result.completion, SerialQueryCompletion::Prompt);
        assert!(result.text.contains("Huawei VRP"));
        assert_eq!(transport.writes(), vec![b"display version\r".to_vec()]);
    }

    #[tokio::test]
    async fn query_runner_handles_pager_without_another_model_round() {
        let transport = FakeTransport::with_batches(vec![
            vec![b"line1\r\n  ---- More ----".to_vec()],
            vec![b"\r                \rline2\r\n<HUAWEI>".to_vec()],
        ]);
        let result = SerialQueryRunner
            .run(&transport, huawei_plan("display interface brief"))
            .await
            .expect("分页查询应完成");
        assert_eq!(result.completion, SerialQueryCompletion::Prompt);
        assert_eq!(result.pages, 1);
        assert_eq!(
            transport.writes(),
            vec![b"display interface brief\r".to_vec(), b" ".to_vec()]
        );
    }

    #[test]
    fn sensitive_configuration_lines_are_redacted_before_ai_use() {
        let text = "sysname HUAWEI\n local-user admin password irreversible-cipher value\npassword plain-value\nsecret another-value\ninterface GE1/0/1";
        let redacted = redact_serial_text(text);
        assert!(redacted.contains("sysname HUAWEI"));
        assert!(redacted.contains("[敏感行已遮盖]"));
        assert!(!redacted.contains("irreversible-cipher value"));
        assert!(!redacted.contains("plain-value"));
        assert!(!redacted.contains("another-value"));
    }

    #[test]
    fn huawei_prompt_detection_supports_renamed_sysname_and_rejects_confirmations() {
        assert!(detects_prompt(
            SerialTerminalProfile::HuaweiVrp,
            "info\r\n<WB-SW01>"
        ));
        assert!(detects_prompt(
            SerialTerminalProfile::HuaweiVrp,
            "info\r\n[~WB-SW01-Vlanif1]"
        ));
        assert!(detects_prompt(
            SerialTerminalProfile::HuaweiVrp,
            "info\r\n[~WB-SW01-10GE1/0/1]"
        ));
        assert!(detects_prompt(
            SerialTerminalProfile::HuaweiVrp,
            "info\r\n[*HUAWEI]"
        ));
        assert!(!detects_prompt(
            SerialTerminalProfile::HuaweiVrp,
            "Warning: Continue? [Y/N]:"
        ));
        assert!(!detects_prompt(
            SerialTerminalProfile::HuaweiVrp,
            "Continue? [Y/N]"
        ));
        assert!(!detects_prompt(SerialTerminalProfile::HuaweiVrp, "[Y/N]"));
        assert!(!detects_prompt(
            SerialTerminalProfile::HuaweiVrp,
            "Please input the modulus [default = 3072]:"
        ));
        assert!(!detects_prompt(
            SerialTerminalProfile::HuaweiVrp,
            "[身份认证输入回显已隐藏]"
        ));
        assert!(!detects_prompt(
            SerialTerminalProfile::HuaweiVrp,
            "[敏感行已遮盖]"
        ));
    }

    #[tokio::test]
    async fn batch_runner_handles_fragmented_confirmation_and_pager() {
        let transport = FakeTransport::with_batches(vec![
            vec![
                b"stp disable\r\nWarning: The global STP state will be changed. Continue? [Y/"
                    .to_vec(),
            ],
            vec![b"N]:".to_vec()],
            vec![b"Y\r\n[~WB-SW01]".to_vec()],
            vec![b"display current-configuration\r\npage1\r\n  ---- More ----\x1b[16D".to_vec()],
            vec![b"page2\r\n[~WB-SW01]".to_vec()],
        ]);
        let result = SerialBatchRunner
            .run(
                &transport,
                SerialBatchPlan {
                    commands: vec![
                        "stp disable".to_owned(),
                        "display current-configuration".to_owned(),
                    ],
                    line_ending: SerialLineEnding::Cr,
                    profile: SerialTerminalProfile::HuaweiVrp,
                    stop_on_error: true,
                    expect_rules: vec![SerialExpectRule {
                        pattern: "Continue? [Y/N]:".to_owned(),
                        reply: "Y".to_owned(),
                        is_regex: false,
                        append_line_ending: true,
                    }],
                    max_expect_rounds: 6,
                    per_command_timeout_millis: 5_000,
                    overall_timeout_millis: 15_000,
                    idle_timeout_millis: 500,
                    max_bytes_per_command: 64 * 1024,
                    max_pages_per_command: 10,
                },
            )
            .await
            .expect("批量执行应成功");

        assert!(!result.stopped_on_error);
        assert_eq!(result.completed_commands, 2);
        assert_eq!(result.steps[0].expect_replies, 1);
        assert_eq!(result.steps[0].completion, SerialQueryCompletion::Prompt);
        assert_eq!(result.steps[1].pages, 1);
        assert_eq!(result.steps[1].completion, SerialQueryCompletion::Prompt);
        assert!(result.steps[1].redacted_text.contains("page2"));
        assert_eq!(
            transport.writes(),
            vec![
                b"stp disable\r".to_vec(),
                b"Y\r".to_vec(),
                b"display current-configuration\r".to_vec(),
                b" ".to_vec(),
            ]
        );
    }

    #[tokio::test]
    async fn batch_runner_handles_multi_stage_save_interaction() {
        let transport = FakeTransport::with_batches(vec![
            vec![b"save\r\nWarning: The current configuration will be written to the device. Continue? [Y/N]:".to_vec()],
            vec![b"Y\r\nInfo: Please input the file name(*.cfg, *.zip, *.dat):".to_vec()],
            vec![b"vrpcfg.zip\r\nNow saving the current configuration...\r\n<WB-SW01>".to_vec()],
        ]);
        let result = SerialBatchRunner
            .run(
                &transport,
                SerialBatchPlan {
                    commands: vec!["save".to_owned()],
                    line_ending: SerialLineEnding::Cr,
                    profile: SerialTerminalProfile::HuaweiVrp,
                    stop_on_error: true,
                    expect_rules: vec![
                        SerialExpectRule {
                            pattern: "[Y/N]:".to_owned(),
                            reply: "Y".to_owned(),
                            is_regex: false,
                            append_line_ending: true,
                        },
                        SerialExpectRule {
                            pattern: "Please input the file name".to_owned(),
                            reply: "vrpcfg.zip".to_owned(),
                            is_regex: false,
                            append_line_ending: true,
                        },
                    ],
                    max_expect_rounds: 6,
                    per_command_timeout_millis: 5_000,
                    overall_timeout_millis: 15_000,
                    idle_timeout_millis: 500,
                    max_bytes_per_command: 64 * 1024,
                    max_pages_per_command: 10,
                },
            )
            .await
            .expect("多级保存应完成");

        assert!(!result.stopped_on_error);
        assert_eq!(result.steps[0].expect_replies, 2);
        assert_eq!(result.steps[0].completion, SerialQueryCompletion::Prompt);
        assert_eq!(
            transport.writes(),
            vec![
                b"save\r".to_vec(),
                b"Y\r".to_vec(),
                b"vrpcfg.zip\r".to_vec()
            ]
        );
    }

    #[tokio::test]
    async fn batch_runner_stops_immediately_on_vrp_error_without_sending_next_command() {
        let transport = FakeTransport::with_batches(vec![
            vec![b"system-view\r\n[~WB-SW01]".to_vec()],
            vec![b"bad-cmd foo\r\n       ^\r\nError: Unrecognized command found at '^' position.\r\n[~WB-SW01]".to_vec()],
            vec![b"commit\r\n[~WB-SW01]".to_vec()],
        ]);
        let result = SerialBatchRunner
            .run(
                &transport,
                SerialBatchPlan {
                    commands: vec![
                        "system-view".to_owned(),
                        "bad-cmd foo".to_owned(),
                        "commit".to_owned(),
                        "quit".to_owned(),
                    ],
                    line_ending: SerialLineEnding::Cr,
                    profile: SerialTerminalProfile::HuaweiVrp,
                    stop_on_error: true,
                    expect_rules: Vec::new(),
                    max_expect_rounds: 6,
                    per_command_timeout_millis: 5_000,
                    overall_timeout_millis: 15_000,
                    idle_timeout_millis: 500,
                    max_bytes_per_command: 64 * 1024,
                    max_pages_per_command: 10,
                },
            )
            .await
            .expect("批量执行应返回结构化刹车结果");

        assert!(result.stopped_on_error);
        assert_eq!(result.completed_commands, 2);
        assert_eq!(result.failed_index, Some(1));
        assert_eq!(result.failed_command.as_deref(), Some("bad-cmd foo"));
        assert_eq!(result.remaining_commands, vec!["commit", "quit"]);
        assert!(result.steps[1].error_detected);
        assert!(
            result.steps[1]
                .error_line
                .as_deref()
                .is_some_and(|line| line.contains("Unrecognized command"))
        );
        // 第 3 条 commit 绝对不能被发送到串口
        assert_eq!(
            transport.writes(),
            vec![b"system-view\r".to_vec(), b"bad-cmd foo\r".to_vec()]
        );
    }

    #[tokio::test]
    async fn batch_runner_redacts_password_lines_without_polluting_following_display() {
        let transport = FakeTransport::with_batches(vec![
            vec![
                b"local-user admin password irreversible-cipher TopSecret123!\r\n[~WB-SW01-aaa]"
                    .to_vec(),
            ],
            vec![
                b"display ip interface brief\r\nVlanif1 10.0.0.1/24 up up\r\n[~WB-SW01-aaa]"
                    .to_vec(),
            ],
        ]);
        let result = SerialBatchRunner
            .run(
                &transport,
                SerialBatchPlan {
                    commands: vec![
                        "local-user admin password irreversible-cipher TopSecret123!".to_owned(),
                        "display ip interface brief".to_owned(),
                    ],
                    line_ending: SerialLineEnding::Cr,
                    profile: SerialTerminalProfile::HuaweiVrp,
                    stop_on_error: true,
                    expect_rules: Vec::new(),
                    max_expect_rounds: 6,
                    per_command_timeout_millis: 5_000,
                    overall_timeout_millis: 15_000,
                    idle_timeout_millis: 500,
                    max_bytes_per_command: 64 * 1024,
                    max_pages_per_command: 10,
                },
            )
            .await
            .expect("批量执行应成功");

        assert_eq!(result.steps[0].command, "[敏感行已遮盖]");
        assert!(!result.steps[0].redacted_text.contains("TopSecret123!"));
        assert!(result.steps[0].redacted_text.contains("[敏感行已遮盖]"));
        assert_eq!(result.steps[1].command, "display ip interface brief");
        assert!(
            result.steps[1]
                .redacted_text
                .contains("Vlanif1 10.0.0.1/24 up up")
        );
        assert!(!result.steps[1].redacted_text.contains("[敏感行已遮盖]"));
    }

    #[test]
    fn batch_classifier_rejects_mixed_write_command_in_readonly_batch() {
        assert_eq!(
            classify_serial_batch(
                SerialTerminalProfile::HuaweiVrp,
                &[
                    "display version".to_owned(),
                    "display ip interface brief".to_owned()
                ]
            ),
            SerialQueryRisk::ReadOnly
        );
        assert_eq!(
            classify_serial_batch(
                SerialTerminalProfile::HuaweiVrp,
                &["display version".to_owned(), "system-view".to_owned()]
            ),
            SerialQueryRisk::Mutating
        );
        assert_eq!(
            classify_serial_batch(
                SerialTerminalProfile::HuaweiVrp,
                &["display version".to_owned(), "interface Vlanif1".to_owned()]
            ),
            SerialQueryRisk::Unknown
        );
    }
}
