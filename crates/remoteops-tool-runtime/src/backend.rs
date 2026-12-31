//! 协议无关的后端执行抽象，隔离具体 Relay 连接实现并支持离线单元测试。

use async_trait::async_trait;
use remoteops_application::{ApplicationError, OperationResult, RelayClient};
use remoteops_domain::{
    ConnectionDescriptor, EventSource, RemoteOperation, SessionId, TargetContext,
};
use remoteops_protocol::SessionControlState;

/// 高层工具运行时依赖的最小后端能力接口。
#[async_trait]
pub trait ToolBackend: Send + Sync {
    /// 获取当前所有已配对连接快照。
    async fn list_connections(&self) -> Vec<ConnectionDescriptor>;

    /// 向 Relay 查询指定会话的权威控制状态。
    async fn query_control_state(
        &self,
        session_id: SessionId,
    ) -> Result<SessionControlState, ApplicationError>;

    /// 通过专用只读操作刷新指定在线会话的目标运行上下文。
    async fn refresh_target_context(
        &self,
        session_id: SessionId,
    ) -> Result<TargetContext, ApplicationError>;

    /// 在指定会话上执行一条远程只读/普通操作。
    async fn execute_operation(
        &self,
        session_id: SessionId,
        source: EventSource,
        operation: RemoteOperation,
    ) -> Result<OperationResult, ApplicationError>;
}

#[async_trait]
impl ToolBackend for RelayClient {
    async fn list_connections(&self) -> Vec<ConnectionDescriptor> {
        Self::list_connections(self).await
    }

    async fn query_control_state(
        &self,
        session_id: SessionId,
    ) -> Result<SessionControlState, ApplicationError> {
        Self::query_control_state(self, session_id).await
    }

    async fn refresh_target_context(
        &self,
        session_id: SessionId,
    ) -> Result<TargetContext, ApplicationError> {
        Self::refresh_target_context(self, session_id).await
    }

    async fn execute_operation(
        &self,
        session_id: SessionId,
        source: EventSource,
        operation: RemoteOperation,
    ) -> Result<OperationResult, ApplicationError> {
        Self::execute(
            self,
            &session_id.to_string(),
            source,
            operation,
            None,
            None,
            None,
        )
        .await
    }
}

#[async_trait]
impl<T: ToolBackend + ?Sized> ToolBackend for &T {
    async fn list_connections(&self) -> Vec<ConnectionDescriptor> {
        (**self).list_connections().await
    }

    async fn query_control_state(
        &self,
        session_id: SessionId,
    ) -> Result<SessionControlState, ApplicationError> {
        (**self).query_control_state(session_id).await
    }

    async fn refresh_target_context(
        &self,
        session_id: SessionId,
    ) -> Result<TargetContext, ApplicationError> {
        (**self).refresh_target_context(session_id).await
    }

    async fn execute_operation(
        &self,
        session_id: SessionId,
        source: EventSource,
        operation: RemoteOperation,
    ) -> Result<OperationResult, ApplicationError> {
        (**self)
            .execute_operation(session_id, source, operation)
            .await
    }
}
