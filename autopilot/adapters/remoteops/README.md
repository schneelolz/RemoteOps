# `remoteops-autopilot-remoteops`

`remoteops-autopilot-remoteops` 为 Autopilot 核心引擎提供面向 `RemoteOps` 真实协议栈的两大适配器实现：

1. **`RemoteOpsExecutor`（实现 `remoteops_autopilot_core::RemoteExecutor`）**：封装 `Arc<RelayClient>` 与 `remoteops_tool_runtime::ToolRuntime<RelayClient>`，负责控制码格式校验与按需配对、权威 `SessionControlState.controller_generation` 绑定核验、只读诊断工具执行、交互态检测、急停与会话释放。
2. **`RemoteOpsModelProvider`（实现 `remoteops_autopilot_core::ModelProvider`）**：封装 `remoteops_ai::AiClient`、模型能力/单价配置与按需图片附件加载器 `AttachmentLoader`，提供费用预估、单轮图文/工具调用、真实 `usage` 算费以及超时/流中断后的 `ModelCallOutcome::UncertainBilling` 识别。

## M2-A2 阶段安全边界与保守策略

- **仅开放只读诊断工具**：当前里程碑在适配器层硬拒绝所有 `ActionKind::WriteBackground` 与 `ActionKind::GuiInput`（返回 `RemoteError::PermissionDenied`），且 `RemoteCapabilities.supports_gui_input` 固定为 `false`；仅允许通过共享 `ToolRuntime` 调用首批 5 个只读诊断工具：`list_connections`、`get_target_info`、`describe_host_capabilities`、`run_readonly_command`、`test_port`。
- **绝不伪造代际与控制确认**：配对时强制查询 Relay 权威 `SessionControlState.controller_generation` 并在获取失败时 fail-closed；`emergency_stop` 与 `release` 严格区分 `Confirmed` 与 `Uncertain`；`cancel` 在缺少可确认的原生活跃 `RequestId` 映射时诚实返回 `ControlConfirmation::Uncertain`。
- **严格超时未知映射**：底层 `ApplicationError::OperationTimedOut` 或执行超时一律映射为 `RemoteError::TimeoutOutcomeUnknown`，绝不降级为普通传输错误盲目重试。
- **诚实交互态报告**：`interaction_state` 仅在实时 `ConnectionDescriptor.role == SessionRole::HumanControl` 时报告 `gui_human_active: true`，无真实漂移信号时 `external_state_drift` 返回 `None`。
- **附件原文不落核心状态**：通过 `AttachmentLoader` 仅在发往模型前按 `AttachmentRef.id` 临时加载 `ImageInput`，图片二进制与 Base64 严禁进入 `Checkpoint`、`TicketEvent` 或调试日志。

## 许可证与依赖边界

- 本 crate 继承 `RemoteOps` 主仓库的 **`AGPL-3.0-only`** 许可证（见根目录 [LICENSE](../../../LICENSE)），与保持 `MIT OR Apache-2.0` 零 AGPL 依赖的 [`autopilot/core`](../../core/README.md) 与 [`autopilot/adapters/sqlite`](../sqlite/README.md) 清晰隔离。
- 正常依赖仅复用 workspace 已有协议/应用/AI crate 与基础库，**严禁依赖 `rmcp`、GUI 或 Web 框架**（`axum`、`remoteops-autopilot-sqlite`、`tempfile` 等仅限 `[dev-dependencies]` 用于离线集成测试）。

## 验证命令

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo +1.95.0 check -p remoteops-ai -p remoteops-autopilot-remoteops -p remoteops-controller-gui -p remoteops-serial-demo --all-targets --locked
cargo test -p remoteops-ai -p remoteops-autopilot-remoteops -p remoteops-controller-gui -p remoteops-serial-demo --locked
cargo tree -p remoteops-autopilot-remoteops -e normal --depth 2
```

关于核心编排契约请参阅 [`autopilot/core/README.md`](../../core/README.md)，关于仓库整体架构与许可说明请参阅根目录 [README.md](../../../README.md)。
