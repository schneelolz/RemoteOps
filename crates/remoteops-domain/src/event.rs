use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    ApprovalId, ControllerInstanceId, ControllerOwnerId, FileTransferId, PermissionMode, RequestId,
    SessionId, ShellId, ShellKind,
};

/// 事件来源。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventSource {
    /// 人工操作。
    Human,
    /// AI 工具调用。
    Ai,
    /// Agent、Relay 或 Controller 系统事件。
    System,
}

/// 审批状态。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalState {
    /// 不需要审批。
    NotRequired,
    /// 等待人工审批。
    Pending,
    /// 已批准。
    Approved,
    /// 已拒绝。
    Rejected,
    /// 审批已过期。
    Expired,
}

/// 串口数据位。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SerialDataBits {
    /// 5 数据位。
    Five,
    /// 6 数据位。
    Six,
    /// 7 数据位。
    Seven,
    /// 8 数据位。
    #[default]
    Eight,
}

/// 串口停止位。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SerialStopBits {
    /// 1 停止位。
    #[default]
    One,
    /// 2 停止位。
    Two,
}

/// 串口校验位。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SerialParity {
    /// 无校验。
    #[default]
    None,
    /// 奇校验。
    Odd,
    /// 偶校验。
    Even,
}

/// 串口流控方式。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SerialFlowControl {
    /// 不使用流控。
    #[default]
    None,
    /// XON/XOFF 软件流控。
    Software,
    /// RTS/CTS 硬件流控。
    Hardware,
}

/// 打开串口时使用的完整通信参数。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SerialSettings {
    /// 波特率。
    pub baud_rate: u32,
    /// 数据位。
    pub data_bits: SerialDataBits,
    /// 停止位。
    pub stop_bits: SerialStopBits,
    /// 校验位。
    pub parity: SerialParity,
    /// 流控方式。
    pub flow_control: SerialFlowControl,
}

impl Default for SerialSettings {
    fn default() -> Self {
        Self {
            baud_rate: 9_600,
            data_bits: SerialDataBits::Eight,
            stop_bits: SerialStopBits::One,
            parity: SerialParity::None,
            flow_control: SerialFlowControl::None,
        }
    }
}

/// 串口批量执行时的交互提示自动应答规则。
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SerialExpectRule {
    /// 匹配设备输出尾部新文本的模式（默认按字面量匹配，也可开启正则）。
    pub pattern: String,
    /// 命中模式后自动写入的应答内容。
    pub reply: String,
    /// 是否按正则表达式解析 `pattern`。
    #[serde(default)]
    pub is_regex: bool,
    /// 写入应答后是否自动追加命令行结束符。
    #[serde(default = "default_true")]
    pub append_line_ending: bool,
}

const fn default_true() -> bool {
    true
}

const fn default_serial_max_expect_rounds() -> u16 {
    6
}

/// 串口命令行结束符。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SerialLineEnding {
    /// 不追加结束符。
    None,
    /// 追加回车。
    #[default]
    Cr,
    /// 追加换行。
    Lf,
    /// 追加回车和换行。
    CrLf,
}

impl SerialLineEnding {
    /// 返回对应原始字节。
    #[must_use]
    pub const fn bytes(self) -> &'static [u8] {
        match self {
            Self::None => b"",
            Self::Cr => b"\r",
            Self::Lf => b"\n",
            Self::CrLf => b"\r\n",
        }
    }
}

/// 串口终端交互配置。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SerialTerminalProfile {
    /// 通用 ANSI 终端。
    Ansi,
    /// 华为 VRP Console。
    #[default]
    HuaweiVrp,
}

/// Windows Service 或平台服务操作。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceAction {
    /// 启动服务。
    Start,
    /// 停止服务。
    Stop,
    /// 重启服务。
    Restart,
}

/// 被控端电源操作。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerAction {
    /// 重启操作系统。
    Restart,
    /// 关闭操作系统。
    Shutdown,
}

