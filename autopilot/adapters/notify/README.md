# `remoteops-autopilot-notify`

`remoteops-autopilot-notify` 是 RemoteOps Autopilot 里程碑 M3-C 的可选外部通知适配器，实现核心 [`Notifier`](../../core/README.md) 插槽的 `SQLite` Outbox 持久化入队与防 SSRF / 防 DNS-Rebinding 安全投递。

## 语义与安全边界

- **诚实投递语义**：定位为**入队尽力而为（best-effort enqueue）+ 入队后 `SQLite` 持久化至少一次投递（at-least-once after enqueue）**；页面 / SSE 永远是唯一真状态源，任何通知入队或外发失败均绝不阻塞、回滚或污染核心工单状态机。
- **单进程调度模型**：`NotificationDispatcher` 通过进程内互斥锁认领批次防止同进程双 tick 并发重复发同一条记录；暂不支持多进程并发抢同一份 `SQLite` Outbox，且不宣称 exactly-once。每次重试均携带稳定不变的 `delivery_id` 供接收方幂等去重。
- **默认静默**：未配置通道、工单未订阅或工单显式静音时零入队、零外发请求。
- **防 SSRF 与 DNS-Rebinding**：生产严格策略仅放行 `https://`，拒绝内嵌凭据与重定向，校验 DNS 解析返回的全部 IP（阻断回环、RFC1918 私网、链路本地/云元数据、CGNAT、ULA、保留/文档段及 IPv4-mapped IPv6），并通过 `reqwest::ClientBuilder::resolve_to_addrs` 钉死本次连接的校验 IP，绝不二次解析 DNS；响应体采用有界流式读取（8 KiB 上限）防止 OOM。
- **全链路零密钥泄露**：Webhook 签名密钥、回调 URL 与 Telegram `bot_token`、`chat_id` 均采用 `Zeroizing<String>` 与脱敏 `Debug`，错误分类与 `Redactor` 严禁将 `reqwest::Error` 原文或带 Token URL 写入日志及 `SQLite` `last_error`。

## 内置通道

1. **`WebhookChannelSender`**：基于官方审计过的 `hmac` + `sha2` 计算 HMAC-SHA256 签名（签名原文 `"{timestamp}.{delivery_id}." + body_bytes`），固定携带 `X-RemoteOps-Delivery-Id`、`X-RemoteOps-Timestamp` 与 `X-RemoteOps-Signature: sha256=<hex>` 请求头。
2. **`TelegramChannelSender`**：调用 Telegram Bot API `sendMessage` 发送纯文本摘要（硬截断至 4000 字符），严密剥离请求路径中的 `bot_token`。

## 许可证与验证命令

- 本 crate 继承根工作区 **`AGPL-3.0-only`** 许可证（见根目录 [LICENSE](../../../LICENSE)）。

```bash
cargo fmt --all -- --check
cargo clippy -p remoteops-autopilot-notify --all-targets --locked -- -D warnings
cargo +1.95.0 check -p remoteops-autopilot-notify --all-targets --locked
cargo test -p remoteops-autopilot-notify --locked
cargo tree -p remoteops-autopilot-notify -e normal
```
