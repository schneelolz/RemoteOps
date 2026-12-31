# 变更日志

本变更日志区分实际公开发布版本与未发布候选。重新分发的可执行程序独立递增组件版本；GitHub Release 发布前的内部构建不构成公开版本历史，必要的技术过程记录在项目状态和测试资料中。

## [0.2.0-preview.51] - 2026-12-31

- **组件与协议基线**：Agent `0.2.0-preview.51`、RemoteOps Desktop `0.1.0-preview.24`、Controller MCP `0.2.0-preview.45`、Relay `0.2.0-preview.40`、Windows 原生 Win32 宿主 `0.5.9`（`remoteops-agent-native-prototype`）、Agent GUI（遗留 egui）`0.2.0-preview.39`、Agent Service `0.2.0-preview.19`、RemoteOpsBridge `0.1.2`、Controller GUI `0.2.0-preview.12`、Controller CLI `0.2.0-preview.9`、Credential Prompt `0.2.0-preview.9`、Relay Admin `0.1.12`、独立 Skill `0.1.13`，线协议保持 `v20`（兼容 `v17..=22`）。
- **纯 Rust 原生 SSH 引擎（`russh 0.67.1`）**：
  - Windows 端 SSH 主机指纹扫描（`--ssh-key-scan`）与认证执行全面迁移至进程内纯 Rust `russh` 引擎（`remoteops-device 0.2.0-preview.8`），不再依赖或随包打包外部 `plink.exe`、`ssh-keyscan.exe`、`libcrypto.dll` 与 `remoteops-ssh-askpass.exe`，继续保留严格 `known_hosts` 指纹核验与 HPKE 端到端加密密码传递，并完成真实 Linux 服务器与 H3C 核心交换机实机验证。
- **进程内 C++17 Win32/COM UIA/WIC 视觉引擎与默认轻量 Win32 宿主**：
  - 新增进程内 C++17 Win32/COM UIA/WIC 视觉后端（`remoteops-visual 0.2.0-preview.7`），修复视觉探测与响应截断、消除重复 `OutputChunk`，升级拖拽为 16 步 OLE `SendInput`，并补齐 Win32 诊断日志（`remoteops-agent-desktop-host 0.3.7`）。
  - Windows 正式构建默认输出轻量原生 Win32 宿主（`remoteops-agent-native-prototype 0.5.9`），遗留 egui 版本保留源码并改为显式可选（`-IncludeLegacyEgui`）。
- **Portal 门户断线宽限期与 `RemoteOpsBridge 0.1.2` 修复**：
  - Relay（`0.2.0-preview.40`）新增 Portal 断线宽限期与僵尸连接回收保护，补齐门户状态与并发回收测试。
  - `remoteops-bridge` 升级至 `0.1.2`：宿主机业务错误改为安全白名单透传（`host_business_error:<code>`，非法或超长消息回退 `host_rejected`），并在 `AgentEvent::LeaseRenewed` 续期更新后同步推送最新状态给宿主。
- **依赖与安全更新**：
  - 升级 `zbus` 至 `5.19.2`、`zvariant` 至 `5.15.2`（修复 `RUSTSEC-2026-0740` / `RUSTSEC-2026-0741`）；同步升级 `hono` 至 `4.13.28`（测试夹具安全补丁）、`regex` 至 `1.13.2`、`rcgen` 至 `0.14.12`、`schemars` 至 `1.2.3` 与 `actions/setup-node` 至 `7.2.0`。

## [0.2.0-preview.48] - 2026-12-29

- **组件与协议基线**：Agent `0.2.0-preview.48`、RemoteOps Desktop `0.1.0-preview.24`、Controller MCP `0.2.0-preview.42`、Relay `0.2.0-preview.39`、Agent GUI `0.2.0-preview.38`、Agent Service `0.2.0-preview.19`、Controller GUI `0.2.0-preview.12`、Controller CLI `0.2.0-preview.9`、Credential Prompt `0.2.0-preview.9`、Relay Admin `0.1.12`、独立 Skill `0.1.13`，线协议保持 `v20`（兼容 `v17..=22`）。
- **人工远程桌面客户端中英双语界面（`RemoteOps.Desktop 0.1.0-preview.24`）**：
  - 为 Windows x64 与 Apple Silicon macOS 的 `RemoteOps.Desktop` 补齐完整英文/中文界面与运行时切换（非中文系统默认英文、支持 `REMOTEOPS_LANG` 覆盖并持久化语言偏好，同步英文映射原生状态与路由提示，不改变底层协议与媒体通道）。