/// 可以进入策略和审计层的远程操作。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemoteOperation {
    /// 读取宿主服务身份及只读业务能力清单。
    DescribeHostCapabilities,
    /// 查询宿主登记的只读业务能力；执行端核验实例和能力元数据。
    QueryHostCapability {
        /// 发现时返回的宿主进程实例。
        instance_id: String,
        /// 宿主能力标识。
        capability_id: String,
        /// 精确能力版本。
        version: String,
        /// 结构化业务参数。
        arguments: serde_json::Value,
    },
    /// 读取当前目标上下文与宿主事实，不启动图形 Provider。
    GetTargetContext,
    /// 列出本地显式启用的公开资源工具候选。
    ListResourceTools,
    /// 按固定版本和包摘要启动会话隔离的外部工具。
    StartResourceTool {
        /// 清单中的稳定工具标识。
        tool_id: String,
        /// 精确版本，禁止自动升级。
        version: String,
        /// 所选包的 SHA-256。
        sha256: String,
    },
    /// 显式受控平台验证；不会自动登记通过。
    ValidateResourceTool {
        /// 固定工具标识。
        tool_id: String,
        /// 固定工具版本。
        version: String,
        /// 固定包摘要。
        sha256: String,
    },
    /// 核对网页密码字段并生成单次绑定，不填写秘密。
    PrepareBrowserPassword {
        /// 当前会话的工具实例。
        instance_id: String,
        /// 预期站点来源，含协议和端口。
        expected_origin: String,
        /// 主文档中的唯一密码字段 CSS 选择器。
        selector: String,
        /// 供用户核对的账号。
        username: String,
    },
    /// 使用请求加密负载向已绑定的密码字段填写一次。
    FillBrowserPassword {
        /// 当前会话的工具实例。
        instance_id: String,
        /// Agent 签发的单次目标绑定。
        binding_id: String,
    },
    /// 调用已启动实例，所有上游调用均按高风险处理。
    CallResourceTool {
        /// 当前会话拥有的实例标识。
        instance_id: String,
        /// 上游声明的工具名称。
        tool_name: String,
        /// 结构化参数，不通过 Shell 拼接。
        arguments: serde_json::Value,
    },
    /// 停止当前会话拥有的外部工具实例。
    StopResourceTool {
        /// 当前会话拥有的实例标识。
        instance_id: String,
    },
    /// 打开持久交互式 Shell。
    OpenShell {
        /// Shell 类型。
        shell: ShellKind,
    },
    /// 在已经打开的持久 Shell 中执行命令。
    RunShellCommand {
        /// 持久 Shell 会话标识。
        shell_id: ShellId,
        /// 打开该会话时绑定的 Shell 类型。
        shell: ShellKind,
        /// 原始命令。
        command: String,
        /// 是否由调用者声明为只读。
        readonly: bool,
        /// 单次命令执行超时（秒）；缺省由 Agent 默认 120 秒，最高允许 600 秒。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_secs: Option<u64>,
    },
    /// 关闭持久交互式 Shell。
    CloseShell {
        /// 持久 Shell 会话标识。
        shell_id: ShellId,
    },
    /// 执行一次命令。
    RunCommand {
        /// Shell 类型。
        shell: ShellKind,
        /// 原始命令。
        command: String,
        /// 是否由调用者声明为只读。
        readonly: bool,
        /// 单次命令执行超时（秒）；缺省由 Agent 默认 120 秒，最高允许 600 秒。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_secs: Option<u64>,
    },
    /// 探测 TCP 端口。
    TestPort {
        /// 目标主机。
        host: String,
        /// 目标端口。
        port: u16,
    },
    /// 上传文件。
    UploadFile {
        /// Agent 目标路径。
        remote_path: String,
        /// 文件大小。
        size: u64,
        /// SHA-256 哈希。
        sha256: String,
        /// 是否允许覆盖。
        overwrite: bool,
        /// 上传到 Unix/Linux 目标后是否赋予可执行权限位；缺省 false 保持兼容。
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        executable: bool,
    },
    /// 开始一次分块文件上传。
    BeginUploadFile {
        /// 分块传输标识。
        transfer_id: FileTransferId,
        /// Agent 目标路径。
        remote_path: String,
        /// 文件总大小。
        size: u64,
        /// 完整文件 SHA-256。
        sha256: String,
        /// 是否允许覆盖。
        overwrite: bool,
        /// 上传到 Unix/Linux 目标后是否赋予可执行权限位；缺省 false 保持兼容。
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        executable: bool,
    },
    /// 写入一次文件上传分块。
    UploadFileChunk {
        /// 分块传输标识。
        transfer_id: FileTransferId,
        /// 分块起始偏移。
        offset: u64,
        /// 分块字节数。
        size: u64,
        /// 当前分块 SHA-256。
        sha256: String,
    },
    /// 校验并完成一次分块文件上传。
    CompleteUploadFile {
        /// 分块传输标识。
        transfer_id: FileTransferId,
    },
    /// 取消一次未完成的分块文件上传。
    AbortUploadFile {
        /// 分块传输标识。
        transfer_id: FileTransferId,
    },
    /// 下载文件。
    DownloadFile {
        /// Agent 文件路径。
        remote_path: String,
        /// Controller 是否要覆盖 transfer-root 内的现有本地文件。
        overwrite_local: bool,
    },
    /// 在分块下载前验证控制端本地覆盖授权，不返回文件内容。
    AuthorizeDownloadFile {
        /// Agent 文件路径。
        remote_path: String,
        /// Controller 是否要覆盖 transfer-root 内的现有本地文件。
        overwrite_local: bool,
    },
    /// 分块读取 Agent 文件。
    DownloadFileChunk {
        /// Agent 文件路径。
        remote_path: String,
        /// 分块起始偏移。
        offset: u64,
        /// 本次最多读取的字节数。
        max_bytes: u64,
    },
    /// 读取文件元数据和 SHA-256。
    GetFileMetadata {
        /// Agent 文件路径。
        remote_path: String,
        /// 是否同时流式计算完整文件 SHA-256。
        include_sha256: bool,
    },
    /// 移动或重命名文件。
    MoveFile {
        /// Agent 源文件路径。
        source_path: String,
        /// Agent 目标文件路径。
        destination_path: String,
        /// 是否允许覆盖目标文件。
        overwrite: bool,
    },
    /// 删除单个普通文件。
    DeleteFile {
        /// Agent 文件路径。
        remote_path: String,
    },
    /// 为一个固定目标创建持续 TCP 监听，生命周期绑定当前控制授权。
    CreateTcpForward {
        /// 现场可访问的固定主机。
        host: String,
        /// 固定端口。
        port: u16,
        /// 操作者本机的实际回环监听地址。
        local_address: String,
    },
    /// 向用户明确指定的单个 TCP 目标发送并接收有界数据。
    TcpExchange {
        /// 目标主机。
        host: String,
        /// 目标端口。
        port: u16,
        /// 发送字节数。
        byte_count: usize,
        /// 发送内容 SHA-256。
        request_sha256: String,
        /// 最多接收字节数。
        max_response_bytes: usize,
        /// 连接和读取超时毫秒数。
        timeout_millis: u64,
    },
    /// 查询当前进程列表。
    ListProcesses,
    /// 终止指定进程树。
    TerminateProcess {
        /// 操作系统进程标识。
        process_id: u32,
    },
    /// 查询系统服务列表。
    ListServices,
    /// 控制指定系统服务。
    ControlService {
        /// 服务短名称。
        service_name: String,
        /// 服务动作。
        action: ServiceAction,
    },
    /// 执行重启或关机。
    PowerControl {
        /// 电源动作。
        action: PowerAction,
    },
    /// 打开串口。
    OpenSerial {
        /// 串口名称。
        port_name: String,
        /// 完整串口通信参数。
        settings: SerialSettings,
        /// 是否允许写入。
        writable: bool,
    },
    /// 枚举 Agent 可见串口。
    ListSerial,
    /// 向串口写入字节。
    WriteSerial {
        /// 串口会话标识。
        serial_session_id: String,
        /// 写入字节数。
        byte_count: usize,
        /// 写入内容 SHA-256。
        sha256: String,
    },
    /// 执行一条有界的结构化串口查询。
    RunSerialQuery {
        /// 串口会话标识。
        serial_session_id: String,
        /// 不含结束符的完整命令。
        command: String,
        /// 行结束符。
        line_ending: SerialLineEnding,
        /// 终端配置。
        profile: SerialTerminalProfile,
        /// 总超时毫秒数。
        overall_timeout_millis: u64,
        /// 空闲完成毫秒数。
        idle_timeout_millis: u64,
        /// 最大接收字节数。
        max_bytes: usize,
        /// 最大自动翻页次数。
        max_pages: u16,
        /// 是否声明为只读查询。
        readonly: bool,
    },
    /// 按顺序逐条执行一批有界的结构化串口命令。
    RunSerialBatch {
        /// 串口会话标识。
        serial_session_id: String,
        /// 按顺序逐条执行的完整命令列表（不含行结束符）。
        commands: Vec<String>,
        /// 行结束符。
        line_ending: SerialLineEnding,
        /// 终端配置。
        profile: SerialTerminalProfile,
        /// 命中设备报错或执行异常时是否立即中止后续命令。
        #[serde(default = "default_true")]
        stop_on_error: bool,
        /// 可选的交互提示自动应答规则。
        #[serde(default)]
        expect_rules: Vec<SerialExpectRule>,
        /// 单条命令允许的最大自动应答轮次。
        #[serde(default = "default_serial_max_expect_rounds")]
        max_expect_rounds: u16,
        /// 单条命令超时毫秒数。
        per_command_timeout_millis: u64,
        /// 整批执行总超时毫秒数。
        overall_timeout_millis: u64,
        /// 空闲完成毫秒数。
        idle_timeout_millis: u64,
        /// 单条命令最大接收字节数。
        max_bytes_per_command: usize,
        /// 单条命令最大自动翻页次数。
        max_pages_per_command: u16,
        /// 是否声明为只读批量查询。
        readonly: bool,
    },
    /// 关闭串口会话。
    CloseSerial {
        /// 串口会话标识。
        serial_session_id: String,
    },
    /// 执行 SSH 命令。
    RunSsh {
        /// SSH 目标。
        host: String,
        /// SSH 端口。
        port: u16,
        /// SSH 用户名。
        username: String,
        /// Agent 本地私钥路径。
        identity_file: Option<String>,
        /// Agent 本地 `known_hosts` 路径。
        known_hosts_file: Option<String>,
        /// 远程命令。
        command: String,
        /// 是否声明为只读命令。
        readonly: bool,
    },
    /// 关闭连接。
    CloseConnection,
    /// 人工接管写入权。
    HumanTakeover,
    /// 释放人工接管，让 AI 恢复按策略工作。
    ReleaseHumanTakeover,
    /// 立即中止当前会话中的全部在途操作和交互资源。
    EmergencyStop,
    /// 中断尚未完成的远程请求。
    CancelRequest {
        /// 被中断的请求标识。
        request_id: RequestId,
    },
    /// 获取当前用户桌面能力和窗口状态。
    VisualObserve {
        /// 是否包含截图。
        include_screenshot: bool,
        /// 是否包含 UI Automation 树。
        include_ui_tree: bool,
        /// 可选目标显示器标识（如 `\\.\DISPLAY1`）；省略时默认截取主屏。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_id: Option<String>,
    },
    /// 按已观察到的窗口指纹将指定顶级窗口前置激活。
    VisualFocusWindow {
        /// 目标窗口的 SHA-256 指纹。
        window_fingerprint: String,
    },
    /// 等待指定的窗口、文本或状态变化。
    VisualWaitFor {
        /// 等待条件的 JSON 描述。
        condition: String,
        /// 最大等待毫秒数。
        timeout_millis: u64,
    },
    /// 调用一个 UIA 控件动作。
    VisualInvoke {
        /// 目标控件或坐标。
        target: crate::VisualTarget,
        /// 结构化动作名称。
        action: String,
    },
    /// 向已验证文本控件输入文字。
    VisualTypeText {
        /// 目标控件。
        target: crate::VisualTarget,
        /// 文本内容；敏感输入不得使用此字段。
        text: String,
    },
    /// UIA 不可用时的坐标或键盘回退输入。
    VisualSendInput {
        /// 目标坐标。
        target: crate::VisualTarget,
        /// 键鼠输入的 JSON 描述。
        input: String,
    },
    /// 停止当前图形 Provider 会话。
    VisualStop,
}

