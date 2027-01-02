# `remoteops-autopilot-sqlite`

`remoteops-autopilot-sqlite` 是 Autopilot [`TicketStore`](../../core/README.md) 扩展插槽的真实 SQLite WAL 持久化适配器，提供单事务 `BEGIN IMMEDIATE` 原子提交、乐观锁版本校验、幂等提交恢复（`step_commits` + `lookup_commit`）以及单工单历次换码远端会话审计轨迹。

## 核心特性

- **SQLite WAL 与幂等迁移**：文件模式自动启用 `PRAGMA foreign_keys = ON`、`PRAGMA journal_mode = WAL`、`PRAGMA synchronous = NORMAL` 与 `PRAGMA busy_timeout = 5000`，基于 `PRAGMA user_version` 进行幂等 Schema 初始化（支持 `v0 -> v2` 与 `v1 -> v2` 平滑升级）。
- **11 张核心与通知外发表**：落盘运转核心表（`tickets`、`ticket_events`、`checkpoints`、`actions_and_approvals`、`remote_sessions`）、幂等提交索引表 `step_commits`、配置表（`users`、`models`、`context_sources`）以及通知持久化表（`notification_outbox`、`ticket_notification_policies`），表结构严禁包含任何远端控制码明文列或外部推送密钥/URL 列。
- **崩溃一致性与零部分写入**：`create_ticket`、`commit_step` 与通知发件箱入队/状态迁移均采用 `BEGIN IMMEDIATE` 单事务边界，任一不变量校验失败自动整事务回滚。

## 许可证与零 AGPL 依赖边界

- 本 crate 独立采用 **`MIT OR Apache-2.0`** 双许可发布，不继承仓库根目录的 `AGPL-3.0-only` 许可证；完整许可文本见 [LICENSE-MIT](LICENSE-MIT) 与 [LICENSE-APACHE](LICENSE-APACHE)。
- 本目录严格维持**零 AGPL 依赖边界**：正常依赖仅包含 `remoteops-autopilot-core` 与宽松许可的 Rust 基础库（`rusqlite`、`serde`、`serde_json`、`chrono`、`async-trait`、`thiserror`），不依赖任何 `remoteops-*`（AGPL）crate、`rmcp`、Web/HTTP 框架、GUI 或异步运行时（`tokio`）。
- 向 `autopilot/adapters/sqlite/` 目录提交的任何贡献（Contribution），除非提交时另有明确书面说明，均默认同时按 `MIT OR Apache-2.0` 双许可授权。

## 验证命令

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo +1.95.0 check -p remoteops-autopilot-sqlite --all-targets --locked
cargo test -p remoteops-autopilot-sqlite --locked
cargo tree -p remoteops-autopilot-sqlite -e normal
```

关于核心纯逻辑契约请参阅 [`autopilot/core/README.md`](../../core/README.md)，关于仓库其余部分的架构与许可说明请参阅根目录 [README.md](../../../README.md)。
