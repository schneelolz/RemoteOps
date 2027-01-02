//! 无头后台工单调度器：单工单 Single-Flight、独立急停抢占、乐观锁冲突收敛、启动恢复与等待超时巡检。

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use remoteops_autopilot_core::{
    AutopilotEngine, DEFAULT_SHORT_WAIT_THRESHOLD_MS, EmergencyStopOutcome, EngineError,
    MAX_TICKET_LIST_LIMIT, RemoteSessionStatus, Revision, StepOutcome, StoreError, TicketCatalog,
    TicketId, TicketListQuery, TicketRecord, TicketStateGroup, TicketStatus, TicketStatusFilter,
    TicketStore, WaitTimeoutOutcome,
};
use tokio::{
    sync::{Semaphore, broadcast, watch},
    task::JoinHandle,
};

const EMERGENCY_STOP_CONFLICT_RETRIES: usize = 5;
const TAKEOVER_CONFLICT_RETRIES: usize = 5;
const STARTUP_RECOVERY_CONFLICT_RETRIES: usize = 3;

/// 后台工单调度器配置。
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    /// 允许同时推进的最大并发工单数（默认 `4`，至少为 `1`）。
    pub max_concurrent_tickets: usize,
    /// 等待态短等保活阈值毫秒数（默认 [`DEFAULT_SHORT_WAIT_THRESHOLD_MS`] = 90 秒）。
    pub short_wait_threshold_ms: u64,
    /// 周期检查 `Waiting` 且持有 `Active` 远端会话超时的间隔（默认 5 秒）。
    pub wait_sweep_interval: Duration,
    /// 低频兜底扫描 `Running` 工单的间隔（默认 15 秒，防漏唤醒）。
    pub fallback_scan_interval: Duration,
    /// 单次唤醒 burst 内连续调用 `engine.step()` 的最大次数（默认 `32`，至少为 `1`）。
    pub max_steps_per_burst: usize,
    /// 工单变更广播通道容量（供 SSE 订阅唤醒，默认 `256`）。
    pub event_channel_capacity: usize,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            max_concurrent_tickets: 4,
            short_wait_threshold_ms: DEFAULT_SHORT_WAIT_THRESHOLD_MS,
            wait_sweep_interval: Duration::from_secs(5),
            fallback_scan_interval: Duration::from_secs(15),
            max_steps_per_burst: 32,
            event_channel_capacity: 256,
        }
    }
}

/// 推送给外层 SSE / 观察者的轻量工单变更通知（绝不含敏感信息）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketChangeNotice {
    /// 发生状态或事件变更的工单 ID。
    pub ticket_id: TicketId,
    /// 可选最新乐观锁版本号。
    pub revision: Option<Revision>,
}

/// 启动恢复执行摘要报告。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartupRecoveryReport {
    /// 启动时扫描到的未结案（`Running` / `Waiting`）工单总数。
    pub scanned_tickets: usize,
    /// 实际执行了动作或远端会话收敛的工单数。
    pub recovered_tickets: usize,
    /// 从遗留 `Executing` 收敛为 `Unknown` 的写动作总数。
    pub recovered_unknown_actions: usize,
    /// 从遗留 `Active`/`Releasing`/`Pairing` 恢复收敛的远端会话数。
    pub recovered_remote_sessions: usize,
    /// 恢复后自动重新投入调度的 `Running` 工单数。
    pub scheduled_running_tickets: usize,
}

// 仅用于纳秒级表项读写，绝不在持锁期间 .await。
struct TicketRuntimeEntry {
    // 当前是否已有唯一后台任务在驱动该工单。
    running: bool,
    // 驱动期间是否收到了新的唤醒信号，退出前须再核对一次避免丢唤醒。
    pending_wake: bool,
    // 独立急停取消通知发送端。
    cancel_tx: watch::Sender<bool>,
}

struct WorkerShared {
    engine: Arc<AutopilotEngine>,
    store: Arc<dyn TicketStore>,
    catalog: Arc<dyn TicketCatalog>,
    config: WorkerConfig,
    concurrency: Arc<Semaphore>,
    events_tx: broadcast::Sender<TicketChangeNotice>,
    shutdown_tx: watch::Sender<bool>,
    tickets: Mutex<HashMap<TicketId, TicketRuntimeEntry>>,
}

