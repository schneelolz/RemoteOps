//! 注入式时钟抽象，避免核心编排层直接绑定真实系统时间或 `sleep`。

use chrono::{DateTime, Utc};

/// 核心编排引擎使用的 UTC 时钟抽象。
pub trait Clock: Send + Sync {
    /// 返回当前 UTC 时间。
    fn now(&self) -> DateTime<Utc>;
}

/// 默认系统时钟实现（委托 [`Utc::now`]）。
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}
