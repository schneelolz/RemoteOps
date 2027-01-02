//! `OutboxNotifier`（实现核心 [`Notifier`]）与单进程 `NotificationDispatcher` 后台投递器。
//!
//! 语义说明：
//! - 入队尽力而为（best-effort enqueue）+ 入队后 `SQLite` 持久化至少一次投递（at-least-once after enqueue）；
//! - 单进程模式：通过进程内 `Mutex` 认领互斥锁避免同进程双 tick 并发重复发同一条记录；
//!   **暂不支持多进程并发抢同一份 `SQLite` Outbox，且不宣称 exactly-once**；
//! - 任何入队或投递失败绝不阻塞、回滚或污染核心工单状态机。

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use chrono::Duration as ChronoDuration;
use remoteops_autopilot_core::{Clock, NotificationError, NotificationEvent, Notifier, StoreError};
use remoteops_autopilot_sqlite::{
    NewNotificationOutboxEntry, NotificationOutboxEntry, SqliteTicketStore,
};
use tokio::{
    sync::{Mutex, Notify, Semaphore, watch},
    task::{JoinHandle, JoinSet},
};

use crate::{DeliveryFailure, NotificationRegistry, OutboxDelivery};

/// 默认单次调度轮询间隔（毫秒）。
pub const DEFAULT_POLL_INTERVAL_MS: u64 = 2_000;

/// 轮询间隔下限（毫秒）。
pub const MIN_POLL_INTERVAL_MS: u64 = 100;

/// 轮询间隔上限（毫秒）。
pub const MAX_POLL_INTERVAL_MS: u64 = 60_000;

/// 默认最大投递尝试次数（耗尽后转入 `dead_letter`）。
pub const DEFAULT_MAX_ATTEMPTS: u32 = 5;

/// 最大投递尝试次数下限。
pub const MIN_MAX_ATTEMPTS: u32 = 1;

/// 最大投递尝试次数上限。
pub const MAX_MAX_ATTEMPTS: u32 = 10;

/// 默认并发出站请求数上限。
pub const DEFAULT_MAX_IN_FLIGHT: usize = 4;

/// 并发出站请求数下限。
pub const MIN_MAX_IN_FLIGHT: usize = 1;

/// 并发出站请求数上限。
pub const MAX_MAX_IN_FLIGHT: usize = 16;

/// 默认单次 tick 拉取到期批次上限。
pub const DEFAULT_BATCH_SIZE: usize = 20;

/// 默认指数退避秒数序列（`5s / 15s / 45s / 120s / 300s`）。
pub const DEFAULT_RETRY_BACKOFF_SECS: [u64; 5] = [5, 15, 45, 120, 300];

/// 基于 `SQLite` `notification_outbox` 的 best-effort 入队通知器。
pub struct OutboxNotifier {
    sqlite: Arc<SqliteTicketStore>,
    registry: Arc<NotificationRegistry>,
    clock: Arc<dyn Clock>,
    wake_notify: Arc<Notify>,
}

impl std::fmt::Debug for OutboxNotifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutboxNotifier")
            .field("channel_count", &self.registry.len())
            .finish_non_exhaustive()
    }
}

impl OutboxNotifier {
    /// 构造新的 `OutboxNotifier`；同时返回可用于驱动后台 [`NotificationDispatcher`] 即时唤醒的 `Arc<Notify>`。
    #[must_use]
    pub fn new(
        sqlite: Arc<SqliteTicketStore>,
        registry: Arc<NotificationRegistry>,
        clock: Arc<dyn Clock>,
    ) -> (Self, Arc<Notify>) {
        let wake_notify = Arc::new(Notify::new());
        let notifier = Self {
            sqlite,
            registry,
            clock,
            wake_notify: Arc::clone(&wake_notify),
        };
        (notifier, wake_notify)
    }

    /// 返回共享的后台唤醒信号。
    #[must_use]
    pub fn wake_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.wake_notify)
    }
}