- **MCP 延迟连接与公开展示文档**：
  - `remoteops-controller-mcp` 新增 `--lazy-connect` 参数，支持无 Relay 凭据/离线环境下直接响应 `initialize` 与 `tools/list`，便于工具发现与 Glama 等 MCP 注册表校验。
  - 中英文首页 README 嵌入 19 秒真实界面操作演示动图（`assets/remoteops-demo.webp`）及 Release / 平台 / Rust / Glama 徽章。
- **依赖安全更新**：
  - 升级 `zbus` 至 `5.19.1`（修复 `RUSTSEC-2026-0724` / `GHSA-pw6x-mf6v-82h4`）。

## [0.2.0-preview.47] - 2026-12-27

- **组件与协议基线**：Agent `0.2.0-preview.47`、RemoteOps Desktop `0.1.0-preview.23`、Controller MCP `0.2.0-preview.42`、Relay `0.2.0-preview.39`、Agent GUI `0.2.0-preview.38`、Agent Service `0.2.0-preview.19`、Controller GUI `0.2.0-preview.12`、Controller CLI `0.2.0-preview.9`、Credential Prompt `0.2.0-preview.9`、Relay Admin `0.1.12`、独立 Skill `0.1.13`，线协议保持 `v20`（兼容 `v17..=22`）。
- **Apple Silicon macOS 原生人工远程桌面客户端（`RemoteOps-Desktop-macOS-arm64`）**：
  - 合入 Apple Silicon macOS 原生人工远程桌面客户端（`RemoteOps.Desktop 0.1.0-preview.23`），完善 macOS 剪贴板同步（`clipboard_macos.mm`）、Command/Option 键位适配、VideoToolbox 硬件解码以及 macOS/Windows 人工运维端应用图标。
  - 打通 macOS 人工运维端打包（`Build-MacosDesktop.sh`）、`.app` 包与原生 ABI 校验（`Test-MacosDesktopBundle.py`）、Mach-O `@rpath` 路径脱敏及 GitHub Release 自动组装发布，随本次 Release 正式产出 `RemoteOps-Desktop-macOS-arm64-0.2.0-preview.47.zip`（全套 6 个归档 + `SHA256SUMS.txt` 共 7 项资产）。

## [0.2.0-preview.46] - 2026-12-27

- **组件与协议基线**：Agent `0.2.0-preview.46`、Controller MCP `0.2.0-preview.42`、Relay `0.2.0-preview.39`、Agent GUI `0.2.0-preview.38`、Agent Service `0.2.0-preview.19`、Controller GUI `0.2.0-preview.12`、Controller CLI `0.2.0-preview.9`、Credential Prompt `0.2.0-preview.9`、Relay Admin `0.1.12`、独立 Skill `0.1.13`，线协议保持 `v20`（兼容 `v17..=22`）。
- **AI 原生桌面视觉观察与图形操控**：
  - `observe_window` 返回标准 MCP `image/png` 图片块，剥离 JSON 中重复的原始 Base64（保留 `screenshot_delivered_as_image`、`screenshot_bytes`、`screenshot_sha256`、`screenshot_scale_percent` 元信息），超大屏按长边 ≤1600px 等比缩放防止撑爆客户端上下文，支持多屏 `display_id`。
  - 新增 `focus_window` 前置激活窗口；扩展 `invoke_control` 至 10 种 UIA 语义动作并与 CrossDesk 兼容分流；`type_text` 对非密码可聚焦控件自动回退 Win32 Unicode `SendInput` 并复检焦点与 `IsPassword=false`、拒绝控制字符；`send_input` 支持扩展组合键与 `text:<Unicode>`。
  - Windows 采集脚本启用 Per-Monitor-V2 DPI 感知读取真实物理分辨率与显示器 DPI；冷启动 `visual_probe_pending` 等待窗口延长至 15 秒并在连接输出区分 `initializing`/`ready`/`unavailable`；视觉 MCP 工具 Schema 与 `MCP_BASELINE` 调整为英文优先。
- **跨机远程调试闭环与超时对齐**：
  - `run_command` 支持 `timeout_secs`（1–600s），大输出采用 UTF-8 字符边界安全的 2 MiB + 2 MiB 头尾截断且不误杀持久 Shell 进程；对齐 MCP、Relay、Agent 与 Tool Center 超时预算。
  - `upload_file` 新增可选 `executable` 标志（Unix 下安全赋予可执行位，防路径穿越与符号链接攻击）。
