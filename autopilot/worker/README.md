# `remoteops-autopilot-worker`

`remoteops-autopilot-worker` 是 RemoteOps Autopilot 的无头后台工单调度库，与 `autopilot/server` 同进程共享同一个 `Arc<AutopilotEngine>`（保证内存短暂凭据 `EphemeralAccessCode` 绝不落盘）。

## 核心组件

- **`BlockingTicketStoreAdapter`**：将同步的 `Arc<SqliteTicketStore>` 通过 `tokio::task::spawn_blocking` 封装为异步不阻塞的 `TicketStore` + `TicketCatalog`，绝不在持锁期间 `.await`。
- **`UnavailableRemoteExecutor`**：未配置 Relay 时的受控离线只读模式 `RemoteExecutor`，所有控制确认诚实返回 `ControlConfirmation::Uncertain`。
- **`AutopilotWorker` & `WorkerHandle`**：
  - 单工单 Single-Flight 调度与全局并发上限控制；
  - 独立急停抢占路径（`WorkerHandle::emergency_stop` 立即触发取消标记抢占慢步骤，并并发落盘 `Closed(Aborted)`）；
  - 乐观锁冲突（`StoreError::VersionConflict`）优雅重载收敛，不崩盘且绝不重复执行远端动作；
  - 启动恢复（`run_startup_recovery`）自动收敛遗留 `Executing -> Unknown` 与旧 `Active -> Uncertain/None`，并投递仍为 `Running` 的工单；
  - 周期等待超时巡检（`evaluate_wait_timeout`）与低频兜底扫描 + `broadcast` 事件变更唤醒通道（供 SSE 订阅）。

## 许可证与依赖边界

- 本 crate 继承根工作区 **`AGPL-3.0-only`** 许可证（见根目录 [LICENSE](../../LICENSE)）。
- 严格保持**零 `axum`/HTTP/Web 依赖**，仅依赖 `autopilot/core`、`autopilot/adapters/sqlite` 与 `tokio` 等基础运行时库。

## 验证命令

```bash
cargo fmt --all -- --check
cargo clippy -p remoteops-autopilot-worker --all-targets --locked -- -D warnings
cargo +1.95.0 check -p remoteops-autopilot-worker --all-targets --locked
cargo test -p remoteops-autopilot-worker --locked
cargo tree -p remoteops-autopilot-worker -e normal --depth 2
```

关于核心编排引擎请参阅 [`autopilot/core/README.md`](../core/README.md)，关于无头 HTTP/SSE 服务请参阅 [`autopilot/server/README.md`](../server/README.md)。
