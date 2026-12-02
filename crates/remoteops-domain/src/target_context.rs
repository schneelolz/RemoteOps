//! 按目标会话传递的产品说明和运行事实；这些信息不授予任何执行权限。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// 可跨端展示的桌面结束原因，不承载系统路径、标识或原始错误文本。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopCloseReason {
    /// 现场人员主动结束。
    StoppedLocally,
    /// 现场 Windows 会话无法继续共享。
    SessionUnavailable,
    /// 现场系统未确认会话已解锁。
    SessionLocked,
    /// Windows 远程桌面连接已断。
    RdpDisconnected,
    /// 现场显示器布局发生变化。
    DisplayChanged,
    /// 无法确认现场共享提示窗口。
    PanelUnavailable,
    /// 无法从有效的主显示器采集图像。
    CaptureFailed,
    /// H.264 编码失败。
    EncoderFailed,
    /// 桌面媒体通道中断。
    MediaDisconnected,
    /// 首次请求未获得有效桌面绑定。
    OpenDenied,
    /// 新版对端返回了无法识别的原因。
    #[serde(other)]
    Unknown,
}

impl DesktopCloseReason {
    /// 返回用于日志与工程师界面的固定说明。
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::StoppedLocally => "现场人员已结束共享",
            Self::SessionUnavailable => "现场 Windows 会话无法共享，请确认桌面已登录并解锁",
            Self::SessionLocked => "现场 Windows 会话未确认已解锁，请解锁后重新打开",
            Self::RdpDisconnected => "现场 RDP 会话已断开，请恢复该会话后重新打开",
            Self::DisplayChanged => "现场显示器布局已变更，请重新打开共享",
            Self::PanelUnavailable => "现场共享提示窗口不可用，请查看 Agent 窗口",
            Self::CaptureFailed => "现场主屏采集失败，请检查显示器状态后重新打开",
            Self::EncoderFailed => "现场桌面视频编码失败",
            Self::MediaDisconnected => "桌面视频连接已中断",
            Self::OpenDenied => "中继未能打开本次桌面，请核对人工运维配对和共享状态",
            Self::Unknown => "桌面已关闭，对端未提供可识别的原因",
        }
    }
}

/// 本次设备会话最近一次已知桌面结束原因。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DesktopCloseReport {
    /// 现场记录原因的时间。
    pub at: DateTime<Utc>,
    /// 仅传递固定枚举。
    pub reason: DesktopCloseReason,
}

/// 当前目标上下文结构版本。
pub const TARGET_CONTEXT_SCHEMA_VERSION: u16 = 1;
/// 目标上下文编码后的最大长度。
pub const MAX_TARGET_CONTEXT_BYTES: usize = 32 * 1024;

/// Agent 宿主的真实运行模式，未知值不推断为交互宿主。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRunMode {
    /// Windows SCM 服务宿主。
    WindowsService,
    /// 交互式桌面宿主。
    Interactive,
    /// 前台命令行宿主。
    Console,
    /// 未报告或当前组件无法识别的模式。
    #[default]
    #[serde(other)]
    Unknown,
}

/// 能力或运行事实的三态结果；未知不代表可用。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityAvailability {
    /// 已由当前运行时明确确认可用。
    Available,
    /// 已确认不可用或被产品策略禁用。
    Unavailable,
    /// 未采集或当前组件无法识别。
    #[default]
    #[serde(other)]
    Unknown,
}

/// 宿主采集的事实，不通过截图或产品自由文本推断。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TargetRuntimeFacts {
    /// 当前进程所在的 Windows 会话；无法可靠判断时为空。
    pub process_session_id: Option<u32>,
    /// 当前宿主是否有可供本 Agent 操作的交互桌面。
    pub interactive_desktop: CapabilityAvailability,
    /// 本组事实的采集时间。
    pub observed_at: DateTime<Utc>,
    /// 事实来源，如 `host_runtime`；自由文本不视为证明。
    pub source: String,
}

impl Default for TargetRuntimeFacts {
    fn default() -> Self {
        Self {
            process_session_id: None,
            interactive_desktop: CapabilityAvailability::Unknown,
            observed_at: DateTime::<Utc>::UNIX_EPOCH,
            source: "unknown".to_owned(),
        }
    }
}