- **双端最小授权助手与确认弹窗安全加固**：
  - Linux `install-remoteops-agent.sh` 新增 `--allow-journal` 与 `--allow-restart-services`（polkit 规则严格 fail-closed 校检服务名与动词）；`uninstall-remoteops-agent.sh` 清理 `systemd-journal` 组成员。
  - Windows 新增 `Grant-RemoteOpsServiceScope.ps1` 最小授权脚本（含高危系统/用户/Agent 目录黑名单，采用仅 DACL 精确 ACE 授予与 `-Revoke` 精确撤回，兼容 PowerShell 5.1/7，不误删既有 `LocalService` ACL）。
  - 新增可选 `--native-confirm-fallback` 本机确认弹窗；macOS `full_session` 默认聚焦取消按钮并清除授权键快捷回车，且配合父进程/超时看门狗与 MCP 断线/急停取消联动防止僵尸弹窗。
- **公开发布隐私与演示数据清理**：全仓清除历史定制品牌/产品标识与 `relay-admin` 中 `fast-transfer` 演示占位项，对齐独立 Skill `0.1.13`（`minimum_mcp_version: 0.2.0-preview.42`）、`PROJECT_STATUS.md` 与双语 README `.env` 安全门槛说明。

## [0.2.0-preview.45] - 2026-12-25

- **组件与协议基线**：Agent `0.2.0-preview.45`、Controller MCP `0.2.0-preview.41`、Relay `0.2.0-preview.38`、Agent GUI `0.2.0-preview.37`、Agent Service `0.2.0-preview.18`、Controller GUI `0.2.0-preview.11`、Relay Admin `0.1.11`、独立 Skill `0.1.12`，线协议升级至 `v20`（兼容 `v17..=22`）。
- **核心能力演进**：新增独立前后端分离的 Vue 3 中英双语 Relay 管理控制台（`relay-admin`）、中继工具中心（Tool Center：SHA-256 校验、按需分块下发、遥测统计与问题反馈）、全局指引（`global_guide`）与版本公告热管理、受控固定白名单 TCP 转发 v2、串口批量执行与脱敏、人工协同远程桌面通道与 Windows UIA/浏览器凭据单次填充、MCP 一次性设置码接入与 58 项结构化工具。
- **公开发布前安全与强壮性加固**：
  - 双端急停补齐清理 TCP 转发、`visual_provider` 子进程、实时桌面、降回只读、清理待审批并向等待中的控制端返回 `emergency_stopped` 错误帧；补齐 `CancelRequest` 会话归属校验与 AI 绑定撤销中止在途任务。
  - 标准/开源版 MCP `set_control_mode(full_access)` 统一要求人工确认；Agent 与策略层补齐本地只读二次拦截（含阻断只读模式下继续分块上传）；Relay 权限修订号统一走全局递增器消除碰撞；`ExternalApproval` 强化 `approval_id` 校验。
  - Windows 服务收紧 `agent-config.json` 为 `LocalService` 只读权限、补齐 `sc.exe failureflag 1` 与原子状态文件替换；Linux `--check-config` 增加实际写权限探针与 CA PEM 解析校验。
  - 审计脱敏补齐 JSON 引号键值、`secret`/`pwd`、独立 `Bearer`、无用户名 URI 与截断私钥；控制端审计对 `VisualTypeText`/`QueryHostCapability`/文件路径脱敏落盘；含令牌的协议结构体手写脱敏 `Debug`；Relay 状态文件在 Unix 下原子 `0600` 创建。
- **英文体验与文档收尾**：切换英文默认 `README.md` 并保留 `README.zh-CN.md`；补齐 Controller GUI 9 处缺失 i18n Key、修复 Agent GUI 560px 弹窗在 500×375 固定窗裁切及按钮溢出；Agent 实时操作日志与高频状态支持中英双语；`relay-admin` 升级 `vite@7.3.8`（0 audit 漏洞）并完整上线中英双语切换；对齐 `docs/PROJECT_STATUS.md`、`docs/ROADMAP.md` 与 `deploy/relay` 配置基线，补强 `.gitleaks.toml`。

## [0.2.0-preview.7] - Technical Preview

- 发布 Windows Agent CLI、Service、GUI、SSH askpass、Linux Agent/Service、Linux Relay、Windows MCP 和 macOS MCP 产物。
- Windows Agent GUI 使用 `0.2.0-preview.9` 内部 GUI 版本，协议保持 `v14`。
- 本版本面向开发者和受控试点，不建议用于关键生产环境。

## [0.2.0-preview.6] - 待发布候选

