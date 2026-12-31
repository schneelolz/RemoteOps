# 项目状态

更新时间：2026-12-31

## 当前基线

- 项目：RemoteOps
- 已有公开预发布：GitHub Release `v0.2.0-preview.48`；当前处于 `v0.2.0-preview.51` 公开 Release 准备阶段
- 协议版本：主线线协议 `v20`，Relay 兼容 `v17..=22`（`v17` 旧自动签码兼容、`v20` 主线能力、`v21` 专用测试控制码扩展、`v22` RemoteOpsBridge 扩展）
- 现场端：Windows x64 Agent（CLI / GUI / Windows Service / 原生 Win32 宿主）、Ubuntu 24.04 x86_64 Linux Headless Agent（systemd）、独立进程 `RemoteOpsBridge`
- Relay 与管理台：Linux x64 + Docker（`remoteops-relay` 与独立 Vue 3 `relay-admin` 容器）
- 工程师控制端：Windows x64 / Apple Silicon macOS Codex MCP、Windows Controller CLI / GUI、Windows x64 / macOS（Apple Silicon / Intel）人工运维端 `RemoteOps.Desktop`

### 当前源码组件版本

| 组件 | 当前源码版本 | 说明 |
| --- | --- | --- |
| `remoteops-agent` | `0.2.0-preview.51` | 现场 Agent 核心与 CLI |
| `remoteops-controller-mcp` | `0.2.0-preview.45` | 本地 STDIO MCP Server（默认 57 项工具，含测试 UI 共 59 项） |
| `remoteops-relay` | `0.2.0-preview.40` | TLS 中继、权限权威与管理 API |
| `remoteops-agent-gui` | `0.2.0-preview.39` | Windows 现场被控端遗留 egui GUI（可选构建） |
| `remoteops-agent-service` | `0.2.0-preview.19` | Windows / Linux 无界面服务宿主 |
| `remoteops-controller-gui` | `0.2.0-preview.12` | 控制端桌面 GUI |
| `remoteops-controller-cli` | `0.2.0-preview.9` | 控制端 CLI |
| `remoteops-protocol` | `0.2.0-preview.11` | 线协议 `v20`（兼容 `v17..=22`） |
| `relay-admin` | `0.1.12` | Vue 3 中英双语独立管理台前端 |
| `remoteops` Skill | `0.1.13` | 独立版本与发布体系（唯一源码 `deploy/skills/remoteops`） |
| `RemoteOps.Desktop` | `0.1.0-preview.24` | Windows / macOS 中英双语人工协同远程桌面运维端 |
| `remoteops-agent-native-prototype` | `0.5.9` | Windows 默认轻量原生 Win32 宿主 |
| `remoteops-bridge` | `0.1.2` | 独立宿主隔离桥接程序（协议 `v22`） |

公开版本以实际 GitHub Release 为准；上述源码版本反映当前仓库最新基线，不自动等同于已创建的公开 Release 或已部署环境。迁移前 `4.x` 属于早期内部开发历史。

## 已落地能力