#[async_trait]
impl Notifier for OutboxNotifier {
    async fn notify(&self, event: &NotificationEvent) -> Result<(), NotificationError> {
        let sqlite = Arc::clone(&self.sqlite);
        let registry = Arc::clone(&self.registry);
        let event_owned = event.clone();
        let now = self.clock.now();

        let enqueued = tokio::task::spawn_blocking(move || -> Result<usize, String> {
            let policy = sqlite
                .get_ticket_notification_policy(&event_owned.ticket_id)
                .map_err(|err| format!("read_policy_failed: {err}"))?;

            let target_channels: Vec<String> = if let Some(p) = policy {
                if p.muted || p.channels.is_empty() {
                    return Ok(0);
                }
                p.channels
            } else {
                let defaults = registry.default_enabled_channel_ids();
                if defaults.is_empty() {
                    return Ok(0);
                }
                defaults
            };

            let enabled_targets: Vec<String> = target_channels
                .into_iter()
                .filter(|ch| registry.get_enabled_sender(ch).is_some())
                .collect();
            if enabled_targets.is_empty() {
                return Ok(0);
            }

            let payload_json = serde_json::to_string(&event_owned)
                .map_err(|_| "serialize_event_failed".to_owned())?;

            let mut count = 0_usize;
            for channel in enabled_targets {
                let entry = NewNotificationOutboxEntry {
                    delivery_id: None,
                    ticket_id: event_owned.ticket_id.clone(),
                    run_id: event_owned.run_id.clone(),
                    severity: event_owned.severity,
                    channel,
                    payload_json: payload_json.clone(),
                    next_attempt_at: now,
                    created_at: now,
                };
                sqlite
                    .enqueue_notification(&entry)
                    .map_err(|err| format!("enqueue_outbox_failed: {err}"))?;
                count += 1;
            }
            Ok(count)
        })
        .await
        .map_err(|_| NotificationError::DeliveryFailed("outbox_enqueue_task_panicked".to_owned()))?
        .map_err(|raw_err| {
            let safe = self.registry.redactor().redact_error(&raw_err);
            tracing::warn!(ticket_id = %event.ticket_id, error = %safe, "通知写入 Outbox 失败（不影响工单主流程）");
            NotificationError::DeliveryFailed(safe)
        })?;

        if enqueued > 0 {
            self.wake_notify.notify_one();
        }
        Ok(())
    }
}

/// 单进程 `NotificationDispatcher` 运行参数配置。
#[derive(Debug, Clone)]
pub struct DispatcherConfig {
    /// 后台兜底轮询间隔（钳制在 `100ms..=60s`）。
    pub poll_interval: Duration,
    /// 每次 tick 最多认领的到期通知条数。
    pub batch_size: usize,
    /// 单条通知最大尝试次数（含首次，钳制在 `1..=10`）。
    pub max_attempts: u32,
    /// 并发出站投递上限（钳制在 `1..=16`）。
    pub max_in_flight: usize,
    /// 指数退避秒数序列（用于第 1 次失败、第 2 次失败……）。
    pub retry_backoff_secs: Vec<u64>,
}

impl Default for DispatcherConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(DEFAULT_POLL_INTERVAL_MS),
            batch_size: DEFAULT_BATCH_SIZE,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            max_in_flight: DEFAULT_MAX_IN_FLIGHT,
            retry_backoff_secs: DEFAULT_RETRY_BACKOFF_SECS.to_vec(),
        }
    }
}

impl DispatcherConfig {
    /// 规范化全部参数护栏，避免配置传入 0 或超大值。
    #[must_use]
    pub fn normalized(mut self) -> Self {
        let poll_ms = u64::try_from(self.poll_interval.as_millis())
            .unwrap_or(MAX_POLL_INTERVAL_MS)
            .clamp(MIN_POLL_INTERVAL_MS, MAX_POLL_INTERVAL_MS);
        self.poll_interval = Duration::from_millis(poll_ms);
        self.batch_size = self.batch_size.clamp(1, 100);
        self.max_attempts = self.max_attempts.clamp(MIN_MAX_ATTEMPTS, MAX_MAX_ATTEMPTS);
        self.max_in_flight = self
            .max_in_flight
            .clamp(MIN_MAX_IN_FLIGHT, MAX_MAX_IN_FLIGHT);
        if self.retry_backoff_secs.is_empty() {
            self.retry_backoff_secs = DEFAULT_RETRY_BACKOFF_SECS.to_vec();
        }
        self
    }

    fn backoff_for_attempt(&self, attempt_count_after_failure: u32) -> ChronoDuration {
        let idx = usize::try_from(attempt_count_after_failure.saturating_sub(1)).unwrap_or(0);
        let secs = self
            .retry_backoff_secs
            .get(idx)
            .or_else(|| self.retry_backoff_secs.last())
            .copied()
            .unwrap_or(300);
        ChronoDuration::seconds(i64::try_from(secs).unwrap_or(300))
    }
}