/// 一项有效能力及其稳定的禁用原因。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TargetCapabilityStatus {
    /// 稳定能力名称；未知名称只用于展示。
    pub capability: String,
    /// 经过产品限制和运行时事实合并后的状态。
    pub status: CapabilityAvailability,
    /// 稳定原因码，未知码保留原文且不推断为允许。
    pub reasons: Vec<String>,
}

/// 产品案例库或说明文档的引用，不自动访问或执行。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GuidanceReference {
    /// 引用在产品中的稳定标识。
    pub id: String,
    /// 内容版本。
    pub version: String,
    /// 发布来源，不代表已通过厂商签名验证。
    pub source: String,
    /// 文档位置，仅作为参考数据返回。
    pub uri: String,
}

/// 当前目标专用的辅助说明，不能覆盖用户授权或公共安全策略。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TargetGuidance {
    /// 指引的稳定标识。
    pub id: String,
    /// 指引内容版本。
    pub version: String,
    /// 内容来源，如 `built_in_product` 或 `admin_config`。
    pub source: String,
    /// 最多 16 KiB 的辅助说明正文。
    pub text: String,
    /// 最多八条文档或案例库引用。
    pub references: Vec<GuidanceReference>,
}

/// 目标宿主明确选择的界面语言，不从自由文本或控制端环境推断。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TargetUiLanguage {
    /// 简体中文。
    #[serde(rename = "zh-CN")]
    ZhCn,
    /// 美国英语。
    #[serde(rename = "en-US")]
    EnUs,
}

impl TargetUiLanguage {
    /// 返回传递给安全输入程序的稳定语言代码。
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::ZhCn => "zh-CN",
            Self::EnUs => "en-US",
        }
    }
}

/// 随 Agent 的当前启动和目标会话传播的标准上下文。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TargetContext {
    /// 上下文结构版本；未支持的版本不用于能力判定。
    #[serde(default = "unknown_schema_version")]
    pub schema_version: u16,
    /// 当前产品的稳定标识。
    pub product_id: String,
    /// 产品显示名称。
    pub name: String,
    /// 产品版本。
    pub version: String,
    /// 真实宿主运行模式。
    pub run_mode: AgentRunMode,
    /// 宿主采集的运行事实。
    pub facts: TargetRuntimeFacts,
    /// 产品限制与运行事实合并后的能力。
    pub capabilities: Vec<TargetCapabilityStatus>,
    /// 仅属于该目标的辅助说明。
    pub guidance: Vec<TargetGuidance>,
    /// 当前 Agent 运行时确认的绝对文件交换根；旧组件未报告时未知。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_root: Option<String>,
    /// 确实支持 SSH 信任管理 CLI 的 Agent 可执行文件绝对路径。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_trust_cli: Option<String>,
    /// 目标当前选择的界面语言；旧 Agent 未报告时由控制端回退。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_language: Option<TargetUiLanguage>,
    /// 仅在当前已配对会话的实时查询中返回。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_desktop_close: Option<DesktopCloseReport>,
}

fn unknown_schema_version() -> u16 {
    0
}

impl Default for TargetContext {
    fn default() -> Self {
        Self {
            schema_version: TARGET_CONTEXT_SCHEMA_VERSION,
            product_id: String::new(),
            name: String::new(),
            version: String::new(),
            run_mode: AgentRunMode::Unknown,
            facts: TargetRuntimeFacts::default(),
            capabilities: Vec::new(),
            guidance: Vec::new(),
            transfer_root: None,
            ssh_trust_cli: None,
            ui_language: None,
            last_desktop_close: None,
        }
    }
}