- **架构与安全底座**：Rust Workspace 按核心类库与表现层壳子组织（`crates`、`apps`、`tests`、`deploy`、`scripts`、`docs`）；Agent 仅主动出站连接 Relay，不监听客户公网入站端口；同一 Agent Session 只允许单个 `ControllerOwnerId`，Human 与 AI 作为同 Owner 的不同角色协同。
- **TLS 信任与身份恢复**：支持公网系统可信根、显式 CA PEM 和人工核对固定 SHA-256 指纹；Relay 恢复后 Agent 使用恢复令牌续租并保持同次运行控制码，在途写操作与审批不自动重放。
- **权威权限状态与控制模式**：Relay 按会话与双方连接代次保存有效控制状态，默认逐项确认；支持 MCP 授权（空闲一小时滑动到期）、现场临时授权和默认完全控制偏好（手动撤销抑制本次运行后续自动授权）；底层 `ControllerApproved`、策略分类、路径边界与审计校验持续生效。
- **MCP 一次性设置码接入与 57 项默认工具（含测试 UI 共 59 项）**：管理台签发默认 24 小时一次性安装码/设置文件，安装器兑换独立客户端凭据并存入 Windows Credential Manager 或 macOS Keychain，支持独立改名与撤销；MCP 默认提供 57 项结构化工具（启用 `--enable-test-ui` 后共 59 项），覆盖连接配对、Shell、文件、进程/服务/电源、SSH、串口、TCP 转发、视觉观察与图形操控、工具中心与桥接业务查询。
- **独立 Skill 发布体系**：`remoteops` Skill（`0.1.13`）以 `deploy/skills/remoteops` 为唯一源码，独立版本、独立安装/升级/卸载与摘要校验；MCP 安装与升级不覆盖或删除独立 Skill。
- **Ubuntu 24.04 x86_64 Linux Headless Agent**：提供原生构建脚本、systemd 服务部署模板及端到端验收链路，支持无界面常驻与受控远程运维。
- **Vue 3 中英双语 Relay Admin 管理台**：独立容器镜像 `remoteops-relay-admin`（`0.1.12`）与 Relay 后端前后端分离，提供会话概览、MCP 接入管理、门户主体/资产管理、工具中心、全局指引、客户端公告和 TCP 转发策略管理，支持中英双语切换。
- **中继工具中心与使用统计/反馈**：集中 SQLite 目录与分块包托管（默认关闭、独立 `tool_management` 授权），支持通用 CLI、STDIO MCP 和显式浏览器适配，记录使用统计与工具问题反馈（`report_tool_issue`）。
- **全局指引与客户端版本公告**：管理员可在 Relay 后台维护全局操作指引与客户端版本公告，随已认证连接下发至 MCP/控制端。
- **受控固定白名单 TCP 转发 v2**：仅允许管理员策略白名单内的明确目标主机/网段与端口，支持连接数预算、流量背压、状态查询（`list_tcp_forwards`）和独立关闭（`close_tcp_forward`），拒绝回环与元数据网段逃逸。
- **Shell、文件与 SSH 能力**：统一处理 CMD / Windows PowerShell 5.1 / PowerShell 7 中文 UTF-8 与无控制台黑框；支持 1 MiB 分块、16 GiB 单文件上限、超过 1 GiB 提前确认与可恢复原子提交的文件传输；Windows 密码 SSH 已全面切换至进程内纯 Rust `russh` 原生引擎（不再依赖外部 `plink.exe` / `ssh-keyscan.exe` / `remoteops-ssh-askpass.exe`），密码仅由控制端本机安全窗口输入并经 HPKE 端到端加密。
- **串口批量执行与脱敏**：支持串口枚举、打开、只读查询、结构化批量执行（`run_serial_batch`）、分页处理、写入审批与输出脱敏。
- **人工协同远程桌面通道**：Windows x64 / macOS 人工运维端 `RemoteOps.Desktop`（`0.1.0-preview.24`）支持中英双语切换（非中文系统默认英文），通过现场控制码配对，默认观察模式、工具栏显式切控；Windows 端自动模式优先局域网直连，直连不可用时经 MiniRTC/TURN 中继，UDP 中断可在同一窗口回退 TCP；macOS 端支持 VideoToolbox 硬件解码、Keychain 凭据存储、双向剪贴板与 `Command` 键位适配；人工观察/控制与 AI 通道保持明确权限隔离。
- **Windows UIA / 视觉观察、桌面操控与单次浏览器凭据填充**：内置进程内 C++17 Win32/COM UIA/WIC 视觉后端（`remoteops-visual 0.2.0-preview.7`），提供 `desktop_capabilities`、`observe_window`（返回标准 MCP 图片块与 UIA 树，支持多屏 `display_id`）、`focus_window`、`wait_for_visual_state`、`invoke_control`（支持 10 种 UIA 语义动作并与 CrossDesk 无缝分流）、`type_text`（非密码框支持 Unicode `SendInput` 兜底）、`send_input`（支持 16 步 OLE 拖拽、坐标鼠标、扩展快捷键与非密码焦点文本输入）、`stop_visual_session` 等受控桌面能力与交互桌面/会话安全门禁，并支持 `fill_browser_password` 单次浏览器凭据安全填充（凭据不进入对话与日志）。
- **公共底座、薄产品与 RemoteOpsBridge**：提供 `remoteops-product` / `remoteops-build` 公共底座接口、门户受管接入 API v1 以及独立进程 `RemoteOpsBridge`（协议 `v22`）。
- **工程与发布门禁**：GitHub Actions 覆盖 Rust 格式化、严格 Clippy、跨平台构建、Markdown 零断链检查、Gitleaks 秘密扫描、许可证/依赖清单生成与 SHA-256 资产复算。

## 当前不包含

- macOS 被控端 Agent。
- 非 Ubuntu Linux 发行版官方包（以及 Linux ARM64 官方包）。
- Intel Mac 或 Universal Binary MCP。
- 维护者运营的公共托管 Relay。
- 无约束任意代理、SOCKS、反向隧道或网段扫描。
- 多租户商业 SaaS 控制面。
- 跨 MCP / Codex 进程重启的已配对目标自动持久化。

## 下一次公开发布前门禁

1. 确认秘密扫描（含 `.gitleaks.toml` 自定义防泄露规则）与文档断链检查在干净工作区和 CI 全绿。
2. 在 GitHub Actions 干净检出环境中生成 Windows、Linux Agent、Linux Relay、Windows MCP、Apple Silicon macOS MCP、Apple Silicon macOS Desktop 与 `relay-admin` 完整产物并复算 SHA-256。
3. 在真实 Apple Silicon Mac 与低权限 Windows 账户复验安装、凭据存储、MCP 57 项默认工具发现（含测试 UI 共 59 项）及只读/审批链路。
4. 复核管理员环境下 Windows Agent Service（`LocalService`）与 Ubuntu 24.04 systemd Service 的安装、重启恢复与卸载边界。
5. 明确并披露 Windows Authenticode 与 macOS Developer ID / Notarization 签名状态。
6. 结合真实串口设备、交换机 SSH 与人工桌面通道，持续补充现场兼容性与回滚验收证据。

## 判断

RemoteOps 已从早期单平台原型演进为覆盖 Windows 与 Ubuntu Linux 被控端、前后端分离 Relay 管理台、57 项默认 MCP 工具（含测试 UI 共 59 项）、受控 TCP 转发、工具中心及人工协同远程桌面的完整自托管受控远程操作底座。公开 Release 仍坚持以干净 CI 产物、实机验收证据和显式安全边界为事实来源。
