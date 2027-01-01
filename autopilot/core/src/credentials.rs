//! 不透明脱敏远端接入凭据及短暂重试生命周期。

use chrono::{DateTime, Utc};
use core::fmt;
use thiserror::Error;
use zeroize::{Zeroize, ZeroizeOnDrop};

/// 远端接入凭据允许的最大 UTF-8 字节长度。
pub const MAX_REMOTE_ACCESS_CODE_BYTES: usize = 256;

/// 远端接入凭据解析与基础边界校验错误。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AccessCodeError {
    /// 裁剪首尾空白后为空字符串。
    #[error("远端接入凭据不能为空")]
    Empty,
    /// 凭据包含换行符或其他控制字符。
    #[error("远端接入凭据不能包含换行符或控制字符")]
    ContainsControlCharacter,
    /// 凭据字节长度超过核心层安全上限。
    #[error("远端接入凭据长度（{len} 字节）超过上限（{max} 字节）")]
    TooLong {
        /// 实际字节长度。
        len: usize,
        /// 允许的最大字节长度。
        max: usize,
    },
}

/// 不透明脱敏的远端接入凭据。
///
/// 核心层不预设任何固定格式（同时兼容 9 位纯数字、9 位字母数字混合短码、
/// 36 位 UUID v4 长授权码以及第三方自定义凭据），精确格式由具体的
/// `RemoteExecutor` 适配器负责校验。
///
/// 为防止明文意外落盘、写入 Checkpoint 或输出到日志，本类型：
/// - 手写 `Debug` 固定输出 `RemoteAccessCode([REDACTED])`；
/// - 刻意不实现 `Display`、`Serialize` 与 `Clone`；
/// - 释放时通过 `zeroize` 擦除内存中的明文字节。
#[derive(PartialEq, Eq)]
pub struct RemoteAccessCode {
    // 凭据明文，释放或显式销毁时必须清零。
    secret: String,
}

impl RemoteAccessCode {
    /// 解析并校验远端接入凭据的基础边界条件。
    ///
    /// 仅执行与具体协议无关的安全边界校验：
    /// 1. 拒绝任意换行符（`\n`、`\r`）或控制字符；
    /// 2. 裁剪首尾普通空白后拒绝空串；
    /// 3. 限制最大字节长度不超过 [`MAX_REMOTE_ACCESS_CODE_BYTES`]。
    ///
    /// # Errors
    ///
    /// 当凭据为空、包含换行/控制字符或超过最大长度限制时返回 [`AccessCodeError`]。
    pub fn parse(raw: impl AsRef<str>) -> Result<Self, AccessCodeError> {
        let raw = raw.as_ref();
        if raw.chars().any(char::is_control) {
            return Err(AccessCodeError::ContainsControlCharacter);
        }

        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(AccessCodeError::Empty);
        }

        if trimmed.len() > MAX_REMOTE_ACCESS_CODE_BYTES {
            return Err(AccessCodeError::TooLong {
                len: trimmed.len(),
                max: MAX_REMOTE_ACCESS_CODE_BYTES,
            });
        }

        Ok(Self {
            secret: trimmed.to_owned(),
        })
    }

    /// 显式借用凭据明文供适配器执行配对或格式校验。
    ///
    /// 返回不可变引用而非消耗自身，允许适配器在短暂网络抖动导致配对失败时安全重试。
    #[must_use]
    pub fn expose_secret(&self) -> &str {
        &self.secret
    }

    /// 返回凭据 UTF-8 字节长度（不含明文内容）。
    #[must_use]
    pub fn len(&self) -> usize {
        self.secret.len()
    }

    /// 凭据是否为空（正常构造后恒为 `false`）。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.secret.is_empty()
    }

    /// 显式擦除并销毁凭据（在配对成功或超时放弃时调用）。
    pub fn dispose(mut self) {
        self.secret.zeroize();
    }
}

impl fmt::Debug for RemoteAccessCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RemoteAccessCode([REDACTED])")
    }
}

impl Drop for RemoteAccessCode {
    fn drop(&mut self) {
        self.secret.zeroize();
    }
}

impl ZeroizeOnDrop for RemoteAccessCode {}

/// 短暂凭据容器的生命周期状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessCodeLifecycle {
    /// 凭据仍有效，可在配对失败时有限重试。
    Active,
    /// 已配对成功并显式擦除凭据。
    Consumed,
    /// 已超过有效期并自动擦除凭据。
    Expired,
    /// 配对重试次数已耗尽并自动擦除凭据。
    Exhausted,
    /// 已被调用方主动放弃并显式擦除凭据。
    Disposed,
}