/// 单次 `NotificationDispatcher::run_once` 执行统计摘要。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DispatcherTickReport {
    /// 本轮拉取并认领的到期记录数。
    pub claimed: usize,
    /// 本轮成功送达数。
    pub sent: usize,
    /// 本轮临时失败转入退避重试数。
    pub retried: usize,
    /// 本轮转入死信数。
    pub dead_lettered: usize,
}

enum DeliveryOutcome {
    Sent,
    Retried,
    DeadLettered,
}

/// 单进程 `SQLite` Outbox 通知调度投递器。
///
/// 通过进程内 `claim_lock` 串行化批处理认领，防止同进程多个 tick 并发重复发同一条记录；
/// 单批内受 `Semaphore(max_in_flight)` 限制并发投递，所有投递状态写回完成后才释放认领锁。
pub struct NotificationDispatcher {
    sqlite: Arc<SqliteTicketStore>,
    registry: Arc<NotificationRegistry>,
    clock: Arc<dyn Clock>,
    wake_notify: Arc<Notify>,
    config: DispatcherConfig,
    claim_lock: Mutex<()>,
}

impl std::fmt::Debug for NotificationDispatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotificationDispatcher")
            .field("config", &self.config)
            .field("channel_count", &self.registry.len())
            .finish_non_exhaustive()
    }
}

impl NotificationDispatcher {
    /// 构造新的单进程 `NotificationDispatcher`。
    #[must_use]
    pub fn new(
        sqlite: Arc<SqliteTicketStore>,
        registry: Arc<NotificationRegistry>,
        clock: Arc<dyn Clock>,
        wake_notify: Arc<Notify>,
        config: DispatcherConfig,
    ) -> Self {
        Self {
            sqlite,
            registry,
            clock,
            wake_notify,
            config: config.normalized(),
            claim_lock: Mutex::new(()),
        }
    }

    /// 确定性执行单轮到期扫描与投递（供离线测试精准驱动，也供后台循环复用）。
    ///
    /// # Errors
    ///
    /// 当读取 `SQLite` 到期批次失败时返回 [`StoreError`]。
    pub async fn run_once(&self) -> Result<DispatcherTickReport, StoreError> {
        let _claim_guard = self.claim_lock.lock().await;
        let now = self.clock.now();
        let batch_size = self.config.batch_size;
        let sqlite = Arc::clone(&self.sqlite);

        let due_entries =
            tokio::task::spawn_blocking(move || sqlite.list_due_notifications(now, batch_size))
                .await
                .map_err(|_| StoreError::Backend("outbox_list_due_task_panicked".to_owned()))??;

        let mut report = DispatcherTickReport {
            claimed: due_entries.len(),
            ..DispatcherTickReport::default()
        };
        if due_entries.is_empty() {
            return Ok(report);
        }

        let semaphore = Arc::new(Semaphore::new(self.config.max_in_flight));
        let mut join_set = JoinSet::new();

        for entry in due_entries {
            let sem = Arc::clone(&semaphore);
            let sqlite = Arc::clone(&self.sqlite);
            let registry = Arc::clone(&self.registry);
            let clock = Arc::clone(&self.clock);
            let config = self.config.clone();

            join_set.spawn(async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    return DeliveryOutcome::Retried;
                };
                deliver_single_entry(sqlite, registry, clock, config, entry).await
            });
        }

        while let Some(joined) = join_set.join_next().await {
            if let Ok(outcome) = joined {
                match outcome {
                    DeliveryOutcome::Sent => report.sent += 1,
                    DeliveryOutcome::Retried => report.retried += 1,
                    DeliveryOutcome::DeadLettered => report.dead_lettered += 1,
                }
            }
        }

        Ok(report)
    }

    /// 启动后台轮询与即时唤醒任务，返回可用于优雅退出的 [`DispatcherRuntime`]。
    #[must_use]
    pub fn spawn(self) -> DispatcherRuntime {
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let dispatcher = Arc::new(self);
        let poll_interval = dispatcher.config.poll_interval;
        let wake = Arc::clone(&dispatcher.wake_notify);

        let task = tokio::spawn(async move {
            let mut interval = tokio::time::interval(poll_interval);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    () = wake.notified() => {
                        run_tick_logged(&dispatcher).await;
                    }
                    _ = interval.tick() => {
                        run_tick_logged(&dispatcher).await;
                    }
                }
            }
        });

        DispatcherRuntime { shutdown_tx, task }
    }
}