impl RemoteOperation {
    /// 在权限判断和执行前，将 Windows 目标的默认 Shell 解析为 CMD。
    pub fn resolve_windows_shell(&mut self) {
        match self {
            Self::RunCommand { shell, .. }
            | Self::OpenShell { shell }
            | Self::RunShellCommand { shell, .. }
                if *shell == ShellKind::System =>
            {
                *shell = ShellKind::Cmd;
            }
            _ => {}
        }
    }

    /// 判断是否属于需要资源协议门禁的扩展操作。
    #[must_use]
    pub const fn is_resource_tool(&self) -> bool {
        matches!(
            self,
            Self::ListResourceTools
                | Self::StartResourceTool { .. }
                | Self::ValidateResourceTool { .. }
                | Self::PrepareBrowserPassword { .. }
                | Self::FillBrowserPassword { .. }
                | Self::CallResourceTool { .. }
                | Self::StopResourceTool { .. }
        )
    }

    /// 判断操作是否会访问图形 Provider，包括能力探测和会话停止。
    #[must_use]
    pub const fn is_visual(&self) -> bool {
        matches!(
            self,
            Self::VisualObserve { .. }
                | Self::VisualFocusWindow { .. }
                | Self::VisualWaitFor { .. }
                | Self::VisualInvoke { .. }
                | Self::VisualTypeText { .. }
                | Self::VisualSendInput { .. }
                | Self::VisualStop
        )
    }
}