/// 短暂凭据借用或重试错误。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AccessCodeLifecycleError {
    /// 凭据已因配对成功或主动放弃而销毁。
    #[error("远端接入凭据已失效（当前状态：{state:?}）")]
    Unavailable {
        /// 当前生命周期状态。
        state: AccessCodeLifecycle,
    },
    /// 凭据已超过允许保留的有效期。
    #[error("远端接入凭据已于 {expires_at} 过期（当前时间：{now}）")]
    Expired {
        /// 凭据过期时间。
        expires_at: DateTime<Utc>,
        /// 当前时间。
        now: DateTime<Utc>,
    },
    /// 配对重试次数已耗尽。
    #[error("远端接入凭据配对尝试次数已达上限（{max_attempts} 次）")]
    RetryBudgetExhausted {
        /// 最大允许尝试次数。
        max_attempts: u32,
    },
}

/// 支持网络抖动重试并在配对成功或超时放弃后显式销毁的短暂凭据包装器。
pub struct EphemeralAccessCode {
    // 底层脱敏凭据；销毁或过期后立即置为 None 并触发 Drop 擦除。
    code: Option<RemoteAccessCode>,
    // 凭据最长允许留存截止时间。
    expires_at: DateTime<Utc>,
    // 已发起配对尝试次数。
    attempts: u32,
    // 允许的最大配对尝试次数（至少为 1）。
    max_attempts: u32,
    // 当前生命周期状态。
    state: AccessCodeLifecycle,
}

impl EphemeralAccessCode {
    /// 创建短暂凭据容器，允许最多 `max_attempts` 次配对尝试（传入 0 将钳制为 1）。
    #[must_use]
    pub fn new(code: RemoteAccessCode, expires_at: DateTime<Utc>, max_attempts: u32) -> Self {
        Self {
            code: Some(code),
            expires_at,
            attempts: 0,
            max_attempts: max_attempts.max(1),
            state: AccessCodeLifecycle::Active,
        }
    }

    /// 返回当前生命周期状态。
    #[must_use]
    pub const fn state(&self) -> AccessCodeLifecycle {
        self.state
    }

    /// 返回已经消耗的配对尝试次数。
    #[must_use]
    pub const fn attempts(&self) -> u32 {
        self.attempts
    }

    /// 返回最大允许配对尝试次数。
    #[must_use]
    pub const fn max_attempts(&self) -> u32 {
        self.max_attempts
    }

    /// 返回凭据过期时间。
    #[must_use]
    pub const fn expires_at(&self) -> DateTime<Utc> {
        self.expires_at
    }

    /// 借用凭据以执行一次配对尝试。
    ///
    /// 若凭据已过期，会立即擦除底层明文并将状态置为 [`AccessCodeLifecycle::Expired`]；
    /// 若重试次数已耗尽，会立即擦除底层明文并将状态置为 [`AccessCodeLifecycle::Exhausted`]；
    /// 若仍在有效期内且尚有重试额度，则递增尝试计数并返回不可变引用，
    /// 以便适配器在遇到瞬时网络错误时继续重试，直至配对成功或主动销毁。
    ///
    /// # Errors
    ///
    /// 当凭据不可用、已过期或重试次数耗尽时返回 [`AccessCodeLifecycleError`]。
    pub fn borrow_for_attempt(
        &mut self,
        now: DateTime<Utc>,
    ) -> Result<&RemoteAccessCode, AccessCodeLifecycleError> {
        if self.state != AccessCodeLifecycle::Active {
            return Err(AccessCodeLifecycleError::Unavailable { state: self.state });
        }

        if now >= self.expires_at {
            self.wipe_inner();
            self.state = AccessCodeLifecycle::Expired;
            return Err(AccessCodeLifecycleError::Expired {
                expires_at: self.expires_at,
                now,
            });
        }

        if self.attempts >= self.max_attempts {
            self.wipe_inner();
            self.state = AccessCodeLifecycle::Exhausted;
            return Err(AccessCodeLifecycleError::RetryBudgetExhausted {
                max_attempts: self.max_attempts,
            });
        }

        let Some(code) = self.code.as_ref() else {
            self.state = AccessCodeLifecycle::Disposed;
            return Err(AccessCodeLifecycleError::Unavailable { state: self.state });
        };

        self.attempts = self.attempts.saturating_add(1);
        Ok(code)
    }

    /// 标记配对已成功并立即擦除底层凭据。
    pub fn mark_paired_and_dispose(&mut self) {
        self.wipe_inner();
        self.state = AccessCodeLifecycle::Consumed;
    }

    /// 主动放弃配对（如超时或用户取消）并立即擦除底层凭据。
    pub fn dispose(&mut self) {
        self.wipe_inner();
        self.state = AccessCodeLifecycle::Disposed;
    }

    fn wipe_inner(&mut self) {
        if let Some(code) = self.code.take() {
            code.dispose();
        }
    }

    #[cfg(test)]
    pub(crate) const fn has_secret_in_memory(&self) -> bool {
        self.code.is_some()
    }
}

impl fmt::Debug for EphemeralAccessCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EphemeralAccessCode")
            .field("code", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .field("attempts", &self.attempts)
            .field("max_attempts", &self.max_attempts)
            .field("state", &self.state)
            .finish()
    }
}