- 重做 Windows Agent GUI 品牌与运行页：新增 RemoteOps Shield + Terminal 标识、Windows 应用图标、连接详情入口、可用能力状态和按连接状态变化的退出/停止文案。
- 增加 Ubuntu 24.04 x86_64 Headless Agent、systemd 宿主、安装/卸载/状态脚本和带许可证、哈希清单的发布包。
- Linux 进程与服务查询使用结构化输出，支持 POSIX Shell、低权限运行、SIGTERM/SIGINT 清理和安全的短期配对状态文件。
- Controller 事件历史游标在 Agent 重启后保持单调，避免增量输出丢失；线协议保持 v14。
- macOS MCP 安装器修复 JSON/plutil 写入，并保留现有全局审批配置。
- 此版本为本地验收候选；未创建公开 Release。详见 Linux 验收报告。

## [未发布]

- Relay `0.2.0-preview.10` 增加管理员主体/资产查询、白名单增删和同 Owner 资产迁移，保留原门户凭据及 Agent 登记身份；事务撤销旧邀请、连接与恢复资格，按目标清理运行态，并提供修订校验、持久幂等、审计及未完成操作恢复。门户数据库自动从 v1 升级至 v2；HTTP 业务 v1 和线协议 18 保持，Agent/MCP 无需随本次功能更新。

- Relay `0.2.0-preview.9` 增加默认开启的「允许旧 Token 客户端接入」持久开关，关闭时断开旧 AI Token 连接并拒绝重连，独立凭据和 Human 不受影响；设置记录与已注册客户端支持同步修改名称。
- MCP `0.2.0-preview.16` 的 Windows/macOS 安装器只接受设置码或设置文件，移除新安装的 Token 路径；已安装的旧 MCP 可在 Relay 兼容开关开启时继续使用原 Token。

- 准备首个 GitHub Technical Preview。
- 当前源码候选版本为 `0.2.0-preview.6`，尚未创建公开 Release；此前内部构建和现场复测不构成公开版本历史。
- 重做 Windows Agent GUI 日常运行页：采用 `520 × 410` 紧凑窗口，突出服务状态、临时控制码倒计时、工程师连接状态和能力摘要；技术运行信息移入高级设置，SSH 密码入口从 Agent GUI 移除。
- 线协议先升级到 v9，增加短时单次 Agent 入网码、可确认的 Controller 会话释放和同 Owner 新实例接管通知；随后升级到 v10，取消普通 Agent 首次连接所需的入网码和部署级注册 Token；v11 增加有状态分块文件传输、下载覆盖授权和完整文件校验；v13 增加 Agent 租约续期事件；当前 v14 将 SSH 密码改为控制端本机安全窗口输入和端到端加密。
- 公网 CA Agent 继续零证书配置；未知自签名证书由 GUI 在发送 RemoteOps 凭据前展示 SHA-256 指纹，经独立渠道核对后可仅本次继续或固定保存，无界面 CLI/Service 仍需预置 CA 或已核对指纹。
- 修复 Codex 接受 MCP 授权后完全控制仍未生效的问题：配对默认逐项确认，完全控制只通过 `set_control_mode` 的 Codex 工具授权开启，不再嵌套确认；Agent 端没有授权按钮。
- 修复 Agent 永久拒绝 SSH 修改命令的问题：网络设备只读命令继续免确认，其他 SSH 命令在只读模式下拒绝、默认逐项确认，完全控制下按 Relay 已验证授权执行。
- 修复旧 MCP 进程残留绑定导致无法断开或重新配对的问题；`close_connection` 仅在 Relay 确认解绑后成功，接管后的旧 MCP 会清理本地连接和自动恢复记录。
- 将受约束的 `appcmd list` 纳入只读查询，同时继续拒绝管理动作、管道、重定向和命令拼接；发布门禁新增 Windows、MCP 包目录和 ZIP 内 MCP 哈希一致性校验。
- Windows Agent GUI 移除会触发基础显示驱动反复重绘的悬停浮层，并把 WGPU 交换链调整为低延迟单帧队列；高频系统命令改为直接隐藏启动，减少 PowerShell/CMD 窗口闪现。
- MCP 与 CLI 文件传输改用 1 MiB 分块，单文件上限提升到 16 GiB；超过 1 GiB 时在读取、哈希和发送前单独确认，上传和下载覆盖通过同目录临时文件、分块及完整 SHA-256 校验和可恢复原子提交保护原文件。
- 修复 Human/AI 权限状态互相覆盖和 Agent GUI 本地 FullAccess 失效问题；MCP、CLI、GUI 与 Relay 现在显示并执行一致的有效权限，人工接管只在接管期间把 AI 降为只读。
- 新增 MCP `close_shell`；持久 Shell 执行 `exit` 后不再误报失败。CMD、Windows PowerShell 5.1 和 PowerShell 7 的一次性与持久子进程统一隐藏窗口，并规范 UTF-8 中文输出及 ANSI 清理。
- 修复持久 Windows PowerShell 5.1 和 PowerShell 7 每条命令落入子作用域、导致普通变量与函数不能跨命令保留的问题，并补充双版本回归测试。
- 修复 Windows PowerShell 5.1 下正式构建、发布门禁和 MCP 安装脚本的编码与旧 .NET API 兼容问题；旧式 granular 审批配置可迁移为当前 Codex 内联语法，并保留空行及其他配置段。
- 修复 Relay 紧急停止授权顺序、管理台动态 HTML 转义、管理密码 Argon2id 迁移、管理登录限速及跨平台 Clippy 门禁。

