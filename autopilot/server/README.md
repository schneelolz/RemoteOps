# `remoteops-autopilot-server`

`remoteops-autopilot-server` 是 RemoteOps Autopilot 里程碑 M2-B 的无头 HTTP + SSE 最小只读闭环服务端，提供可复用的嵌入式库模块（`lib.rs`）与独立 CLI 启动入口（`main.rs`），并与 [`remoteops-autopilot-worker`](../worker/README.md) 同进程共享同一个 `Arc<AutopilotEngine>`。

## 核心能力与安全默认

- **受保护本地图片附件存储（`DiskAttachmentStore`）**：白名单 MIME（`image/png`、`image/jpeg`、`image/webp`、`image/gif`）、魔数与声明类型一致性校验、10 MiB 硬上限、单条消息最多 5 张且去重、随机 UUID v4 文件名防路径穿越、Unix `0700`/`0600` 权限隔离、跨工单防越权绑定与孤儿 TTL 清理。
- **最小本地 Markdown 背景提供器（`MarkdownContextProvider`）**：基于内容 SHA-256 前缀生成快照版本，支持标题大纲引导、有界游标分页检索与严格 UTF-8 字符边界分段读取；支持 `Global` 与 `Project` 作用域及策略规则合并。
- **内置官方移动端 Web Demo（`autopilot/web`）**：单二进制默认内嵌零构建原生 HTML5/ES Modules 静态前端，支持 `--web-dir` / `AUTOPILOT_WEB_DIR` 开发覆盖并执行白名单 + `canonicalize` 防穿越/防符号链接逃逸校验；全部静态响应强制注入严格 `CSP`、`nosniff`、`DENY` 与 `no-referrer` 安全头。
- **安全默认**：
  - 默认仅监听 `127.0.0.1:8787`；非回环监听地址须显式开启 `--allow-non-loopback` / `allow_non_loopback = true`；
  - 强制要求长度 ≥ 16 字节的 Bearer API Token，采用固定长度 SHA-256 摘要常量时间比对；
  - M2-B 只读权限封顶：建单请求显式要求 `external_approval` 或 `full_access` 时直接返回 `422` 拒绝（绝不静默降级）；
  - 严禁在日志、HTTP 响应、SQLite、`Checkpoint` 或 SSE 中输出 API Token、模型密钥、远端控制码明文或图片 Base64 原文。

## 10 个无头 HTTP / SSE 路由

| 方法与路径 | 鉴权 | 说明 |
|---|---|---|
| `GET /` / `/index.html` / `/assets/{file}` | 免鉴权 | 单二进制内嵌移动端 Web Demo（强制严格 CSP 与防路径穿越白名单） |
| `GET /healthz` | 免鉴权 | 精简健康状态与 Relay 启用标记 |
| `GET /api/v1/capabilities` | Bearer | 脱敏能力摘要（Relay、受控写、允许权限档位、通知启用状态与上传/候选上限） |
| `POST /api/v1/attachments` | Bearer | 原始二进制图片上传（上限 10 MiB） |
| `POST /api/v1/tickets` | Bearer | 一屏建单并唤醒后台 Worker |
| `GET /api/v1/tickets` | Bearer | 基于 `TicketCatalog` 的有界游标分页列表 |
| `GET /api/v1/tickets/{id}` | Bearer | 脱敏工单详情、快照摘要、动作摘要与远端会话状态 |
| `GET /api/v1/tickets/{id}/events` | Bearer | SSE 实时事件流（支持 `Last-Event-ID` / `?after_seq=` 断线续传与 15s 心跳） |
| `POST /api/v1/tickets/{id}/reply` | Bearer | 补充文字与图片附件并唤醒 Worker |
| `POST /api/v1/tickets/{id}/access-code` | Bearer | 脱敏提交/更换短暂控制码（仅驻留内存） |
| `POST /api/v1/tickets/{id}/emergency-stop` | Bearer | 独立急停抢占路径，快速结案并诚实回报确认态 |
| `POST /api/v1/tickets/{id}/confirm` | Bearer | 独立提交人工最终确认（`HumanResolutionConfirmation`） |
| `GET /api/v1/notification-channels` | Bearer | 脱敏外部通知通道目录（绝不含 URL、密钥或 Token） |
| `GET /api/v1/tickets/{id}/notifications` | Bearer | 工单当前生效的通知策略与脱敏 Outbox 投递历史 |
| `PATCH /api/v1/tickets/{id}/notifications` | Bearer | 动态修改工单持久化通知订阅/静音策略 |

## 许可证与验证命令

- 本 crate 继承根工作区 **`AGPL-3.0-only`** 许可证（见根目录 [LICENSE](../../LICENSE)）。

```bash
cargo fmt --all -- --check
cargo clippy -p remoteops-autopilot-server --all-targets --locked -- -D warnings
cargo +1.95.0 check -p remoteops-autopilot-server --all-targets --locked
cargo test -p remoteops-autopilot-server --locked
```

关于内置移动端 Web Demo 与 6 步真机验收清单请参阅 [`autopilot/web/README.md`](../web/README.md)，关于外部通知适配器请参阅 [`autopilot/adapters/notify/README.md`](../adapters/notify/README.md)，关于后台调度库请参阅 [`autopilot/worker/README.md`](../worker/README.md)，关于核心引擎请参阅 [`autopilot/core/README.md`](../core/README.md)。
