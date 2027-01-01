//! 基于 `tokio::task::spawn_blocking` 的不阻塞 `SQLite` 存储适配器。

use std::{
    future::Future,
    pin::pin,
    sync::Arc,
    task::{Context, Poll, Waker},
};

use async_trait::async_trait;
use remoteops_autopilot_core::{
    ActionRecord, ApprovalId, ApprovalRecord, Checkpoint, CommitStepRequest, CommitStepResult,
    EventSeq, IdempotencyKey, RemoteSessionRecord, StoreError, TicketCatalog, TicketEvent,
    TicketId, TicketListPage, TicketListQuery, TicketRecord, TicketStore,
};
use remoteops_autopilot_sqlite::SqliteTicketStore;

/// 将同步 [`SqliteTicketStore`] 包装为不阻塞 Tokio 异步工作线程的 [`TicketStore`] + [`TicketCatalog`]。
///
/// 每次存储访问都在独立的 `spawn_blocking` 线程上执行，且自身不持有任何互斥锁，
/// 杜绝持锁跨 `.await` 与异步线程池饿死问题。
#[derive(Clone, Debug)]
pub struct BlockingTicketStoreAdapter {
    // 底层同步 SQLite WAL 持久化存储。
    inner: Arc<SqliteTicketStore>,
}

impl BlockingTicketStoreAdapter {
    /// 包装一个已打开的 [`SqliteTicketStore`]。
    #[must_use]
    pub const fn new(inner: Arc<SqliteTicketStore>) -> Self {
        Self { inner }
    }

    /// 获取底层 [`SqliteTicketStore`] 的共享引用。
    #[must_use]
    pub const fn inner(&self) -> &Arc<SqliteTicketStore> {
        &self.inner
    }

    async fn run_blocking<T, F, Fut>(&self, op: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(Arc<SqliteTicketStore>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, StoreError>> + Send,
    {
        let store = Arc::clone(&self.inner);
        let handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || poll_sync_or_block(&handle, op(store)))
            .await
            .map_err(|err| StoreError::Backend(format!("SQLite 阻塞存储任务异常终止：{err}")))?
    }
}

fn poll_sync_or_block<F: Future>(handle: &tokio::runtime::Handle, fut: F) -> F::Output {
    let mut pinned = pin!(fut);
    let mut cx = Context::from_waker(Waker::noop());
    match pinned.as_mut().poll(&mut cx) {
        Poll::Ready(output) => output,
        Poll::Pending => handle.block_on(pinned),
    }
}

#[async_trait]
impl TicketStore for BlockingTicketStoreAdapter {
    async fn create_ticket(
        &self,
        ticket: TicketRecord,
        initial_checkpoint: Checkpoint,
    ) -> Result<(), StoreError> {
        self.run_blocking(move |store| async move {
            store.create_ticket(ticket, initial_checkpoint).await
        })
        .await
    }

    async fn load_ticket(&self, ticket_id: &TicketId) -> Result<Option<TicketRecord>, StoreError> {
        let tid = ticket_id.clone();
        self.run_blocking(move |store| async move { store.load_ticket(&tid).await })
            .await
    }

    async fn load_checkpoint(
        &self,
        ticket_id: &TicketId,
    ) -> Result<Option<Checkpoint>, StoreError> {
        let tid = ticket_id.clone();
        self.run_blocking(move |store| async move { store.load_checkpoint(&tid).await })
            .await
    }

    async fn list_events(
        &self,
        ticket_id: &TicketId,
        after_seq: Option<EventSeq>,
        limit: usize,
    ) -> Result<Vec<TicketEvent>, StoreError> {
        let tid = ticket_id.clone();
        self.run_blocking(
            move |store| async move { store.list_events(&tid, after_seq, limit).await },
        )
        .await
    }

    async fn list_actions(&self, ticket_id: &TicketId) -> Result<Vec<ActionRecord>, StoreError> {
        let tid = ticket_id.clone();
        self.run_blocking(move |store| async move { store.list_actions(&tid).await })
            .await
    }

    async fn load_approval(
        &self,
        approval_id: &ApprovalId,
    ) -> Result<Option<ApprovalRecord>, StoreError> {
        let aid = approval_id.clone();
        self.run_blocking(move |store| async move { store.load_approval(&aid).await })
            .await
    }

    async fn load_remote_session(
        &self,
        ticket_id: &TicketId,
    ) -> Result<Option<RemoteSessionRecord>, StoreError> {
        let tid = ticket_id.clone();
        self.run_blocking(move |store| async move { store.load_remote_session(&tid).await })
            .await
    }

    async fn commit_step(
        &self,
        request: CommitStepRequest,
    ) -> Result<CommitStepResult, StoreError> {
        self.run_blocking(move |store| async move { store.commit_step(request).await })
            .await
    }

    async fn lookup_commit(
        &self,
        ticket_id: &TicketId,
        idempotency_key: &IdempotencyKey,
    ) -> Result<Option<CommitStepResult>, StoreError> {
        let tid = ticket_id.clone();
        let key = idempotency_key.clone();
        self.run_blocking(move |store| async move { store.lookup_commit(&tid, &key).await })
            .await
    }
}

#[async_trait]
impl TicketCatalog for BlockingTicketStoreAdapter {
    async fn list_tickets(&self, query: TicketListQuery) -> Result<TicketListPage, StoreError> {
        self.run_blocking(move |store| async move { store.list_tickets(query).await })
            .await
    }
}