impl TargetContext {
    /// 校验大小、版本和重复能力；失败时不能依赖上下文放行操作。
    ///
    /// # Errors
    /// 返回不包含机密的校验原因。
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != TARGET_CONTEXT_SCHEMA_VERSION {
            return Err("unsupported_target_context_version".to_owned());
        }
        if self.product_id.len() > 64
            || !self
                .product_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            || self.name.len() > 256
            || self.version.len() > 64
            || self.facts.source.len() > 128
        {
            return Err("invalid_target_identity".to_owned());
        }
        for path in [self.transfer_root.as_deref(), self.ssh_trust_cli.as_deref()]
            .into_iter()
            .flatten()
        {
            let bytes = path.as_bytes();
            // Controller 可运行在另一操作系统，不能用本机 Path 规则拒绝远端 Windows 路径。
            let drive_absolute = bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'\\' | b'/');
            let unc_absolute = path.starts_with("\\\\")
                && path[2..]
                    .split(['\\', '/'])
                    .filter(|part| !part.is_empty())
                    .take(2)
                    .count()
                    == 2;
            if path.trim().is_empty()
                || path.len() > 8192
                || path.chars().any(char::is_control)
                || !(path.starts_with('/') || drive_absolute || unc_absolute)
            {
                return Err("invalid_target_runtime_path".to_owned());
            }
        }
        if self.capabilities.len() > 64 || self.guidance.len() > 8 {
            return Err("target_context_limit_exceeded".to_owned());
        }
        let mut seen = std::collections::BTreeSet::new();
        for capability in &self.capabilities {
            if capability.capability.is_empty()
                || capability.capability.len() > 64
                || !seen.insert(&capability.capability)
                || capability.reasons.len() > 8
                || capability.reasons.iter().any(|reason| reason.len() > 128)
            {
                return Err("invalid_capability_status".to_owned());
            }
        }
        let mut total_text = 0;
        let mut total_references = 0;
        for guidance in &self.guidance {
            total_text += guidance.text.len();
            total_references += guidance.references.len();
            if guidance.id.is_empty()
                || guidance.id.len() > 128
                || guidance.version.is_empty()
                || guidance.version.len() > 64
                || guidance.source.is_empty()
                || guidance.source.len() > 128
            {
                return Err("invalid_guidance_provenance".to_owned());
            }
            for reference in &guidance.references {
                if reference.id.is_empty()
                    || reference.id.len() > 128
                    || reference.version.is_empty()
                    || reference.version.len() > 64
                    || reference.source.is_empty()
                    || reference.source.len() > 128
                    || reference.uri.is_empty()
                    || reference.uri.len() > 2048
                    || reference.uri.chars().any(char::is_control)
                {
                    return Err("invalid_guidance_reference".to_owned());
                }
            }
        }
        if total_text > 16 * 1024 || total_references > 8 {
            return Err("guidance_limit_exceeded".to_owned());
        }
        if serde_json::to_vec(self)
            .map_err(|_| "invalid_target_context".to_owned())?
            .len()
            > MAX_TARGET_CONTEXT_BYTES
        {
            return Err("target_context_limit_exceeded".to_owned());
        }
        Ok(())
    }

    /// 判断当前上下文是否明确允许使用图形 Provider；不授予写操作权限。
    #[must_use]
    pub fn visual_allowed(&self) -> bool {
        self.visual_disabled_reason().is_none()
    }

    /// 判断是否允许显式只读观察触发暂态图形故障恢复；不放行图形写操作。
    ///
    /// 产品、宿主和桌面事实必须明确；未识别、空白或混合的禁用原因均不重试。
    #[must_use]
    pub fn visual_probe_allowed(&self) -> bool {
        self.facts.interactive_desktop == CapabilityAvailability::Available
            && self.visual_status_refresh_allowed()
    }

    /// 允许同一交互宿主更新已知的图形状态。已锁定的桌面可以报告解锁，图形操作仍按最新事实判断。
    #[must_use]
    pub fn visual_status_refresh_allowed(&self) -> bool {
        if self.validate().is_err()
            || self.product_id.is_empty()
            || self.product_id == "unknown"
            || !matches!(
                self.run_mode,
                AgentRunMode::Interactive | AgentRunMode::Console
            )
            || self.facts.interactive_desktop == CapabilityAvailability::Unknown
            || self.facts.observed_at <= DateTime::<Utc>::UNIX_EPOCH
            || self.facts.source.is_empty()
            || self.facts.source == "unknown"
        {
            return false;
        }
        let Some(status) = self
            .capabilities
            .iter()
            .find(|status| status.capability == "visual")
        else {
            return false;
        };
        match status.status {
            CapabilityAvailability::Available => status.reasons.is_empty(),
            CapabilityAvailability::Unavailable => {
                !status.reasons.is_empty()
                    && status.reasons.iter().all(|reason| {
                        matches!(
                            reason.as_str(),
                            "no_interactive_desktop"
                                | "visual_probe_pending"
                                | "visual_probe_failed"
                                | "visual_probe_timeout"
                                | "visual_provider_unavailable"
                                | "visual_probe_rejected"
                                | "visual_probe_error"
                                | "visual_desktop_not_ready"
                                | "visual_windows_unavailable"
                                | "visual_foreground_unavailable"
                        )
                    })
            }
            CapabilityAvailability::Unknown => false,
        }
    }

    /// 返回阻止图形操作的稳定原因；未知上下文不触发探测。
    #[must_use]
    pub fn visual_disabled_reason(&self) -> Option<&str> {
        if self.validate().is_err() || self.run_mode == AgentRunMode::Unknown {
            return Some("host_context_unknown");
        }
        if self.run_mode == AgentRunMode::WindowsService {
            return Some("product_policy_disabled");
        }
        let Some(status) = self
            .capabilities
            .iter()
            .find(|status| status.capability == "visual")
        else {
            return Some("capability_status_unknown");
        };
        if status.status != CapabilityAvailability::Available {
            return Some(
                status
                    .reasons
                    .first()
                    .map_or("capability_unavailable", String::as_str),
            );
        }
        if self.facts.observed_at <= DateTime::<Utc>::UNIX_EPOCH
            || self.facts.source.is_empty()
            || self.facts.source == "unknown"
        {
            return Some("host_context_unknown");
        }
        if self.facts.interactive_desktop != CapabilityAvailability::Available {
            return Some("no_interactive_desktop");
        }
        None
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn ui_language_is_optional_and_uses_stable_codes() {
        let old: super::TargetContext = serde_json::from_str("{}").unwrap();
        assert_eq!(old.ui_language, None);
        assert!(
            serde_json::to_value(&old)
                .unwrap()
                .get("ui_language")
                .is_none()
        );
        for (code, language) in [
            ("zh-CN", super::TargetUiLanguage::ZhCn),
            ("en-US", super::TargetUiLanguage::EnUs),
        ] {
            let context: super::TargetContext =
                serde_json::from_value(serde_json::json!({ "ui_language": code })).unwrap();
            assert_eq!(context.ui_language, Some(language));
            assert_eq!(language.code(), code);
            assert_eq!(serde_json::to_value(context).unwrap()["ui_language"], code);
        }
    }

    use super::*;
    #[test]
    fn unknown_or_service_context_never_enables_visual() {
        let mut context = TargetContext::default();
        assert!(!context.visual_allowed());
        context.run_mode = AgentRunMode::WindowsService;
        context.facts.interactive_desktop = CapabilityAvailability::Available;
        context.capabilities.push(TargetCapabilityStatus {
            capability: "visual".to_owned(),
            status: CapabilityAvailability::Available,
            reasons: vec![],
        });
        assert!(!context.visual_allowed());
        context.run_mode = AgentRunMode::Interactive;
        context.facts.source = "host_runtime".to_owned();
        context.facts.observed_at = Utc::now();
        assert!(context.visual_allowed());
        context.facts.interactive_desktop = CapabilityAvailability::Unknown;
        assert!(!context.visual_allowed());
    }
    #[test]
    fn unknown_enum_values_decode_to_unknown_without_granting_access() {
        let context: TargetContext = serde_json::from_value(serde_json::json!({"run_mode":"future_host","facts":{"interactive_desktop":"future_state"}})).unwrap();
        assert_eq!(context.run_mode, AgentRunMode::Unknown);
        assert_eq!(
            context.facts.interactive_desktop,
            CapabilityAvailability::Unknown
        );
        assert!(!context.visual_allowed());
    }
    fn interactive_probe_context() -> TargetContext {
        TargetContext {
            product_id: "test-gui".into(),
            run_mode: AgentRunMode::Interactive,
            facts: TargetRuntimeFacts {
                interactive_desktop: CapabilityAvailability::Available,
                observed_at: Utc::now(),
                source: "host_runtime".into(),
                ..TargetRuntimeFacts::default()
            },
            capabilities: vec![TargetCapabilityStatus {
                capability: "visual".into(),
                status: CapabilityAvailability::Unavailable,
                reasons: vec!["visual_probe_timeout".into()],
            }],
            ..TargetContext::default()
        }
    }

    #[test]
    fn visual_probe_recovery_requires_all_reasons_to_be_known_and_transient() {
        let mut context = interactive_probe_context();
        for reason in [
            "no_interactive_desktop",
            "visual_probe_pending",
            "visual_probe_failed",
            "visual_probe_timeout",
            "visual_provider_unavailable",
            "visual_probe_rejected",
            "visual_probe_error",
            "visual_desktop_not_ready",
            "visual_windows_unavailable",
            "visual_foreground_unavailable",
        ] {
            context.capabilities[0].reasons = vec![reason.into()];
            assert!(context.visual_probe_allowed(), "{reason}");
            assert!(!context.visual_allowed(), "暂态恢复不代表一般图形权限");
        }
        for reasons in [
            vec![],
            vec!["future_reason"],
            vec!["product_policy_disabled"],
            vec!["visual_probe_timeout", "product_policy_disabled"],
            vec!["visual_probe_timeout", "future_reason"],
        ] {
            context.capabilities[0].reasons = reasons.into_iter().map(str::to_owned).collect();
            assert!(!context.visual_probe_allowed());
        }
        context.capabilities[0].status = CapabilityAvailability::Available;
        context.capabilities[0].reasons.clear();
        assert!(context.visual_probe_allowed());
        context.capabilities[0]
            .reasons
            .push("product_policy_disabled".into());
        assert!(!context.visual_probe_allowed());
    }

    #[test]
    fn visual_probe_recovery_rejects_unknown_or_service_facts() {
        let context = interactive_probe_context();
        let mut cases = vec![];
        for mode in [AgentRunMode::WindowsService, AgentRunMode::Unknown] {
            let mut denied = context.clone();
            denied.run_mode = mode;
            cases.push(denied);
        }
        for desktop in [
            CapabilityAvailability::Unknown,
            CapabilityAvailability::Unavailable,
        ] {
            let mut denied = context.clone();
            denied.facts.interactive_desktop = desktop;
            cases.push(denied);
        }
        let mut denied = context.clone();
        denied.capabilities[0].status = CapabilityAvailability::Unknown;
        cases.push(denied);
        for identity in ["", "unknown"] {
            let mut denied = context.clone();
            denied.product_id = identity.into();
            cases.push(denied);
            let mut denied = context.clone();
            denied.facts.source = identity.into();
            cases.push(denied);
        }
        let mut denied = context.clone();
        denied.facts.observed_at = DateTime::<Utc>::UNIX_EPOCH;
        cases.push(denied);
        let mut denied = context.clone();
        denied.schema_version = 0;
        cases.push(denied);
        let mut denied = context.clone();
        denied.capabilities.push(denied.capabilities[0].clone());
        cases.push(denied);
        for denied in cases {
            assert!(!denied.visual_probe_allowed());
        }
    }

    #[test]
    fn context_limits_and_duplicate_capabilities_are_rejected() {
        let mut context = TargetContext::default();
        context.guidance.push(TargetGuidance {
            id: "guide".into(),
            source: "built_in_product".into(),
            version: "1".into(),
            text: "x".repeat(16 * 1024 + 1),
            ..TargetGuidance::default()
        });
        assert!(context.validate().is_err());
        context.guidance.clear();
        let capability = TargetCapabilityStatus {
            capability: "visual".into(),
            ..TargetCapabilityStatus::default()
        };
        context.capabilities = vec![capability.clone(), capability];
        assert!(context.validate().is_err());
    }
    #[test]
    fn runtime_paths_are_optional_for_old_context_and_not_inferred() {
        let context: TargetContext =
            serde_json::from_value(serde_json::json!({"schema_version":1})).unwrap();
        assert!(context.transfer_root.is_none());
        assert!(context.ssh_trust_cli.is_none());
        let encoded = serde_json::to_value(context).unwrap();
        assert!(encoded.get("transfer_root").is_none());
        assert!(encoded.get("ssh_trust_cli").is_none());
    }
    #[test]
    fn runtime_paths_validate_cross_platform_absolute_values_and_bounds() {
        for path in [
            "/var/tmp/agent/中文 tools",
            r"C:\Users\Operator\工具 空格",
            r"\\?\C:\Agent\transfer",
            r"\\server\share\agent",
        ] {
            let context = TargetContext {
                transfer_root: Some(path.into()),
                ssh_trust_cli: Some(path.into()),
                ..TargetContext::default()
            };
            assert!(context.validate().is_ok(), "{path}");
            assert_eq!(
                serde_json::from_value::<TargetContext>(serde_json::to_value(&context).unwrap())
                    .unwrap(),
                context
            );
        }
        for invalid in [
            String::new(),
            "  ".into(),
            "relative/transfer".into(),
            "C:drive-relative".into(),
            "/tmp/a\nargument".into(),
            format!("/{}", "x".repeat(8192)),
        ] {
            let mut context = TargetContext {
                transfer_root: Some(invalid.clone()),
                ..TargetContext::default()
            };
            assert!(context.validate().is_err());
            context.transfer_root = None;
            context.ssh_trust_cli = Some(invalid);
            assert!(context.validate().is_err());
        }
    }
}
