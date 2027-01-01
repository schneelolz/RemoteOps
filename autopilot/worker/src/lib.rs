//! `remoteops-autopilot-worker`：无头后台工单调度库（零 HTTP/Web 依赖）。
//!
//! 职责边界：
//! - 通过 [`BlockingTicketStoreAdapter`] 将同步 `SqliteTicketStore` 放入 `spawn_blocking` 执行，不阻塞 Tokio 工作线程；
//! - 提供无 Relay 场景的 [`UnavailableRemoteExecutor`] 离线只读执行器；
//! - 提供 [`AutopilotWorker`] 与 [`WorkerHandle`]，实现单工单 Single-Flight、独立急停抢占、
//!   `VersionConflict` 优雅收敛、启动恢复、等待超时巡检与 SSE 实时事件广播。

mod blocking_store;
mod unavailable_remote;
mod worker;

pub use blocking_store::BlockingTicketStoreAdapter;
pub use unavailable_remote::UnavailableRemoteExecutor;
pub use worker::{
    AutopilotWorker, StartupRecoveryReport, TicketChangeNotice, WorkerConfig, WorkerHandle,
    WorkerJoinHandle,
};