/// 统一事件负载。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventPayload {
    /// 会话已建立。
    SessionOpened,
    /// 会话传输中断。
    SessionDisconnected,
    /// 会话恢复。
    SessionResumed,
    /// 会话关闭。
    SessionClosed,
    /// 操作已请求。
    OperationRequested {
        /// 远程操作。
        operation: RemoteOperation,
    },
    /// 操作需要审批。
    ApprovalRequired {
        /// 审批标识。
        approval_id: ApprovalId,
        /// 审批原因。
        reason: String,
    },
    /// 操作开始。
    OperationStarted,
    /// 标准输出或标准错误分片。
    OutputChunk {
        /// 是否来自标准错误。
        stderr: bool,
        /// UTF-8 文本；非 UTF-8 数据由设备层编码。
        text: String,
    },
    /// 工具准备进度；字节只描述下载，不代表总体完成百分比。
    ResourceToolProgress {
        /// 固定工具标识。
        tool_id: String,
        /// waiting、download、verify、extract、cached、starting、ready、failed、cancelled。
        stage: String,
        /// 实际完成字节数。
        completed: u64,
        /// 包声明总字节数，未知时为空。
        total: Option<u64>,
        /// 已测下载速度，其他阶段为零。
        bytes_per_second: u64,
    },
    /// 操作完成。
    OperationCompleted {
        /// 退出码；非进程操作可以为空。
        exit_code: Option<i32>,
        /// 结果摘要。
        summary: String,
    },
    /// 操作失败。
    OperationFailed {
        /// 稳定错误码。
        code: String,
        /// 可安全展示的错误信息。
        message: String,
    },
    /// 操作已取消。
    OperationCancelled,
}

