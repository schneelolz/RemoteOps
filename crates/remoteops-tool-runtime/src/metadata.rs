//! 协议无关的高层工具元信息与安全行为声明。

/// 工具的协议无关安全行为特征，可映射到 MCP annotations 或无头策略引擎。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct ToolSafety {
    /// 是否为只读工具（不修改远端或本机状态）。
    pub read_only: bool,
    /// 是否具有潜在破坏性。
    pub destructive: bool,
    /// 相同输入重复调用是否幂等。
    pub idempotent: bool,
    /// 是否与外部/远端主机环境交互。
    pub open_world: bool,
}

/// 单个高层工具的静态元信息描述。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolDescriptor {
    /// 规范工具名称（与对外 MCP 工具名保持一致）。
    pub name: &'static str,
    /// 可选展示标题。
    pub title: Option<&'static str>,
    /// 简明中文摘要说明。
    pub summary: &'static str,
    /// 工具安全行为声明。
    pub safety: ToolSafety,
}

/// 迁移到共享运行时的纯只读诊断与核对工具元信息清单（共 8 个）。
pub const READONLY_DIAGNOSTIC_TOOLS: &[ToolDescriptor] = &[
    ToolDescriptor {
        name: "list_connections",
        title: Some("列出远程连接"),
        summary: "列出所有已配对连接及其不可变 session_id、交换目录与控制状态。",
        safety: ToolSafety {
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
    },
    ToolDescriptor {
        name: "get_target_info",
        title: Some("读取目标信息"),
        summary: "按精确 session_id 获取目标主机、系统、运行上下文、能力和控制状态。",
        safety: ToolSafety {
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
    },
    ToolDescriptor {
        name: "describe_host_capabilities",
        title: None,
        summary: "查询绑定在当前会话上的宿主业务提供方标识、实例及只读能力清单。",
        safety: ToolSafety {
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
    },
    ToolDescriptor {
        name: "run_readonly_command",
        title: Some("执行只读命令"),
        summary: "在精确 session_id 上通过一次性 Shell 执行白名单中的单条只读查询命令。",
        safety: ToolSafety {
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: true,
        },
    },
    ToolDescriptor {
        name: "test_port",
        title: Some("探测现场端口"),
        summary: "按精确 session_id 从现场 Agent 所在网络探测 TCP 端口连通性。",
        safety: ToolSafety {
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: true,
        },
    },
    ToolDescriptor {
        name: "list_processes",
        title: Some("列出进程"),
        summary: "读取 Agent 当前进程列表。",
        safety: ToolSafety {
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
    },
    ToolDescriptor {
        name: "list_services",
        title: Some("列出系统服务"),
        summary: "读取 Windows Service 或平台服务列表。",
        safety: ToolSafety {
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
    },
    ToolDescriptor {
        name: "get_file_metadata",
        title: Some("读取文件元数据"),
        summary: "读取 Agent transfer-root 内普通文件的大小、修改时间和小文件 SHA-256。",
        safety: ToolSafety {
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
    },
];

/// 首批迁入共享运行时的受控后台写工具元信息清单（共 3 个，与只读清单严格隔离）。
pub const CONTROLLED_WRITE_TOOLS: &[ToolDescriptor] = &[
    ToolDescriptor {
        name: "run_command",
        title: Some("执行审批命令"),
        summary: "通过一次性 Shell 执行受控非只读命令（共享无头入口禁止持久 shell_id）。",
        safety: ToolSafety {
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: true,
        },
    },
    ToolDescriptor {
        name: "control_service",
        title: Some("控制系统服务"),
        summary: "启动、停止或重启指定系统服务；受控高风险写操作必须携带有效授权凭证。",
        safety: ToolSafety {
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: false,
        },
    },
    ToolDescriptor {
        name: "terminate_process",
        title: Some("终止进程"),
        summary: "终止指定 PID 的进程树；拒绝非法 PID 且必须携带有效授权凭证。",
        safety: ToolSafety {
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: false,
        },
    },
];

/// 按规范工具名查找已注册的只读诊断工具元信息。
#[must_use]
pub fn find_readonly_tool_descriptor(name: &str) -> Option<&'static ToolDescriptor> {
    READONLY_DIAGNOSTIC_TOOLS
        .iter()
        .find(|descriptor| descriptor.name == name)
}

/// 按规范工具名查找已注册的受控写工具元信息。
#[must_use]
pub fn find_controlled_write_tool_descriptor(name: &str) -> Option<&'static ToolDescriptor> {
    CONTROLLED_WRITE_TOOLS
        .iter()
        .find(|descriptor| descriptor.name == name)
}

/// 按规范工具名查找已注册的高层工具元信息（包含只读诊断工具与受控后台写工具）。
#[must_use]
pub fn find_tool_descriptor(name: &str) -> Option<&'static ToolDescriptor> {
    find_readonly_tool_descriptor(name).or_else(|| find_controlled_write_tool_descriptor(name))
}
