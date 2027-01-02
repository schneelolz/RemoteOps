//! 防 SSRF / 防 DNS-Rebinding 出站安全策略、IP 黑名单、固定 IP 客户端构建与有界响应体读取。

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use reqwest::{Client, Response, StatusCode, redirect::Policy as RedirectPolicy};
use url::{Host, Url};

use crate::DeliveryFailure;

/// 单次出站请求体硬上限（64 KiB）。
pub const MAX_REQUEST_BODY_BYTES: usize = 64 * 1024;

/// 单次出站响应体流式读取硬上限（8 KiB，超出即丢弃防 OOM）。
pub const MAX_RESPONSE_BODY_BYTES: usize = 8 * 1024;

/// 默认连接超时（5 秒）。
pub const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 5;

/// 默认单次请求总超时（10 秒）。
pub const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 10;

/// 单次请求总超时配置下限（1 秒）。
pub const MIN_REQUEST_TIMEOUT_SECS: u64 = 1;

/// 单次请求总超时配置上限（30 秒）。
pub const MAX_REQUEST_TIMEOUT_SECS: u64 = 30;

const MAX_URL_LEN: usize = 4096;

/// 可注入 DNS 解析器抽象（生产默认 [`SystemDnsResolver`]，离线测试可注入可控解析器模拟 DNS Rebinding）。
#[async_trait]
pub trait DnsResolver: Send + Sync {
    /// 解析目标主机名与端口对应的全部 `SocketAddr` 列表。
    async fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, String>;
}

/// 基于 `tokio::net::lookup_host` 的默认系统 DNS 解析器。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemDnsResolver;

#[async_trait]
impl DnsResolver for SystemDnsResolver {
    async fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
        let iter = tokio::net::lookup_host((host, port))
            .await
            .map_err(|_| "dns_lookup_failed".to_owned())?;
        Ok(iter.collect())
    }
}

/// 外部通知出站安全策略。
///
/// 生产配置始终仅允许 [`OutboundSecurityPolicy::strict`]（仅 `https://`、禁私网/回环/元数据/保留段、
/// 禁内嵌凭据、禁重定向、DNS 解析校验后 `resolve_to_addrs` 钉死连接、有界超时与响应体上限）。
/// 绝不提供从生产 JSON 反序列化放宽开关的能力。
#[derive(Debug, Clone)]
pub struct OutboundSecurityPolicy {
    allow_http: bool,
    allow_loopback: bool,
    connect_timeout: Duration,
    request_timeout: Duration,
    max_request_body_bytes: usize,
    max_response_body_bytes: usize,
}

impl Default for OutboundSecurityPolicy {
    fn default() -> Self {
        Self::strict()
    }
}