impl WorkerShared {
    fn lock_tickets(&self) -> std::sync::MutexGuard<'_, HashMap<TicketId, TicketRuntimeEntry>> {
        self.tickets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn notify_ticket_changed(&self, ticket_id: &TicketId, revision: Option<Revision>) {
        let _ = self.events_tx.send(TicketChangeNotice {
            ticket_id: ticket_id.clone(),
            revision,
        });
    }

    fn signal_cancel_if_running(&self, ticket_id: &TicketId) {
        let guard = self.lock_tickets();
        if let Some(entry) = guard.get(ticket_id) {
            let _ = entry.cancel_tx.send(true);
        }
    }

    fn wake_ticket(self: &Arc<Self>, ticket_id: TicketId) -> bool {
        if *self.shutdown_tx.borrow() {
            return false;
        }

        let cancel_rx = {
            let mut guard = self.lock_tickets();
            if let Some(entry) = guard.get_mut(&ticket_id)
                && entry.running
            {
                entry.pending_wake = true;
                return false;
            }
            let (cancel_tx, cancel_rx) = watch::channel(false);
            guard.insert(
                ticket_id.clone(),
                TicketRuntimeEntry {
                    running: true,
                    pending_wake: false,
                    cancel_tx,
                },
            );
            cancel_rx
        };

        let shared = Arc::clone(self);
        let shutdown_rx = self.shutdown_tx.subscribe();
        tokio::spawn(async move {
            drive_ticket_task(shared, ticket_id, cancel_rx, shutdown_rx).await;
        });
        true
    }
}

// RAII 清理守卫：即使后台任务被取消或异常退出，也能确保释放 Single-Flight 占位。
struct TicketFlightGuard {
    shared: Arc<WorkerShared>,
    ticket_id: TicketId,
    active: bool,
}

impl TicketFlightGuard {
    fn new(shared: Arc<WorkerShared>, ticket_id: TicketId) -> Self {
        Self {
            shared,
            ticket_id,
            active: true,
        }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for TicketFlightGuard {
    fn drop(&mut self) {
        if self.active {
            self.shared.lock_tickets().remove(&self.ticket_id);
        }
    }
}

/// 供 `autopilot/server` 或调用方持有的轻量并发安全调度句柄。
#[derive(Clone)]
pub struct WorkerHandle {
    shared: Arc<WorkerShared>,
}

impl std::fmt::Debug for WorkerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerHandle").finish_non_exhaustive()
    }
}

impl WorkerHandle {
    /// 立即唤醒指定工单（单工单 Single-Flight，若已在运行则记录待续唤醒，不重复启动并发任务）。
    pub fn wake_ticket(&self, ticket_id: TicketId) {
        let _ = self.shared.wake_ticket(ticket_id);
    }

    /// 订阅工单状态/事件变更广播（供 SSE 实时唤醒）。
    #[must_use]
    pub fn subscribe_events(&self) -> broadcast::Receiver<TicketChangeNotice> {
        self.shared.events_tx.subscribe()
    }

    /// 显式广播某工单已产生新持久化事件或状态变更（例如 `/confirm` 等不经 `step()` 的接口）。
    pub fn notify_ticket_changed(&self, ticket_id: &TicketId, revision: Option<Revision>) {
        self.shared.notify_ticket_changed(ticket_id, revision);
    }

    /// 返回当前正在后台运行的工单任务数量（供观测与测试核验）。
    #[must_use]
    pub fn active_ticket_count(&self) -> usize {
        self.shared
            .lock_tickets()
            .values()
            .filter(|entry| entry.running)
            .count()
    }

