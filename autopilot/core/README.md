# `remoteops-autopilot-core`

`remoteops-autopilot-core` 是 Autopilot 的纯逻辑核心契约与编排引擎库，定义强类型标识、脱敏凭据、注入式时钟（`Clock`）、工单/远端会话/动作三套解耦状态机、完整 `Checkpoint` 快照模型、5 大异步扩展插槽（`ContextProvider`、`ModelProvider`、`RemoteExecutor`、`TicketStore`、`Notifier`）、无副作用纯函数治理引擎（多背景从严合并与四道熔断阀）以及单步确定性编排核心 `AutopilotEngine`。

## 许可证与零 AGPL 依赖边界

- 本 crate 独立采用 **`MIT OR Apache-2.0`** 双许可发布，不继承仓库根目录的 `AGPL-3.0-only` 许可证；完整许可文本见 [LICENSE-MIT](LICENSE-MIT) 与 [LICENSE-APACHE](LICENSE-APACHE)。
- 本目录严格维持**零 AGPL 依赖边界**：仅依赖宽松许可的纯基础 Rust 库，禁止依赖任何 `remoteops-*` crate、`rmcp`、Web/HTTP 框架、GUI 或嵌入式数据库驱动。
- 向 `autopilot/core/` 目录提交的任何贡献（Contribution），除非提交时另有明确书面说明，均默认同时按 `MIT OR Apache-2.0` 双许可授权。

## 验证命令

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo +1.95.0 check -p remoteops-autopilot-core --all-targets --locked
cargo test -p remoteops-autopilot-core --locked
cargo tree -p remoteops-autopilot-core -e normal
```

关于仓库其余部分的架构与许可说明，请参阅根目录 [README.md](../../README.md)。