async fn run_tick_logged(dispatcher: &NotificationDispatcher) {
    if let Err(err) = dispatcher.run_once().await {
        let safe = dispatcher
            .registry
            .redactor()
            .redact_error(&err.to_string());
        tracing::warn!(error = %safe, "NotificationDispatcher 单轮投递扫描失败");
    }
}

async fn deliver_single_entry(
    sqlite: Arc<SqliteTicketStore>,
    registry: Arc<NotificationRegistry>,
    clock: Arc<dyn Clock>,
    config: DispatcherConfig,
    entry: NotificationOutboxEntry,
) -> DeliveryOutcome {
    let delivery_result = execute_delivery(&registry, &entry).await;
    let done_at = clock.now();
    let outbox_id = entry.outbox_id;

    match delivery_result {
        Ok(()) => {
            let _ = tokio::task::spawn_blocking(move || {
                sqlite.mark_notification_sent(outbox_id, done_at)
            })
            .await;
            DeliveryOutcome::Sent
        }
        Err(DeliveryFailure::Permanent(reason)) => {
            let safe_error = registry.redactor().redact_error(&reason);
            tracing::warn!(
                outbox_id,
                channel = %entry.channel,
                error = %safe_error,
                "外部通知确定性失败，已转入 dead_letter"
            );
            let _ = tokio::task::spawn_blocking(move || {
                sqlite.mark_notification_dead_letter(outbox_id, &safe_error, done_at)
            })
            .await;
            DeliveryOutcome::DeadLettered
        }
        Err(DeliveryFailure::Transient(reason)) => {
            let safe_error = registry.redactor().redact_error(&reason);
            let next_attempt_count = entry.attempt_count.saturating_add(1);
            if next_attempt_count >= config.max_attempts {
                tracing::warn!(
                    outbox_id,
                    channel = %entry.channel,
                    attempts = next_attempt_count,
                    error = %safe_error,
                    "外部通知重试耗尽，已转入 dead_letter"
                );
                let _ = tokio::task::spawn_blocking(move || {
                    sqlite.mark_notification_dead_letter(outbox_id, &safe_error, done_at)
                })
                .await;
                DeliveryOutcome::DeadLettered
            } else {
                let backoff = config.backoff_for_attempt(next_attempt_count);
                let next_at = done_at + backoff;
                tracing::info!(
                    outbox_id,
                    channel = %entry.channel,
                    attempts = next_attempt_count,
                    error = %safe_error,
                    "外部通知临时失败，等待指数退避重试"
                );
                let _ = tokio::task::spawn_blocking(move || {
                    sqlite.mark_notification_retry(outbox_id, next_at, &safe_error, done_at)
                })
                .await;
                DeliveryOutcome::Retried
            }
        }
    }
}

async fn execute_delivery(
    registry: &NotificationRegistry,
    entry: &NotificationOutboxEntry,
) -> Result<(), DeliveryFailure> {
    let Some(sender) = registry.get_enabled_sender(&entry.channel) else {
        return Err(DeliveryFailure::Permanent(
            "channel_removed_or_disabled".to_owned(),
        ));
    };

    let event: NotificationEvent = serde_json::from_str(&entry.payload_json)
        .map_err(|_| DeliveryFailure::Permanent("corrupt_outbox_payload".to_owned()))?;

    let delivery = OutboxDelivery {
        outbox_id: entry.outbox_id,
        delivery_id: entry.delivery_id.clone(),
        channel: entry.channel.clone(),
        attempt_number: entry.attempt_count.saturating_add(1),
        event,
    };
    sender.send(&delivery).await
}

/// 后台运行中的 [`NotificationDispatcher`] 生命周期句柄（支持优雅关闭）。
pub struct DispatcherRuntime {
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl std::fmt::Debug for DispatcherRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DispatcherRuntime").finish_non_exhaustive()
    }
}

impl DispatcherRuntime {
    /// 通知后台投递循环停止并等待当前进行中的批处理安全结束。
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = self.task.await;
    }
}