    /// 独立急停抢占路径：绝不排在耗时 `step()` 后面苦等。
    ///
    /// 1. 立即通过独立取消通道中断该工单正在进行的后台步骤循环；
    /// 2. 立即并发调用 `engine.emergency_stop`（遇并发乐观锁冲突自动重试确保落盘 `Closed(Aborted)`）；
    /// 3. 立即向 SSE 订阅者广播终态更新。
    ///
    /// # Errors
    ///
    /// 当工单不存在或底层存储持续失败时返回 [`EngineError`]。
    pub async fn emergency_stop(
        &self,
        ticket_id: &TicketId,
        reason: impl Into<String>,
    ) -> Result<EmergencyStopOutcome, EngineError> {
        let reason_text = reason.into();
        self.shared.signal_cancel_if_running(ticket_id);

        for attempt in 0..EMERGENCY_STOP_CONFLICT_RETRIES {
            match self
                .shared
                .engine
                .emergency_stop(ticket_id, reason_text.clone())
                .await
            {
                Ok(outcome) => {
                    self.shared
                        .notify_ticket_changed(ticket_id, Some(outcome.ticket.revision));
                    return Ok(outcome);
                }
                Err(EngineError::Store(StoreError::VersionConflict { .. }))
                    if attempt + 1 < EMERGENCY_STOP_CONFLICT_RETRIES =>
                {
                    tracing::debug!(
                        ticket_id = %ticket_id,
                        attempt = attempt + 1,
                        "急停提交遇到并发乐观锁冲突，立即重载重试以确保落盘 Aborted"
                    );
                    self.shared.signal_cancel_if_running(ticket_id);
                }
                Err(err) => return Err(err),
            }
        }

        let outcome = self
            .shared
            .engine
            .emergency_stop(ticket_id, reason_text)
            .await?;
        self.shared
            .notify_ticket_changed(ticket_id, Some(outcome.ticket.revision));
        Ok(outcome)
    }

    /// 独立人工接管抢占路径：绝不排在耗时 `step()` 后面苦等，且严禁释放远端会话。
    ///
    /// 1. 立即通过独立取消通道中断该工单正在进行的后台步骤循环；
    /// 2. 并发调用 `engine.request_human_takeover`（遇并发乐观锁冲突自动重载重试最多 5 次），
    ///    确保原子落盘 `Waiting(HumanTakeover)` 并将中断的 `Executing` 写动作收敛为 `Unknown`；
    /// 3. 严禁释放远端会话（区别于 [`Self::emergency_stop`]）；
    /// 4. 立即向 SSE 订阅者广播最新状态更新。
    ///
    /// # Errors
    ///
    /// 当工单不存在、已结案或底层存储持续失败时返回 [`EngineError`]。
    pub async fn takeover(
        &self,
        ticket_id: &TicketId,
        reason: impl Into<String>,
    ) -> Result<TicketRecord, EngineError> {
        let reason_text = reason.into();
        self.shared.signal_cancel_if_running(ticket_id);

        for attempt in 0..TAKEOVER_CONFLICT_RETRIES {
            match self
                .shared
                .engine
                .request_human_takeover(ticket_id, reason_text.clone())
                .await
            {
                Ok(ticket) => {
                    self.shared
                        .notify_ticket_changed(ticket_id, Some(ticket.revision));
                    return Ok(ticket);
                }
                Err(EngineError::Store(StoreError::VersionConflict { .. }))
                    if attempt + 1 < TAKEOVER_CONFLICT_RETRIES =>
                {
                    tracing::debug!(
                        ticket_id = %ticket_id,
                        attempt = attempt + 1,
                        "人工接管提交遇到并发乐观锁冲突，立即重载重试以确保落盘 HumanTakeover"
                    );
                    self.shared.signal_cancel_if_running(ticket_id);
                }
                Err(err) => return Err(err),
            }
        }

        let ticket = self
            .shared
            .engine
            .request_human_takeover(ticket_id, reason_text)
            .await?;
        self.shared
            .notify_ticket_changed(ticket_id, Some(ticket.revision));
        Ok(ticket)
    }

    /// 发出全局优雅关闭信号，停止后续调度与后台巡检循环。
    pub fn shutdown(&self) {
        let _ = self.shared.shutdown_tx.send(true);
    }
}

/// 后台巡检循环句柄，用于优雅关闭并等待后台协程退出。
pub struct WorkerJoinHandle {
    shutdown_tx: watch::Sender<bool>,
    loop_task: JoinHandle<()>,
}

impl WorkerJoinHandle {
    /// 触发关闭并等待后台巡检任务退出。
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.loop_task.await;
    }
}

/// 无头后台工单调度器主体。
pub struct AutopilotWorker {
    shared: Arc<WorkerShared>,
}