/// 人工、AI 和系统共用的会话事件。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoteEvent {
    /// 事件序号。
    pub sequence: u64,
    /// 目标会话。
    pub session_id: SessionId,
    /// 可选请求标识。
    pub request_id: Option<RequestId>,
    /// 事件来源。
    pub source: EventSource,
    /// 审批状态。
    pub approval: ApprovalState,
    /// 事件负载。
    pub payload: EventPayload,
    /// 事件时间。
    pub occurred_at: DateTime<Utc>,
}

/// 可持久化或导出的脱敏审计事件。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AuditEvent {
    /// 目标会话。
    pub session_id: SessionId,
    /// 可选请求标识。
    pub request_id: Option<RequestId>,
    /// 事件所属的稳定 Controller Owner；旧审计记录可能为空。
    #[serde(default)]
    pub owner_id: Option<ControllerOwnerId>,
    /// 产生该审计记录的 Controller 实例；旧审计记录可能为空。
    #[serde(default)]
    pub controller_instance_id: Option<ControllerInstanceId>,
    /// 事件来源。
    pub source: EventSource,
    /// 脱敏后的操作说明。
    pub action: String,
    /// 脱敏后的结果摘要。
    pub result: String,
    /// 审批状态。
    pub approval: ApprovalState,
    /// 事件发生时生效的权限模式。
    #[serde(default)]
    pub permission_mode: PermissionMode,
    /// 记录时间。
    pub occurred_at: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial_settings_round_trip_with_all_parameters() {
        let operation = RemoteOperation::OpenSerial {
            port_name: "COM7".to_owned(),
            settings: SerialSettings {
                baud_rate: 115_200,
                data_bits: SerialDataBits::Seven,
                stop_bits: SerialStopBits::Two,
                parity: SerialParity::Even,
                flow_control: SerialFlowControl::Hardware,
            },
            writable: true,
        };
        let json = serde_json::to_string(&operation).expect("串口操作应能序列化");
        let restored =
            serde_json::from_str::<RemoteOperation>(&json).expect("串口操作应能反序列化");

        assert_eq!(restored, operation);
        assert!(json.contains("\"baud_rate\":115200"));
        assert!(json.contains("\"data_bits\":\"seven\""));
        assert!(json.contains("\"stop_bits\":\"two\""));
        assert!(json.contains("\"parity\":\"even\""));
        assert!(json.contains("\"flow_control\":\"hardware\""));
    }

    #[test]
    fn structured_serial_query_round_trips_without_losing_bounds() {
        let operation = RemoteOperation::RunSerialQuery {
            serial_session_id: "serial-session-7".to_owned(),
            command: "display interface brief".to_owned(),
            line_ending: SerialLineEnding::Cr,
            profile: SerialTerminalProfile::HuaweiVrp,
            overall_timeout_millis: 30_000,
            idle_timeout_millis: 1_200,
            max_bytes: 128 * 1024,
            max_pages: 50,
            readonly: true,
        };

        let json = serde_json::to_string(&operation).expect("结构化串口查询应能序列化");
        let restored =
            serde_json::from_str::<RemoteOperation>(&json).expect("结构化串口查询应能反序列化");

        assert_eq!(restored, operation);
        assert!(json.contains("\"kind\":\"run_serial_query\""));
        assert!(json.contains("\"profile\":\"huawei_vrp\""));
        assert!(json.contains("\"max_pages\":50"));
    }

    #[test]
    fn structured_serial_batch_round_trips_with_expect_rules() {
        let operation = RemoteOperation::RunSerialBatch {
            serial_session_id: "serial-session-8".to_owned(),
            commands: vec![
                "display version".to_owned(),
                "display ip interface brief".to_owned(),
            ],
            line_ending: SerialLineEnding::Cr,
            profile: SerialTerminalProfile::HuaweiVrp,
            stop_on_error: true,
            expect_rules: vec![SerialExpectRule {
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
            readonly: true,
        };

        let json = serde_json::to_string(&operation).expect("批量串口操作应能序列化");
        let restored =
            serde_json::from_str::<RemoteOperation>(&json).expect("批量串口操作应能反序列化");

        assert_eq!(restored, operation);
        assert!(json.contains("\"kind\":\"run_serial_batch\""));
        assert!(json.contains("\"stop_on_error\":true"));
        assert!(json.contains("\"[Y/N]:\""));
    }

    #[test]
    fn visual_operation_round_trips_with_target_fingerprint() {
        let operation = RemoteOperation::VisualInvoke {
            target: crate::VisualTarget::Control {
                window_fingerprint: "window-1".to_owned(),
                automation_id: Some("ok".to_owned()),
                name: Some("OK".to_owned()),
                control_type: Some("button".to_owned()),
                target_fingerprint: "control-1".to_owned(),
            },
            action: "invoke".to_owned(),
        };
        let encoded = serde_json::to_string(&operation).expect("图形操作应能序列化");
        let restored =
            serde_json::from_str::<RemoteOperation>(&encoded).expect("图形操作应能反序列化");
        assert_eq!(restored, operation);
        assert!(encoded.contains("visual_invoke"));
        assert!(encoded.contains("control-1"));
    }

    #[test]
    fn visual_observe_display_id_is_backward_compatible_and_focus_window_is_visual() {
        let legacy: RemoteOperation = serde_json::from_str(
            r#"{"kind":"visual_observe","include_screenshot":true,"include_ui_tree":false}"#,
        )
        .expect("旧版 visual_observe 载荷应兼容反序列化");
        assert_eq!(
            legacy,
            RemoteOperation::VisualObserve {
                include_screenshot: true,
                include_ui_tree: false,
                display_id: None,
            }
        );
        let legacy_encoded = serde_json::to_string(&legacy).expect("无 display_id 应能序列化");
        assert!(!legacy_encoded.contains("display_id"));

        let secondary = RemoteOperation::VisualObserve {
            include_screenshot: true,
            include_ui_tree: true,
            display_id: Some(r"\\.\DISPLAY2".to_owned()),
        };
        let encoded = serde_json::to_string(&secondary).expect("带 display_id 应能序列化");
        let restored =
            serde_json::from_str::<RemoteOperation>(&encoded).expect("带 display_id 应能反序列化");
        assert_eq!(restored, secondary);
        assert!(restored.is_visual());

        let focus = RemoteOperation::VisualFocusWindow {
            window_fingerprint: "a".repeat(64),
        };
        assert!(focus.is_visual());
        let focus_json = serde_json::to_string(&focus).expect("visual_focus_window 应能序列化");
        assert!(focus_json.contains("\"kind\":\"visual_focus_window\""));
        assert_eq!(
            serde_json::from_str::<RemoteOperation>(&focus_json)
                .expect("visual_focus_window 应能反序列化"),
            focus
        );
    }

    #[test]
    fn upload_file_executable_flag_is_backward_compatible() {
        let legacy_upload: RemoteOperation = serde_json::from_str(
            r#"{"kind":"upload_file","remote_path":"bin/app","size":12,"sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","overwrite":false}"#,
        )
        .expect("旧版 upload_file 载荷应兼容反序列化");
        assert_eq!(
            legacy_upload,
            RemoteOperation::UploadFile {
                remote_path: "bin/app".to_owned(),
                size: 12,
                sha256: "a".repeat(64),
                overwrite: false,
                executable: false,
            }
        );
        let legacy_json =
            serde_json::to_string(&legacy_upload).expect("executable=false 应能序列化");
        assert!(!legacy_json.contains("executable"));

        let transfer_id = FileTransferId::new();
        let legacy_begin_json = format!(
            r#"{{"kind":"begin_upload_file","transfer_id":"{transfer_id}","remote_path":"bin/app","size":12,"sha256":"{}","overwrite":true}}"#,
            "b".repeat(64)
        );
        let legacy_begin: RemoteOperation = serde_json::from_str(&legacy_begin_json)
            .expect("旧版 begin_upload_file 载荷应兼容反序列化");
        assert_eq!(
            legacy_begin,
            RemoteOperation::BeginUploadFile {
                transfer_id,
                remote_path: "bin/app".to_owned(),
                size: 12,
                sha256: "b".repeat(64),
                overwrite: true,
                executable: false,
            }
        );
        assert!(
            !serde_json::to_string(&legacy_begin)
                .expect("begin_upload_file executable=false 应能序列化")
                .contains("executable")
        );

        let exec_upload = RemoteOperation::UploadFile {
            remote_path: "bin/run.sh".to_owned(),
            size: 12,
            sha256: "c".repeat(64),
            overwrite: true,
            executable: true,
        };
        let exec_json = serde_json::to_string(&exec_upload).expect("executable=true 应能序列化");
        assert!(exec_json.contains("\"executable\":true"));
        assert_eq!(
            serde_json::from_str::<RemoteOperation>(&exec_json)
                .expect("executable=true 应能反序列化"),
            exec_upload
        );
    }

    #[test]
    fn command_timeout_secs_is_backward_compatible() {
        let legacy_cmd: RemoteOperation = serde_json::from_str(
            r#"{"kind":"run_command","shell":"system","command":"uname -a","readonly":true}"#,
        )
        .expect("旧版 run_command 载荷应兼容反序列化");
        assert_eq!(
            legacy_cmd,
            RemoteOperation::RunCommand {
                shell: ShellKind::System,
                command: "uname -a".to_owned(),
                readonly: true,
                timeout_secs: None,
            }
        );
        assert!(
            !serde_json::to_string(&legacy_cmd)
                .expect("timeout_secs=None 应能序列化")
                .contains("timeout_secs")
        );

        let long_cmd = RemoteOperation::RunCommand {
            shell: ShellKind::System,
            command: "cargo build".to_owned(),
            readonly: false,
            timeout_secs: Some(600),
        };
        let long_json = serde_json::to_string(&long_cmd).expect("带 timeout_secs 应能序列化");
        assert!(long_json.contains("\"timeout_secs\":600"));
        assert_eq!(
            serde_json::from_str::<RemoteOperation>(&long_json)
                .expect("带 timeout_secs 应能反序列化"),
            long_cmd
        );

        let shell_id = ShellId::new();
        let legacy_shell_json = format!(
            r#"{{"kind":"run_shell_command","shell_id":"{shell_id}","shell":"system","command":"make","readonly":false}}"#
        );
        let legacy_shell: RemoteOperation = serde_json::from_str(&legacy_shell_json)
            .expect("旧版 run_shell_command 载荷应兼容反序列化");
        assert_eq!(
            legacy_shell,
            RemoteOperation::RunShellCommand {
                shell_id,
                shell: ShellKind::System,
                command: "make".to_owned(),
                readonly: false,
                timeout_secs: None,
            }
        );
        assert!(
            !serde_json::to_string(&legacy_shell)
                .expect("shell timeout_secs=None 应能序列化")
                .contains("timeout_secs")
        );
    }
}
