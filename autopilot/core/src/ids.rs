//! 强类型标识与单调序号定义。

use core::fmt;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

/// 标识构造或校验失败错误。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum IdError {
    /// 标识不能为空或仅包含空白字符。
    #[error("标识不能为空或仅包含空白字符")]
    Empty,
    /// 标识包含非法控制字符。
    #[error("标识不能包含换行或控制字符")]
    InvalidCharacters,
}

/// 单调序号递增溢出错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("单调序号递增发生溢出")]
pub struct SequenceOverflowError;

fn validate_non_empty_id(raw: &str) -> Result<String, IdError> {
    if raw.chars().any(char::is_control) {
        return Err(IdError::InvalidCharacters);
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(IdError::Empty);
    }
    Ok(trimmed.to_owned())
}

macro_rules! define_string_id {
    (
        $(#[$meta:meta])*
        $name:ident
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            /// 从字符串构造强类型标识，裁剪首尾空白并拒绝空值与控制字符。
            ///
            /// # Errors
            ///
            /// 当输入为空、仅包含空白或包含控制字符时返回 [`IdError`]。
            pub fn new(value: impl AsRef<str>) -> Result<Self, IdError> {
                validate_non_empty_id(value.as_ref()).map(Self)
            }

            /// 生成基于随机 UUID v4 的新标识。
            #[must_use]
            pub fn generate() -> Self {
                Self(Uuid::new_v4().to_string())
            }

            /// 以字符串切片形式返回标识值。
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                self.as_str()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = IdError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }

        impl core::str::FromStr for $name {
            type Err = IdError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::new(value)
            }
        }

        impl TryFrom<&str> for $name {
            type Error = IdError;

            fn try_from(value: &str) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }
    };
}

define_string_id!(
    /// 工单唯一标识。
    TicketId
);

define_string_id!(
    /// 单次执行轮次（Run）唯一标识。
    RunId
);

define_string_id!(
    /// 单个远端或诊断动作的唯一标识。
    ActionId
);

define_string_id!(
    /// 一次性审批记录唯一标识。
    ApprovalId
);

define_string_id!(
    /// 背景知识来源唯一标识。
    ContextSourceId
);

define_string_id!(
    /// 模型配置档案唯一标识。
    ModelProfileId
);

define_string_id!(
    /// 幂等提交或动作执行幂等键。
    IdempotencyKey
);

define_string_id!(
    /// 远端会话唯一标识。
    SessionId
);

define_string_id!(
    /// 远端目标设备唯一标识。
    DeviceId
);

/// 工单乐观锁版本号。
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Revision(u64);

impl Revision {
    /// 初始版本号（0）。
    pub const INITIAL: Self = Self(0);

    /// 从原始 `u64` 构造版本号。
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// 返回底层数值。
    #[must_use]
    pub const fn value(self) -> u64 {
        self.0
    }

    /// 递增并返回下一版本号。
    ///
    /// # Errors
    ///
    /// 当版本号已达 `u64::MAX` 时返回 [`SequenceOverflowError`]。
    pub const fn next(self) -> Result<Self, SequenceOverflowError> {
        match self.0.checked_add(1) {
            Some(next) => Ok(Self(next)),
            None => Err(SequenceOverflowError),
        }
    }
}

impl fmt::Display for Revision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// 工单事件单调递增序号。
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct EventSeq(u64);

impl EventSeq {
    /// 尚无事件时的起始序号（0）。
    pub const ZERO: Self = Self(0);

    /// 从原始 `u64` 构造事件序号。
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// 返回底层数值。
    #[must_use]
    pub const fn value(self) -> u64 {
        self.0
    }

    /// 递增并返回下一事件序号。
    ///
    /// # Errors
    ///
    /// 当事件序号已达 `u64::MAX` 时返回 [`SequenceOverflowError`]。
    pub const fn next(self) -> Result<Self, SequenceOverflowError> {
        match self.0.checked_add(1) {
            Some(next) => Ok(Self(next)),
            None => Err(SequenceOverflowError),
        }
    }
}

impl fmt::Display for EventSeq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// 远端会话代际号，用于拦截跨会话重连后的旧审批或旧动作误执行。
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct SessionGeneration(u64);

impl SessionGeneration {
    /// 初始未配对代际（0）。
    pub const ZERO: Self = Self(0);

    /// 从原始 `u64` 构造会话代际号。
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// 返回底层数值。
    #[must_use]
    pub const fn value(self) -> u64 {
        self.0
    }

    /// 递增并返回下一代际号。
    ///
    /// # Errors
    ///
    /// 当代际号已达 `u64::MAX` 时返回 [`SequenceOverflowError`]。
    pub const fn next(self) -> Result<Self, SequenceOverflowError> {
        match self.0.checked_add(1) {
            Some(next) => Ok(Self(next)),
            None => Err(SequenceOverflowError),
        }
    }
}

impl fmt::Display for SessionGeneration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}
