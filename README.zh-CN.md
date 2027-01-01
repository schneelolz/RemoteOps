<div align="center">

<img src="assets/brand/remoteops-logo.svg" alt="RemoteOps logo" width="520" />

<br />

<img src="assets/remoteops-hero-banner.jpg" alt="RemoteOps：AI 客户端、本机 MCP、人工运维端、自托管 Relay 与现场 Windows/Linux Agent 架构全景" width="100%" />

**自托管 AI 辅助与人工协同远程运维平台 —— 让 AI 安全接管繁琐排障，把连接、审批与审计边界握在自己手里。**

[English](README.md) · [简体中文](README.zh-CN.md) · [工具生态 RemoteOps-Tools](https://github.com/schneelolz/RemoteOps-Tools)

[![CI](https://github.com/schneelolz/RemoteOps/actions/workflows/ci.yml/badge.svg)](https://github.com/schneelolz/RemoteOps/actions/workflows/ci.yml)
[![Security](https://github.com/schneelolz/RemoteOps/actions/workflows/security.yml/badge.svg)](https://github.com/schneelolz/RemoteOps/actions/workflows/security.yml)
[![Release](https://img.shields.io/github/v/release/schneelolz/RemoteOps?include_prereleases&label=release&color=7387ff)](https://github.com/schneelolz/RemoteOps/releases)
![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20Linux%20%7C%20macOS-64748b)
![Built with Rust](https://img.shields.io/badge/built%20with-Rust-dea584)
[![Glama MCP Server](https://glama.ai/mcp/servers/schneelolz/RemoteOps/badges/score.svg)](https://glama.ai/mcp/servers/schneelolz/RemoteOps)
[![License](https://img.shields.io/badge/license-AGPL--3.0--only-f97316)](LICENSE)

可在 [Glama](https://glama.ai/mcp/servers/schneelolz/RemoteOps) 浏览全部 57 个工具、查看质量与安全评分并在线检查服务端信息。

<br />

<img src="assets/remoteops-demo.webp" alt="RemoteOps 真实操作演示：AI 通过 9 位配对码只读诊断、现场端透明日志审计、同会话人工实时接管桌面与双端急停" width="100%" />

<sub><i>19 秒真实界面实录：AI 通过 9 位配对码在只读模式下完成原生诊断，现场端实时滚出透明审计日志，随后在同一会话无缝交接给人工实时接管桌面并保留双端急停。</i></sub>

</div>

---

## 为什么选择 RemoteOps？

传统的远程协助只解决“人连人看屏幕”，而直接给 AI 开 SSH / 远程执行又缺乏边界与审计。**RemoteOps** 把两者打通成一套**自托管、可控、可审计**的运维底座：

- **零公网入站端口**：现场 Windows / Linux Agent 主动出站 TLS 连接自托管 Relay，穿透内网即可安全接入；服务模式默认低权限运行（Windows `LocalService` / Linux 非 root `remoteops`），并配套按需最小授权脚本。
- **凭据留在本地**：AI 客户端、大模型 Key 与操作凭据全部留在运维人员本机，无需配置到客户现场主机。
- **AI + 人工双通道协同**：AI 通过本地 STDIO MCP 自主读日志、查库、传文件（支持 Linux 可执行位与最长 600s 命令预算）、在 Windows 交互式 Agent 上安全看图与操控界面；工程师也可随时通过 `RemoteOps.Desktop` 接入现场 Windows 实时桌面（默认观察模式，按需接管键鼠）。
- **工具中心（Tool Center）加持**：Relay 集中托管并下发经 SHA-256 校验的静态原生小工具（如 [RemoteOps-Tools](https://github.com/schneelolz/RemoteOps-Tools) 的 `db-query`、`host-diag` 支持 Windows x64 与 Linux x86_64，以及 Windows 交互桌面上的受控浏览器工具），失败时自动回退常规 Shell，兼顾效率与兜底能力。

```mermaid
flowchart LR
    AI[AI 客户端: Codex / Claude / Antigravity] --> MCP[本机 STDIO MCP / Controller]
    Human[工程师] -->|审批、接管、停止| MCP
    Human -->|公版人工运维端| Relay
    MCP -->|加密操作请求| Relay[自托管 Relay + Vue 管理台 + 工具中心]
    Relay --> Agent[现场 RemoteOps Agent]
    Agent -->|主动出站 TLS| Relay
    Agent --> Target[Windows / Linux / SSH / 串口 / Tool Center]
```

---

## 界面预览

<table>
  <tr>
    <td width="50%" align="center">
      <img src="docs/design/agent-ui-refresh/zh-dark.png" alt="RemoteOps 现场 Agent 深色界面" width="100%" />
      <br /><sub><b>现场 Agent 端</b>：一键生成 9 位临时控制码，实时展示连接状态与授权能力</sub>
    </td>
    <td width="50%" align="center">
      <img src="docs/design/agent-ui-refresh/logs-dark.png" alt="RemoteOps 实时审计日志抽屉" width="100%" />
      <br /><sub><b>透明实时日志</b>：每条远端命令与执行结果在现场端即时可见、可随时停止</sub>
    </td>
  </tr>
</table>

---

## 核心能力矩阵

| 能力维度 | 关键特性 |
|---|---|
| **AI 运维接入（MCP）** | 通过本地 STDIO MCP 接入 Codex、Claude、Antigravity 等客户端；支持一次性设置码自动登记、全局操作指引（`global_guide`）动态下发与可选本机安全确认弹窗兜底 |
| **多端系统与Shell** | Windows（CMD / Windows PowerShell / PowerShell 7）与 Ubuntu Headless（`/bin/sh`）一次性或持久 Shell，完整 UTF-8 流式输出、支持 1–600s 可配超时与 4 MiB 首尾截断保护 |
| **工具中心（Tool Center）** | Relay 集中管理、SHA-256 校验与按需下发原生小工具（[RemoteOps-Tools](https://github.com/schneelolz/RemoteOps-Tools) 的 `db-query`、`host-diag` 支持 Windows / Linux；`agent-browser`、`playwright-mcp` 适用于 Windows 交互桌面），自带失败回退 PowerShell/CLI 规则 |
| **文件、SSH 与串口** | 受限 `transfer_root` 内的安全分块上传/下载与哈希校验（单文件上限 16 GiB、Linux 可选 `executable` 执行位）；支持跳板连接内网 SSH 设备与物理串口设备 |
| **AI 桌面操控与人工远程运维** | Windows 交互式 Agent 支持 AI 看图（标准 MCP 图片块 + UIA 树）与受控桌面操作（`focus_window`/`invoke_control`/`type_text`/`send_input`），并配套 `RemoteOps.Desktop` 人工协同实时桌面（Windows x64 / macOS，局域网直连或中继、双向剪贴板与 macOS VideoToolbox 硬件解码）；服务与 Linux 无界面端严格禁用图形能力 |
| **安全与审批边界** | 多级控制模式（`readonly` / `step_by_step` / `full_access` / `external_approval`）、高风险操作确认、双端按需最小授权脚本、Session / Owner 隔离、TLS 信任校验与脱敏审计日志 |

---

## 典型实战场景

1. **老服务器 → 新服务器零脚本迁移**：同时给 AI 两个主机的控制码，AI 自动在旧机导出 Docker 镜像、配置与数据卷，传到新机拉起服务并做健康检查，人工只需把关关键确认。
2. **免 PowerShell 转义直连查库**：通过工具中心下发 `db-query`（Windows/Linux 静态单文件），绕过 Windows PowerShell 引号/`$` 转义坑与 ODBC 驱动缺失问题，直接用结构化 JSON-RPC 查 PostgreSQL / SQL Server；若遇老版本或平台未登记，自动回退 `sqlcmd`/`psql` 继续排障。
3. **跨网段设备与串口联合排障**：把现场电脑作为跳板，让 AI 在受控范围内通过只读命令与串口查询交换机、工控机或内网服务器状态。

---

## 当前支持范围

| 组件 | 当前范围 | 状态 |
|---|---|---|
| **Windows Agent** | Windows x64 CLI / GUI / Windows Service | 核心测试通过；Windows 原生构建与实机回归持续完善 |
| **Linux Agent** | Ubuntu 24.04 x86_64 CLI / `systemd` | 原生构建、50 项隔离全链路测试与服务生命周期验收通过 |
| **Relay & 管理台** | Linux x64 + Docker + 独立 Vue 前端（`relay-admin`） | 核心与三机链路验收通过 |
| **人工运维端（Desktop）** | Windows x64、macOS（Apple Silicon / Intel） | Windows 原生及 macOS（VideoToolbox 解码、Keychain、双向剪贴板与键位映射）打包与 CI 验证 |
| **Controller / MCP** | Windows x64、Apple Silicon macOS | Mac 本机 MCP 安装及 Linux 连接已验证；Windows 由原生 CI 验证 |
| **设备与工具生态** | Windows、Linux、SSH、串口、Tool Center | 本地回归与 Linux PTY 串口测试通过；工具中心支持 Windows/Linux 原生包 |

各组件独立版本以对应 `Cargo.toml` 为准，可在根目录执行 `cargo metadata --no-deps --format-version 1` 查看。历史验收记录见 [项目状态](docs/PROJECT_STATUS.md)。

---

## 快速开始

完整参数、证书配置、备份与排障请参阅 [文档中心](docs/README.md)。

### 1. 部署自托管 Relay（含 Vue 管理控制台）

```bash
cp deploy/relay/.env.example deploy/relay/.env
# 启动前请编辑 deploy/relay/.env：
# - REMOTEOPS_TLS_SANS：你的 Relay 域名或 IP
# - REMOTEOPS_ADMIN_TOKEN：至少 32 字节随机 ASCII（短值或占位值会被启动校验拒绝）
# - REMOTEOPS_ADMIN_PASSWORD：至少 12 位非弱口令
# - REMOTEOPS_CONTROLLER_OWNER_ID：非全零 UUID v4
npm --prefix relay-admin ci --ignore-scripts
npm --prefix relay-admin run build
docker compose --env-file deploy/relay/.env -f deploy/relay/docker-compose.yml config --quiet
docker compose --env-file deploy/relay/.env -f deploy/relay/docker-compose.yml up -d --build
curl --fail http://127.0.0.1:18080/health
```

> 详细说明见 [Relay 部署说明](docs/Relay部署说明.md) 与 [独立前端部署](deploy/relay-admin/README.md)。请勿将 `.env`、Token、私钥或真实控制码提交到 Git。

### 2. 启动现场 Agent

- **Windows x64**：运行 Agent GUI 或 CLI 并填入 Relay 地址，窗口将显示 9 位临时控制码与连接状态。
- **Ubuntu 24.04 x86_64**：解压 Linux 发布包后执行：

```bash
sha256sum -c SHA256SUMS
cp agent-config.example.json agent-config.json
# 编辑 agent-config.json 填写真实 Relay 地址（公网 CA 保留 ca_cert: null）
sudo ./install-remoteops-agent.sh "$PWD/agent-config.json"
sudo ./status-remoteops-agent.sh --pairing
```

服务以专用低权限用户运行，支持开机自启与 `journald` 日志；详细升级与卸载见 [Linux 部署说明](deploy/agent-service/linux/README.md)。

### 3. 安装本机 MCP

使用管理员在 Relay 后台签发的一次性设置码登记本机 MCP，重启 AI 客户端后在 `/mcp` 中确认状态。详见 [一次性安装配置](docs/mcp-one-time-setup.md) 与 [macOS MCP 接入说明](docs/macOSMCP接入说明.md)。

### 4. 开始使用（只读验证示例）

```text
使用 RemoteOps 配对现场客户机，控制码是 482-915-307。
```

```text
列出当前远程连接，检查现场主机的 IPv4、默认网关和 DNS，并优先查看工具中心是否有可用的数据库诊断工具（只读模式）。
```

---

## 仓库结构

```text
RemoteOps/
├── crates/         # 共享核心库：领域模型、协议、会话、策略、审计、工具中心、SSH/串口、AI 接入
├── apps/           # 各端应用：Agent GUI/CLI/Service、RemoteOps.Desktop、RemoteOpsBridge、Controller GUI/CLI、MCP Server、Relay
├── autopilot/      # Autopilot 核心引擎与 SQLite 持久化（MIT OR Apache-2.0）、RemoteOps 适配器、无头 Worker 与 HTTP/SSE 服务端（AGPL-3.0-only）
├── relay-admin/    # 独立 Vue 管理控制台源码
├── deploy/         # Docker Compose、Relay 配置模板、Linux systemd 安装脚本与 Skill 源码
├── scripts/        # 构建、签名、打包与全链路验收脚本
├── tests/          # 独立集成测试与 MCP 冒烟测试
└── docs/           # 架构、安全、部署与验收文档中心
```

模块边界见 [架构说明](docs/ARCHITECTURE.md)，代码审查与演进记录见 [代码审查报告](docs/CODE_REVIEW.md)。

---

## 构建与验证

```powershell
cargo fmt --all -- --check
cargo check --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
.\scripts\Test-Documentation.ps1
```

构建发布资产（Windows）与 Linux Agent 原生构建：

```powershell
.\scripts\Build-Release.ps1
```

```bash
bash scripts/Build-LinuxAgent.sh
cargo build --locked -p remoteops-relay -p remoteops-controller-mcp
python3 scripts/Test-LinuxAgentE2E.py --output artifacts/acceptance/linux-e2e.json
```

构建 macOS 人工运维端（支持 Apple Silicon 与 Intel，需 .NET 10 SDK 与 Xcode Command Line Tools）：

```bash
bash scripts/Build-MacosDesktop.sh
# 指定 Intel 架构：REMOTEOPS_MACOS_ARCH=x86_64 bash scripts/Build-MacosDesktop.sh
```

---

## 文档导航

- [文档中心](docs/README.md) · [安全模型](docs/安全模型.md) · [RemoteOps MCP 使用手册](docs/RemoteOpsMCP使用手册.md)
- [部署与三机验收手册](docs/部署与三机验收手册.md) · [Linux 验收报告](docs/LinuxHeadless验收报告.md) · [发布与产物说明](docs/发布与产物说明.md)
- [独立前端部署](deploy/relay-admin/README.md) · [Relay 部署说明](docs/Relay部署说明.md)
- [项目状态](docs/PROJECT_STATUS.md) · [路线图](docs/ROADMAP.md) · [贡献指南](CONTRIBUTING.md) · [安全报告](SECURITY.md)

---

## 许可证

RemoteOps 基于 [AGPL-3.0-only](LICENSE) 开源。项目保持自托管与供应商中立；接入第三方 AI 或视觉服务时，请单独核对对应许可条款。

Autopilot 核心与持久化目录 [`autopilot/core`](autopilot/core/README.md) 与 [`autopilot/adapters/sqlite`](autopilot/adapters/sqlite/README.md) 独立采用 `MIT OR Apache-2.0` 双许可并保持零 AGPL 依赖边界；绑定 RemoteOps 的 [`autopilot/adapters/remoteops`](autopilot/adapters/remoteops/README.md)、[`autopilot/worker`](autopilot/worker/README.md) 与 [`autopilot/server`](autopilot/server/README.md) 继承根目录 `AGPL-3.0-only` 许可证。