impl AutopilotWorker {
    /// 构造无头后台工单调度器（与 `autopilot/server` 共享同一个 `Arc<AutopilotEngine>`）。
    #[must_use]
    pub fn new(
        engine: Arc<AutopilotEngine>,
        store: Arc<dyn TicketStore>,
        catalog: Arc<dyn TicketCatalog>,
        mut config: WorkerConfig,
    ) -> Self {
        config.max_concurrent_tickets = config.max_concurrent_tickets.max(1);
        config.max_steps_per_burst = config.max_steps_per_burst.max(1);
        config.event_channel_capacity = config.event_channel_capacity.max(16);

        let concurrency = Arc::new(Semaphore::new(config.max_concurrent_tickets));
        let (events_tx, _) = broadcast::channel(config.event_channel_capacity);
        let (shutdown_tx, _) = watch::channel(false);

        Self {
            shared: Arc::new(WorkerShared {
                engine,
                store,
                catalog,
                config,
                concurrency,
                events_tx,
                shutdown_tx,
                tickets: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// 克隆获取轻量调度句柄 [`WorkerHandle`]。
    #[must_use]
    pub fn handle(&self) -> WorkerHandle {
        WorkerHandle {
            shared: Arc::clone(&self.shared),
        }
    }

    /// 执行进程启动恢复：
    /// 1. 分页扫描所有未结案工单（`Running` 与 `Waiting`）；
    /// 2. 逐个执行 `engine.recover_after_restart`（将遗留 `Executing` 收敛为 `Unknown`，
    ///    并将旧 `Active`/`Releasing`/`Pairing` 诚实收敛为 `Uncertain`/`None`）；
    /// 3. 将恢复后仍处于 `Running` 的工单投入后台调度。
    ///
    /// # Errors
    ///
    /// 当目录分页读取失败时返回 [`EngineError`]。
    pub async fn run_startup_recovery(&self) -> Result<StartupRecoveryReport, EngineError> {
        let filter =
            TicketStatusFilter::Groups(vec![TicketStateGroup::Running, TicketStateGroup::Waiting]);
        let ticket_ids = collect_ticket_ids_by_filter(self.shared.catalog.as_ref(), filter).await?;

        let mut report = StartupRecoveryReport {
            scanned_tickets: ticket_ids.len(),
            ..StartupRecoveryReport::default()
        };

        for ticket_id in ticket_ids {
            match self.recover_single_ticket_with_retry(&ticket_id).await {
                Ok(outcome) => {
                    let unknown_count = outcome.recovered_unknown_action_ids.len();
                    if unknown_count > 0 || outcome.remote_session_recovered {
                        report.recovered_tickets += 1;
                        report.recovered_unknown_actions += unknown_count;
                        if outcome.remote_session_recovered {
                            report.recovered_remote_sessions += 1;
                        }
                        self.shared
                            .notify_ticket_changed(&ticket_id, Some(outcome.revision));
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        ticket_id = %ticket_id,
                        error = %err,
                        "启动恢复单工单失败，跳过该工单以不阻断整体启动"
                    );
                    continue;
                }
            }

            if let Ok(Some(ticket)) = self.shared.store.load_ticket(&ticket_id).await
                && ticket.status == TicketStatus::Running
            {
                let _ = self.shared.wake_ticket(ticket_id);
                report.scheduled_running_tickets += 1;
            }
        }

        Ok(report)
    }

    async fn recover_single_ticket_with_retry(
        &self,
        ticket_id: &TicketId,
    ) -> Result<remoteops_autopilot_core::RestartRecoveryOutcome, EngineError> {
        for attempt in 0..STARTUP_RECOVERY_CONFLICT_RETRIES {
            match self.shared.engine.recover_after_restart(ticket_id).await {
                Ok(outcome) => return Ok(outcome),
                Err(EngineError::Store(StoreError::VersionConflict { .. }))
                    if attempt + 1 < STARTUP_RECOVERY_CONFLICT_RETRIES => {}
                Err(err) => return Err(err),
            }
        }
        self.shared.engine.recover_after_restart(ticket_id).await
    }

    /// 单次巡检处于 `Waiting` 且 `remote_session.status == Active` 的工单，评估长等待释放。
    ///
    /// 返回本次实际触发释放（`WaitTimeoutOutcome::Released`）的工单数量。
    ///
    /// # Errors
    ///
    /// 当目录分页读取失败时返回 [`EngineError`]。
    pub async fn sweep_wait_timeouts_once(&self) -> Result<usize, EngineError> {
        let tickets = collect_tickets_by_filter(
            self.shared.catalog.as_ref(),
            TicketStatusFilter::ActiveRemoteSession,
        )
        .await?;

        let mut released_count = 0usize;
        for ticket in tickets {
            if !matches!(ticket.status, TicketStatus::Waiting(_))
                || ticket.remote_session.status != RemoteSessionStatus::Active
            {
                continue;
            }

            match self
                .shared
                .engine
                .evaluate_wait_timeout(
                    &ticket.ticket_id,
                    self.shared.config.short_wait_threshold_ms,
                )
                .await
            {
                Ok(WaitTimeoutOutcome::Released { .. }) => {
                    released_count += 1;
                    let rev = self
                        .shared
                        .store
                        .load_ticket(&ticket.ticket_id)
                        .await
                        .ok()
                        .flatten()
                        .map(|t| t.revision);
                    self.shared.notify_ticket_changed(&ticket.ticket_id, rev);
                }
                Ok(_)
                | Err(
                    EngineError::Store(StoreError::VersionConflict { .. })
                    | EngineError::TicketNotFound(_),
                ) => {}
                Err(err) => {
                    tracing::warn!(
                        ticket_id = %ticket.ticket_id,
                        error = %err,
                        "等待超时巡检单工单失败"
                    );
                }
            }
        }

        Ok(released_count)
    }

    /// 单次低频兜底扫描所有 `Running` 工单并补发唤醒，避免极端场景漏唤醒。
    ///
    /// # Errors
    ///
    /// 当目录分页读取失败时返回 [`EngineError`]。
    pub async fn scan_running_tickets_once(&self) -> Result<usize, EngineError> {
        let running_ids =
            collect_ticket_ids_by_filter(self.shared.catalog.as_ref(), TicketStatusFilter::Running)
                .await?;

        let mut woken = 0usize;
        for ticket_id in running_ids {
            if self.shared.wake_ticket(ticket_id) {
                woken += 1;
            }
        }
        Ok(woken)
    }

    /// 启动后台等待超时巡检与低频兜底扫描循环。
    #[must_use]
    pub fn spawn(self) -> WorkerJoinHandle {
        let shutdown_tx = self.shared.shutdown_tx.clone();
        let mut shutdown_rx = self.shared.shutdown_tx.subscribe();
        let wait_interval = self
            .shared
            .config
            .wait_sweep_interval
            .max(Duration::from_millis(50));
        let fallback_interval = self
            .shared
            .config
            .fallback_scan_interval
            .max(Duration::from_millis(100));

        let loop_task = tokio::spawn(async move {
            let mut wait_ticker = tokio::time::interval(wait_interval);
            wait_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut fallback_ticker = tokio::time::interval(fallback_interval);
            fallback_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            // 跳过立即触发的首拍，由显式 wake / startup_recovery 驱动即时行为。
            wait_ticker.tick().await;
            fallback_ticker.tick().await;

            loop {
                tokio::select! {
                    biased;
                    () = wait_until_true(&mut shutdown_rx) => break,
                    _ = wait_ticker.tick() => {
                        if let Err(err) = self.sweep_wait_timeouts_once().await {
                            tracing::warn!(error = %err, "后台等待超时巡检异常");
                        }
                    }
                    _ = fallback_ticker.tick() => {
                        if let Err(err) = self.scan_running_tickets_once().await {
                            tracing::warn!(error = %err, "后台低频兜底扫描异常");
                        }
                    }
                }
            }
        });

        WorkerJoinHandle {
            shutdown_tx,
            loop_task,
        }
    }
}

async fn drive_ticket_task(
    shared: Arc<WorkerShared>,
    ticket_id: TicketId,
    mut cancel_rx: watch::Receiver<bool>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut guard = TicketFlightGuard::new(Arc::clone(&shared), ticket_id.clone());

    loop {
        if *cancel_rx.borrow() || *shutdown_rx.borrow() {
            break;
        }

        let permit = tokio::select! {
            biased;
            () = wait_until_true(&mut cancel_rx) => break,
            () = wait_until_true(&mut shutdown_rx) => break,
            acquired = Arc::clone(&shared.concurrency).acquire_owned() => {
                match acquired {
                    Ok(permit) => permit,
                    Err(_) => break,
                }
            }
        };

        let should_continue_after_burst =
            run_ticket_burst(&shared, &ticket_id, &mut cancel_rx, &mut shutdown_rx).await;
        drop(permit);

        if *cancel_rx.borrow() || *shutdown_rx.borrow() {
            break;
        }

        let continue_loop = {
            let mut map = shared.lock_tickets();
            if let Some(entry) = map.get_mut(&ticket_id) {
                if entry.pending_wake || should_continue_after_burst {
                    entry.pending_wake = false;
                    true
                } else {
                    map.remove(&ticket_id);
                    guard.disarm();
                    false
                }
            } else {
                guard.disarm();
                false
            }
        };

        if !continue_loop {
            break;
        }
        tokio::task::yield_now().await;
    }
}

async fn run_ticket_burst(
    shared: &WorkerShared,
    ticket_id: &TicketId,
    cancel_rx: &mut watch::Receiver<bool>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    let max_steps = shared.config.max_steps_per_burst;

    for _ in 0..max_steps {
        if *cancel_rx.borrow() || *shutdown_rx.borrow() {
            return false;
        }

        let step_outcome = {
            let step_fut = shared.engine.step(ticket_id);
            tokio::pin!(step_fut);
            tokio::select! {
                biased;
                () = wait_until_true(cancel_rx) => return false,
                () = wait_until_true(shutdown_rx) => return false,
                res = &mut step_fut => res,
            }
        };

        match step_outcome {
            Ok(
                StepOutcome::Progressed { revision, .. }
                | StepOutcome::RecoveredUnknownActions { revision, .. },
            ) => {
                shared.notify_ticket_changed(ticket_id, Some(revision));
            }
            Ok(StepOutcome::Waiting { revision, .. } | StepOutcome::Closed { revision, .. }) => {
                shared.notify_ticket_changed(ticket_id, Some(revision));
                return false;
            }
            Err(EngineError::Store(StoreError::VersionConflict { expected, actual })) => {
                tracing::debug!(
                    ticket_id = %ticket_id,
                    expected = expected.value(),
                    actual = actual.value(),
                    "后台推进遇到乐观锁版本冲突，重新加载持久化状态优雅收敛"
                );
                match shared.store.load_ticket(ticket_id).await {
                    Ok(Some(ticket)) => {
                        shared.notify_ticket_changed(ticket_id, Some(ticket.revision));
                        if ticket.status != TicketStatus::Running {
                            return false;
                        }
                    }
                    Ok(None) => return false,
                    Err(err) => {
                        tracing::warn!(
                            ticket_id = %ticket_id,
                            error = %err,
                            "乐观锁冲突后重载工单状态失败，暂停本轮推进"
                        );
                        return false;
                    }
                }
            }
            Err(err) => {
                tracing::warn!(
                    ticket_id = %ticket_id,
                    error = %err,
                    "后台推进工单返回错误，退出本轮调度"
                );
                shared.notify_ticket_changed(ticket_id, None);
                return false;
            }
        }
    }

    matches!(
        shared.store.load_ticket(ticket_id).await,
        Ok(Some(ticket)) if ticket.status == TicketStatus::Running
    )
}

async fn wait_until_true(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

async fn collect_ticket_ids_by_filter(
    catalog: &dyn TicketCatalog,
    filter: TicketStatusFilter,
) -> Result<Vec<TicketId>, EngineError> {
    let tickets = collect_tickets_by_filter(catalog, filter).await?;
    Ok(tickets.into_iter().map(|t| t.ticket_id).collect())
}

async fn collect_tickets_by_filter(
    catalog: &dyn TicketCatalog,
    filter: TicketStatusFilter,
) -> Result<Vec<remoteops_autopilot_core::TicketRecord>, EngineError> {
    let mut all = Vec::new();
    let mut cursor = None;

    loop {
        let page = catalog
            .list_tickets(TicketListQuery {
                status_filter: filter.clone(),
                limit: MAX_TICKET_LIST_LIMIT,
                cursor: cursor.clone(),
            })
            .await?;
        all.extend(page.items);
        if !page.has_more {
            break;
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }

    Ok(all)
}