## [0.2.0-preview.5] - 未发布

### 安全与质量修复

- 线协议升级到 v14；Agent 每个进程生成临时 HPKE 密钥，SSH 密码使用 X25519-HKDF-SHA256 与 ChaCha20-Poly1305 绑定精确会话、目标和命令后加密。
- MCP `run_ssh` 通过 Windows/macOS 本机安全窗口直接获取密码，工具参数、对话和审计不再接收密码；可显式在 MCP 内存中固定缓存十分钟。
- 移除独立凭据注入操作和 Agent 进程级密码仓库；Agent 解密密码后仅用于当前 SSH 请求，并拒绝加密载荷重放。

## [0.2.0-preview.4] - 未发布

### 安全与质量修复

- 线协议升级到 v13，新增 Agent 专用租约续期事件；现有管理 API 路径保持不变。
- SSH 密码改为 MCP 一次性注入，仅保存在 Agent 进程内存，不再由 GUI 管理或写入磁盘。

## [0.2.0-preview.1] - 历史候选，未发布

### 首个公开预览

- Windows x64 Agent CLI/GUI、可选 Agent Service、Controller CLI/GUI 和 Codex STDIO MCP。
- Linux x64 Docker Relay，Agent 通过主动出站 TLS 连接，不要求现场开放公网入站端口。
- Apple Silicon macOS MCP 安装包，可从 Mac 上的 Codex 通过 Relay 控制现有 Windows Agent。
- 受控 Shell、文件、系统、串口、SSH 和指定 TCP 能力。
- Agent 环境画像、三档权限、同 Owner 的 Human/AI 协作、TLS 配置和双语 GUI。
- 自托管部署、配置示例、测试脚本和安全边界说明。

### 首发前安全与兼容性收口

- 线协议升级到 v7；Agent 首次登记增加独立部署级注册 Token，Relay 不在内存快照或状态文件中留存该 Token，后续重连只使用恢复令牌。
- 持久 Shell 绑定实际 Shell 类型并保留可变状态，不能伪装成免确认只读；只读工具改为一次性 Shell，持久 Shell 命令统一走审批或完全控制路径。
- Agent 增加在途请求、持久 Shell、串口会话的全局和单 session 上限，并拒绝重复或近期完成的 `request_id` 重放。
- 下载默认创建新文件，覆盖需要显式 `--overwrite`；串口非 UTF-8 输出和敏感行在远端事件前脱敏。
- Relay 增加连接/握手/首帧/出站队列/Agent 登记和心跳限流，发布脚本补齐许可证、依赖清单、最终资产白名单和哈希门禁。

### 首发前内部修复

- Windows Agent GUI 保留 WGPU/DirectX 12 作为显式诊断选项；首发前根据基础显示驱动兼容性复测调整默认渲染器。
- 修复固定 Relay 叶证书指纹仍依赖本机 CA 根的问题，并增强 GUI 网络错误日志。
- MCP 与随包 `remoteops` skill 增加自然语言路由，用户提供 RemoteOps 控制码时优先配对并执行受控远程诊断。
- Windows STDIO MCP 使用无控制台窗口发布；Agent 的一次性和持久 Shell 调用避免弹出 PowerShell/CMD 黑框。
- Agent GUI 收紧主窗口和首次配置页布局，修复底部黑区，增加输入框高度，并在屏幕工作区居中启动。
- MCP 在 macOS 支持 `HOME` 下的 Codex 配置路径，审计与文件交换使用 `~/Library/Application Support/RemoteOps`。
- macOS 安装器使用 Keychain 保存 Controller Token，不把 Token 写入 Codex 配置、RemoteOps JSON、日志或安装包。
- Windows 正式发布产物静态链接 MSVC CRT，不要求现场机器另行安装 VC++ 运行库。
- 发布工作流强制校验 Git 标签与 Cargo 版本一致，将 Technical Preview 标记为 prerelease，并拒绝缺少许可证、依赖清单、哈希不一致或包含额外文件的发布资产。