impl OutboundSecurityPolicy {
    /// 生产唯一允许的严格出站安全策略。
    #[must_use]
    pub const fn strict() -> Self {
        Self {
            allow_http: false,
            allow_loopback: false,
            connect_timeout: Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS),
            request_timeout: Duration::from_secs(DEFAULT_REQUEST_TIMEOUT_SECS),
            max_request_body_bytes: MAX_REQUEST_BODY_BYTES,
            max_response_body_bytes: MAX_RESPONSE_BODY_BYTES,
        }
    }

    /// 仅供 Rust 代码级离线测试构造使用的回环测试策略：
    /// 仅放行 `http://` 与回环地址（`127.0.0.0/8` / `::1`），仍严格拦截 RFC1918 私网、链路本地、
    /// 云元数据、CGNAT、ULA、IPv4-mapped IPv6 私网、内嵌凭据与重定向，并继续执行 DNS 解析后钉死 IP。
    #[must_use]
    pub const fn allow_loopback_http_for_tests() -> Self {
        Self {
            allow_http: true,
            allow_loopback: true,
            connect_timeout: Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS),
            request_timeout: Duration::from_secs(DEFAULT_REQUEST_TIMEOUT_SECS),
            max_request_body_bytes: MAX_REQUEST_BODY_BYTES,
            max_response_body_bytes: MAX_RESPONSE_BODY_BYTES,
        }
    }

    /// 调整单次请求总超时（自动钳制在 `1..=30s`，且连接超时不超过总超时）。
    #[must_use]
    pub fn with_request_timeout_secs(mut self, secs: u64) -> Self {
        let clamped = secs.clamp(MIN_REQUEST_TIMEOUT_SECS, MAX_REQUEST_TIMEOUT_SECS);
        self.request_timeout = Duration::from_secs(clamped);
        if self.connect_timeout > self.request_timeout {
            self.connect_timeout = self.request_timeout;
        }
        self
    }

    /// 仅供测试使用的毫秒级请求超时设置（钳制在 `50ms..=30s`），便于快速覆盖超时重试测试。
    #[must_use]
    pub fn with_request_timeout_ms_for_tests(mut self, ms: u64) -> Self {
        let clamped = ms.clamp(50, MAX_REQUEST_TIMEOUT_SECS * 1000);
        self.request_timeout = Duration::from_millis(clamped);
        if self.connect_timeout > self.request_timeout {
            self.connect_timeout = self.request_timeout;
        }
        self
    }

    /// 返回请求体最大字节数硬上限。
    #[must_use]
    pub const fn max_request_body_bytes(&self) -> usize {
        self.max_request_body_bytes
    }

    /// 返回响应体最大读取字节数硬上限。
    #[must_use]
    pub const fn max_response_body_bytes(&self) -> usize {
        self.max_response_body_bytes
    }

    /// 返回是否放行回环地址（生产严格模式恒为 `false`）。
    #[must_use]
    pub const fn allows_loopback(&self) -> bool {
        self.allow_loopback
    }
}

/// 静态校验出站通知 URL（可用于启动期配置校验与发送前复检）。
///
/// # Errors
///
/// 当 URL 非法、协议不被策略允许、包含内嵌用户名/密码或字面 IP 命中黑名单时返回脱敏错误说明。
pub fn validate_static_url(raw_url: &str, policy: &OutboundSecurityPolicy) -> Result<Url, String> {
    if raw_url.trim().is_empty() || raw_url.len() > MAX_URL_LEN {
        return Err("ssrf_blocked: url_empty_or_too_long".to_owned());
    }
    let parsed = Url::parse(raw_url).map_err(|_| "ssrf_blocked: invalid_url_syntax".to_owned())?;

    let scheme_ok = match parsed.scheme() {
        "https" => true,
        "http" => policy.allow_http,
        _ => false,
    };
    if !scheme_ok {
        return Err("ssrf_blocked: disallowed_scheme".to_owned());
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("ssrf_blocked: embedded_credentials_forbidden".to_owned());
    }
    if parsed.fragment().is_some() {
        return Err("ssrf_blocked: url_fragment_forbidden".to_owned());
    }

    let host = parsed
        .host()
        .ok_or_else(|| "ssrf_blocked: missing_host".to_owned())?;

    match host {
        Host::Ipv4(v4) => {
            if is_blocked_ip(IpAddr::V4(v4), policy.allow_loopback) {
                return Err("ssrf_blocked: blocked_literal_ipv4".to_owned());
            }
        }
        Host::Ipv6(v6) => {
            if is_blocked_ip(IpAddr::V6(v6), policy.allow_loopback) {
                return Err("ssrf_blocked: blocked_literal_ipv6".to_owned());
            }
        }
        Host::Domain(domain) => {
            let trimmed = domain.trim_end_matches('.');
            if trimmed.is_empty() {
                return Err("ssrf_blocked: empty_domain".to_owned());
            }
            if !policy.allow_loopback
                && (trimmed.eq_ignore_ascii_case("localhost")
                    || trimmed.to_ascii_lowercase().ends_with(".localhost"))
            {
                return Err("ssrf_blocked: localhost_domain_forbidden".to_owned());
            }
        }
    }

    Ok(parsed)
}

