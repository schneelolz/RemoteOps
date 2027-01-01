//! Autopilot 的 `RemoteOps` 真实适配器集合。
//!
//! 本 crate 提供两个对接 `RemoteOps` 真实组件的核心扩展实现：
//! - [`RemoteOpsExecutor`]：基于 `RelayClient` 与共享 `ToolRuntime` 实现 [`remoteops_autopilot_core::RemoteExecutor`]；
//! - [`RemoteOpsModelProvider`]：基于 `remoteops_ai::AiClient` 与 [`AttachmentLoader`] 实现 [`remoteops_autopilot_core::ModelProvider`]。

mod executor;
mod model;

pub use executor::{RemoteOpsExecutor, RemoteOpsExecutorConfig};
pub use model::{
    AttachmentLoader, InMemoryAttachmentLoader, ModelPricing, NoopAttachmentLoader,
    RemoteOpsModelProvider, RemoteOpsModelProviderConfig,
};