/// 判断目标 IP 是否命中出站 SSRF 黑名单。
///
/// 覆盖：回环（`127.0.0.0/8`、`::1`）、RFC1918 私网（`10/8`、`172.16/12`、`192.168/16`）、
/// 链路本地与云元数据（`169.254/16`、`fe80::/10`）、CGNAT（`100.64/10`）、IPv6 ULA（`fc00::/7`）、
/// 未指定（`0.0.0.0/8`、`::`）、多播、广播、保留/文档/基准网段，以及 IPv4-mapped IPv6（`::ffff:0:0/96`）。
#[must_use]
pub fn is_blocked_ip(ip: IpAddr, allow_loopback: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4, allow_loopback),
        IpAddr::V6(v6) => is_blocked_ipv6(v6, allow_loopback),
    }
}

const fn is_blocked_ipv4(v4: Ipv4Addr, allow_loopback: bool) -> bool {
    let octets = v4.octets();
    if v4.is_loopback() {
        return !allow_loopback;
    }
    // 0.0.0.0/8（未指定/当前网络）
    if octets[0] == 0 {
        return true;
    }
    // RFC1918 私网（10/8、172.16/12、192.168/16）
    if v4.is_private() {
        return true;
    }
    // 链路本地与云元数据地址（169.254/16）
    if v4.is_link_local() {
        return true;
    }
    // CGNAT 共享地址空间（100.64/10）
    if octets[0] == 100 && (octets[1] & 0xc0) == 64 {
        return true;
    }
    // 多播、广播、保留（240/4）
    if v4.is_multicast() || v4.is_broadcast() || octets[0] >= 240 {
        return true;
    }
    // 文档网段（192.0.2/24、198.51.100/24、203.0.113/24）
    if v4.is_documentation() {
        return true;
    }
    // IETF 协议保留（192.0.0/24）与基准测试（198.18/15）
    if (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
        || (octets[0] == 198 && (octets[1] & 0xfe) == 18)
    {
        return true;
    }
    false
}

fn is_blocked_ipv6(v6: Ipv6Addr, allow_loopback: bool) -> bool {
    // 必须先处理 IPv4-mapped IPv6（::ffff:0:0/96），按完整 IPv4 黑名单复核！
    if let Some(mapped_v4) = v6.to_ipv4_mapped() {
        return is_blocked_ipv4(mapped_v4, allow_loopback);
    }

    if v6.is_loopback() {
        return !allow_loopback;
    }
    if v6.is_unspecified() || v6.is_multicast() {
        return true;
    }

    let segs = v6.segments();
    // IPv4-compatible 历史形式（::a.b.c.d）一律禁止。
    if segs[0..6] == [0; 6] {
        return true;
    }
    // ULA（fc00::/7）
    if (segs[0] & 0xfe00) == 0xfc00 {
        return true;
    }
    // 链路本地（fe80::/10）与已弃用站点本地（fec0::/10）
    if (segs[0] & 0xffc0) == 0xfe80 || (segs[0] & 0xffc0) == 0xfec0 {
        return true;
    }
    // 文档网段（2001:db8::/32）、基准测试（2001:2::/48）、Teredo（2001::/32）、
    // 6to4（2002::/16）、Discard（100::/64）与 NAT64 过渡前缀（64:ff9b::/96、64:ff9b:1::/48）
    if (segs[0] == 0x2001 && segs[1] == 0x0db8)
        || (segs[0] == 0x2001 && segs[1] == 0x0002 && segs[2] == 0)
        || (segs[0] == 0x2001 && segs[1] == 0)
        || segs[0] == 0x2002
        || (segs[0] == 0x0100 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0)
        || (segs[0] == 0x0064 && segs[1] == 0xff9b)
    {
        return true;
    }
    false
}

/// 校验目标 URL、执行单次 DNS 解析、检查**全部**返回 IP 并构建 `resolve_to_addrs` 钉死连接的 `reqwest::Client`。
///
/// 底层连接绝不二次解析 DNS，彻底阻断 DNS Rebinding 与 3xx 重定向跳转内网。
pub(crate) async fn build_pinned_client_for_url(
    raw_url: &str,
    policy: &OutboundSecurityPolicy,
    resolver: &Arc<dyn DnsResolver>,
) -> Result<(Url, Client), DeliveryFailure> {
    let url = validate_static_url(raw_url, policy).map_err(DeliveryFailure::Permanent)?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| DeliveryFailure::Permanent("ssrf_blocked: unknown_port".to_owned()))?;

    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut builder = Client::builder()
        .no_proxy()
        .redirect(RedirectPolicy::none())
        .connect_timeout(policy.connect_timeout)
        .timeout(policy.request_timeout);

    if let Some(Host::Domain(domain)) = url.host() {
        let addrs = resolver
            .resolve(domain, port)
            .await
            .map_err(|_| DeliveryFailure::Transient("dns_resolve_failed".to_owned()))?;
        if addrs.is_empty() {
            return Err(DeliveryFailure::Transient("dns_empty_result".to_owned()));
        }
        for addr in &addrs {
            if is_blocked_ip(addr.ip(), policy.allow_loopback) {
                return Err(DeliveryFailure::Permanent(
                    "ssrf_blocked: resolved_blocked_ip".to_owned(),
                ));
            }
        }
        // 将已通过校验的 SocketAddr 列表直接钉死到本次连接，杜绝传输层二次 DNS 解析。
        builder = builder.resolve_to_addrs(domain, &addrs);
    }

    let client = builder
        .build()
        .map_err(|_| DeliveryFailure::Transient("http_client_build_failed".to_owned()))?;
    Ok((url, client))
}

/// 将 `reqwest::Error` 归类为不含 URL/Token/Path 原文的脱敏失败类型。
pub(crate) fn classify_reqwest_error(err: &reqwest::Error) -> DeliveryFailure {
    if err.is_redirect() {
        return DeliveryFailure::Permanent("http_redirect_blocked".to_owned());
    }
    if err.is_timeout() {
        return DeliveryFailure::Transient("http_timeout".to_owned());
    }
    if err.is_connect() {
        return DeliveryFailure::Transient("http_connect_error".to_owned());
    }
    if err.is_body() || err.is_decode() {
        return DeliveryFailure::Transient("http_body_error".to_owned());
    }
    if err.is_request() {
        return DeliveryFailure::Transient("http_request_error".to_owned());
    }
    DeliveryFailure::Transient("http_transport_error".to_owned())
}

/// 按 HTTP 状态码将响应结果严格归类为成功、可退避重试（`Transient`）或直接死信（`Permanent`）。
pub(crate) fn classify_http_status(status: StatusCode) -> Result<(), DeliveryFailure> {
    if status.is_success() {
        return Ok(());
    }
    let code = status.as_u16();
    if status.is_redirection() {
        return Err(DeliveryFailure::Permanent(format!(
            "http_redirect_blocked: status={code}"
        )));
    }
    if status == StatusCode::REQUEST_TIMEOUT || status == StatusCode::TOO_MANY_REQUESTS {
        return Err(DeliveryFailure::Transient(format!(
            "http_retryable_status: status={code}"
        )));
    }
    if status.is_server_error() {
        return Err(DeliveryFailure::Transient(format!(
            "http_server_error: status={code}"
        )));
    }
    if status.is_client_error() {
        return Err(DeliveryFailure::Permanent(format!(
            "http_client_error: status={code}"
        )));
    }
    Err(DeliveryFailure::Transient(format!(
        "http_unexpected_status: status={code}"
    )))
}

/// 流式读取最多 `max_bytes` 字节响应体并立即停止，防止远端返回超大响应引发 OOM。
///
/// 绝不调用无界的 `.text()` 或 `.bytes()`。
pub(crate) async fn drain_bounded_response(
    mut response: Response,
    max_bytes: usize,
) -> Result<usize, DeliveryFailure> {
    let mut read_total: usize = 0;
    while read_total < max_bytes {
        let maybe_chunk = response
            .chunk()
            .await
            .map_err(|err| classify_reqwest_error(&err))?;
        let Some(chunk) = maybe_chunk else {
            break;
        };
        read_total = read_total.saturating_add(chunk.len()).min(max_bytes);
        if read_total >= max_bytes {
            break;
        }
    }
    Ok(read_total)
}
