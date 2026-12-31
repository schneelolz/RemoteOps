# Agent GUI「静谧控制台 Quiet Console」方案 A+ 规范与方案 B 坑点备忘

本文档沉淀本次 `remoteops-agent-gui` 视觉重构（**静谧控制台 Quiet Console · 方案 A+**）的落地规范，并完整记录第二阶段候选项 **方案 B（无边框自绘一体化标题栏）** 基于 `egui 0.35.0`、`egui-winit 0.35.0`、`winit 0.30.13` 源码核实的 6 大实机坑点与验收清单，便于后续演进直接复用、避免重复踩坑。

---

## 一、静谧控制台（Quiet Console）方案 A+ 落地规范

### 1.1 设计原则与安全边界

- **只改呈现层，零业务逻辑改动**：远程连接状态机、权限判定、控制码复制与过期禁用、停止/退出二次确认、日志脱敏存储、`ActivityModel` 模型和所有外部入口完全不变。
- **克制的工具质感**：中性灰阶画布 + 轻浮白卡片 + 单一品牌蓝（取自盾牌 Logo `#2563EB`）；绿、琥珀、红仅用于安全与运行状态语义，不使用渐变、毛玻璃或发光。
- **零新增第三方依赖**：全套组件使用 `egui 0.35` 原生绘制能力，方案 A+ 标题栏染色仅在 `remoteops-native-host` 现有 `windows-sys` 依赖上启用 `Win32_Graphics_Dwm` 特性；`remoteops-agent-gui` 保持 100% 零 `unsafe`。

### 1.2 亮 / 暗精确语义色板（`appearance.rs`）

所有关键文本以及 `warning_button` / `danger_button` / `soft_button` 按钮在亮/暗双主题下的 WCAG sRGB 相对亮度对比度均 ≥ 4.5:1（由 `appearance.rs` 单测强制守护）；`tertiary` 仅用于分隔符、右侧箭头与弱化版本尾注，不用于正文。

> **API 兼容说明**：`Palette` 保留原有 9 个公开字段名并新增了静谧控制台语义字段；外部调用方请统一使用 `Palette::for_theme(...)` 或 `Palette::current(...)` 获取色板，不要手写 `Palette { ... }` 字段字面量初始化。

| Token | 亮色（Light） | 暗色（Dark） | 用途 |
| --- | --- | --- | --- |
| `background` | `#F4F5F7` (`244, 245, 247`) | `#0F1115` (`15, 17, 21`) | 主画布背景、Win11 DWM 标题栏底色 |
| `tray` | `#ECEEF1` (`236, 238, 241`) | `#0B0D10` (`11, 13, 16`) | 60px 底部操作托盘底色 |
| `surface` | `#FFFFFF` (`255, 255, 255`) | `#171A20` (`23, 26, 32`) | 浮起卡片与弹窗主体 |
| `surface_inset` | `#F6F7F9` (`246, 247, 249`) | `#1D2129` (`29, 33, 41`) | 内嵌横条、分段控件槽、悬停底色 |
| `border` | `#E2E5EA` (`226, 229, 234`) | `#262B34` (`38, 43, 52`) | 卡片、弹窗与托盘顶边 1px 描边 |
| `border_strong` | `#CDD2DA` (`205, 210, 218`) | `#353C48` (`53, 60, 72`) | 轮廓按钮与未选中单选卡描边 |
| `text` | `#0E1726` (`14, 23, 38`) | `#E8EBF0` (`232, 235, 240`) | 主标题、控制码、正文、Win11 标题栏文字 |
| `secondary` | `#5B6576` (`91, 101, 118`) | `#9AA3B2` (`154, 163, 178`) | 卡片标签、倒计时、说明文字 |
| `tertiary` | `#8A93A3` (`138, 147, 163`) | `#6B7484` (`107, 116, 132`) | 控制码 `-` 分隔符、列表右箭头、版本号 |
| `accent` | `#2563EB` (`37, 99, 235`) | `#4C8DFF` (`76, 141, 255`) | 待机状态点、进度条、未读徽章、键盘焦点描边、品牌蓝 |
| `accent_soft` | `#EAF1FE` (`234, 241, 254`) | `#16233D` (`22, 35, 61`) | 复制按钮浅底、AI 胶囊底、选中项底 |
| `accent_text` | `#1D4ED8` (`29, 78, 216`) | `#8DB5FF` (`141, 181, 255`) | 品牌蓝浅底上的高对比文字/链接 |
| `success` | `#16A34A` (`22, 163, 74`) | `#34C77B` (`52, 199, 123`) | 已连接状态点、成功图标 |
| `success_soft` | `#E7F6EC` (`231, 246, 236`) | `#11281C` (`17, 40, 28`) | 成功状态浅底/光晕 |
| `success_text` | `#147A3A` (`20, 122, 58`) | `#5FD99A` (`95, 217, 154`) | 成功语义文字（在 `success_soft` 与 `surface` 上均 ≥ 4.5:1） |
| `warning` | `#D97706` (`217, 119, 6`) | `#F0A93B` (`240, 169, 59`) | 重连状态点、完全控制边框与暗色警示主按钮底色（暗色配 `#181209` 深字，对比度 > 9:1） |
| `warning_soft` | `#FDF3E1` (`253, 243, 225`) | `#2B2112` (`43, 33, 18`) | 完全控制胶囊与二次确认警示条浅底 |
| `warning_text` | `#B45309` (`180, 83, 9`) | `#F4BE6A` (`244, 190, 106`) | 琥珀高权限文字、可更新提示与亮色警示主按钮底色（亮色配 `#FFFFFF` 白字，对比度 ≈ 5.02:1） |
| `danger` | `#DC2626` (`220, 38, 38`) | `#D93036` (`217, 48, 54`) | 已连接“停止协助”实心红按钮与失败点 |
| `danger_surface` | `#FDECEC` (`253, 236, 236`) | `#2E1618` (`46, 22, 24`) | 危险图标底块与失败状态光晕 |
| `danger_text` | `#B91C1C` (`185, 28, 28`) | `#FF8A8A` (`255, 138, 138`) | 错误提示与失败活动行文字 |

### 1.3 整数字号与字体族阶梯（`lib.rs::configure_fonts`）

取消旧版 `scale = available_width / 544.0` 的碎小数缩放，统一改为 4/8 栅格与整数字号：

| 用途 | 整数字号 | 字体族 | 字体加载与回退链 |
| --- | --- | --- | --- |
| 待机大控制码 | `40`（紧凑 `34`） | `code` | `consolab.ttf` → `consola.ttf` → `Menlo.ttc` → `Courier New Bold.ttf` → `Monospace` |
| 进行中控制码横条 | `15` | `code` | 同上 |
| 状态标题 / 弹窗大标题 | `17` / `16` | `semibold` | `seguisb.ttf` → `segoeuib.ttf` → `Arial Bold.ttf` + `msyhbd.ttc` → `Proportional` |
| 行标题 / 权限胶囊 / 按钮 | `14` / `13` | `semibold` | 同上（权限胶囊维持 `14px` 满足中英清晰可读与布局契约） |
| 正文 | `14` / `13` | `Proportional` | `segoeui.ttf` + `msyh.ttc` / `msyh.ttf` / `simhei.ttf` |
| 标签 / 倒计时 / 辅助说明 | `12` | `Proportional` | 同上 |
| 未读数字徽章 / 重复计数 | `11` | `semibold` / `code` | 同上 |

> **关键实现细节**：`egui_phosphor::add_to_fonts` 仅向 `FontFamily::Proportional` 注入 `"phosphor"`，因此在 `configure_fonts` 中先注册 Phosphor 图标字体，再派生 `display` / `semibold` / `code` 字族并确保 `"phosphor"` 保留在回退链中，避免半粗体或等宽字族里的图标退化为缺失框。

### 1.4 间距、圆角、阴影与无状态组件（`ui_kit.rs`）

- **栅格与内边距**：4/8 栅格；主内容左右内边距 `20px`、顶部 `16px`（紧凑模式 `12px`），区块间距 `14px`（紧凑 `10px`），底部托盘固定 `60px` 高并绘制顶边 1px `border`。
- **圆角阶梯**：按钮 `8`、图标底块 `9`（小底块 `8`）、横条与单选卡 `10`、胶囊 `11`、卡片 `12`、弹窗 `14`。
- **阴影规则**：亮色卡片 `Shadow { offset: [0, 2], blur: 8, spread: 0, color: black_alpha(15) }`，暗色卡片 `Shadow::NONE`；三个弹窗统一使用 `ui_kit::modal_frame`（亮 `alpha(41)` / 暗 `alpha(120)`，圆角 `14`，统一遮罩 `scrim`）。
- **无状态绘制助手（`ui_kit.rs`）**：提供 `status_dot`（8px 核心 + 3px 浅晕，待机态柔和呼吸）、`pill`、`card_frame`、`strip_frame`、`icon_tile`、`list_row`、`card_row`、`soft_button`、`ghost_button`（含数字未读徽章，稳定绑定 `id_salt`）、`outline_button`、`danger_button`、`warning_button`（亮色 `#B45309` 白字 / 暗色 `#F0A93B` `#181209` 深字，对比度均 ≥ 4.5:1）、`modal_frame`、`modal`、`radio_card`、`segmented`（按 `(id_salt, index)` 稳定绑定 ID）、`progress_track` 与 `grouped_code_layout_job`（`-` 分隔符用 `tertiary` 色弱化，完整文本不变）；全部交互控件在键盘聚焦时绘制 2px `accent` 焦点外框。
- **低功耗重绘边界**：加载三点保持 `500ms` 节拍（满足 `loading_and_reconnecting_keep_repaints_low_frequency`），待机状态点呼吸 `120ms`、运行进度轨道 `80ms`，且所有动画在控件不可见或窗口最小化时均不主动唤醒重绘。

### 1.5 方案 A 页眉去重、方案 A+ DWM 融合与扩展区契约

1. **方案 A 去重页眉**：
   - 系统标题栏承担应用图标、本地化产品名与产品版本号。
   - 客户区页眉移除重复的盾牌 Logo 与产品眉题，只保留单行「状态点（待机品牌蓝+呼吸、已连接成功绿、连接/重连琥珀、失败红、停止/清理灰）+ 17px Semibold 状态标题 + 进行中 `AI 控制端` / `人工工程师` 胶囊（AI 与人工同时在线时双胶囊并排显示且不溢出 500px 宽度）+ 无边框 32×32 设置齿轮」。
   - 新增两个国际化键：`agent.controller.ai`（`AI 控制端` / `AI controller`）与 `agent.controller.human`（`人工工程师` / `Human engineer`）。
2. **方案 A+ 原生标题栏同色融合**：
   - `crates/remoteops-native-host/Cargo.toml` 为现有 `windows-sys` 添加 `"Win32_Graphics_Dwm"` 特性（不引入新 crate）。
   - `remoteops_native_host::apply_window_caption_color(hwnd, caption_rgb, text_rgb, dark) -> bool` 在 Windows 上先校验 `hwnd != 0 && IsWindow(hwnd) != 0`，再调用 `DwmSetWindowAttribute` 同步 `DWMWA_USE_IMMERSIVE_DARK_MODE`（失败时回退 1903/1909 的属性 `19`）、`DWMWA_CAPTION_COLOR`（`35`）与 `DWMWA_TEXT_COLOR`（`36`），至少成功应用一项时返回 `true` 并对可见窗口补发 `SetWindowPos(..., SWP_FRAMECHANGED)` 刷新非客户区，全部失败或句柄无效时返回 `false`；非 Windows 平台返回 `true`。
   - `apps/remoteops-agent-gui` 通过 `eframe::CreationContext` 实现的 `winit::raw_window_handle::HasWindowHandle` 安全提取 `Win32WindowHandle::hwnd`（零 `unsafe`），在窗口创建时以及亮/暗/跟随系统主题切换时自动同步标题栏为当前 `Palette.background` 与 `Palette.text`；仅在返回 `true` 时写入缓存，失败则在后续可见帧重试（单主题最多重试 5 次，避免老版本 Win10 持续无效调用）。
3. **定制产品与 `ExtensionSlot` 兼容性**：
   - `ExtensionSlot::Header`、`ExtensionSlot::ConnectionHint`、`ExtensionSlot::Activity` 均保持原有 `Append` / `Replace` 语义；卡片外框全部绘制在默认渲染函数内部（`render_status_card`、`render_operation_status`、`activity::ActivityModel::render`），不套在 `render_region` 外部，避免定制产品替换区域后出现双重边框。
   - 宿主权限摘要卡片独立于 `ExtensionSlot::Header` / `ConnectionHint` / `Activity`，保障 `extension.rs` 中“权限与宿主动作仍由底座处理”的安全边界。
   - `GuiLayout::Compact` 维持 `500×375` 窗口尺寸契约：内置活动列表在已连接态显式为底部紧凑控制码横条与间距预留高度后在剩余空间内滚动，确保满活动列表下权限卡、活动卡、控制码横条与底栏托盘完全可见、互不重叠。

---

## 二、方案 B（无边框自绘一体化标题栏）第二阶段调研与 6 大实机坑点备忘

> 方案 B 将窗口改为 `.with_decorations(false)`，用约 250～350 行代码新增 `title_bar.rs` 把标题、状态胶囊、设置齿轮、最小化和关闭合并为一条 40px 自绘顶栏。它视觉一体感最强，但接管了系统窗口外壳，须作为独立第二阶段先做可点击样机并在真机验证后再上线。

### 2.1 底层可行性核实（依据本机 cargo 缓存源码）

核实版本：`egui 0.35.0`、`egui-winit 0.35.0`、`winit 0.30.13`：

- **阴影与圆角机制**：`egui-winit/src/lib.rs:2146` 在 Windows 上自动设置 `with_undecorated_shadow(!decorations)`；`winit` 无边框模式仍保留 `WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX`（`window_state.rs:257`），通过 `WM_NCCALCSIZE` 将标题栏区域并入客户区。因此 Win11 仍保留系统圆角、阴影与 1px 外框，Win10 保留阴影。
- **窗口拖动**：`ViewportCommand::StartDrag` 会调用系统 `HTCAPTION` 拖动（`window.rs:525`），跨屏与混合 DPI 缩放交由系统与 winit 处理；因窗口不可缩放且禁用最大化，双击顶栏或拖到屏幕顶端不会意外最大化。
- **关闭拦截与最小化**：自绘关闭按钮发送 `ViewportCommand::Close` 会复用现有 `close_requested()` 拦截分支弹出停止确认；Alt+F4 与任务栏关闭同样走 `WM_CLOSE`；最小化发送 `ViewportCommand::Minimized(true)`，任务栏图标点击仍可正常最小化/还原。

### 2.2 必须提前规避的 6 大实机坑点

| 序号 | 坑点 | 源码/技术根因 | 第二阶段落地对策 |
| --- | --- | --- | --- |
| **1** | **亮色主题顶边 1px 深线瑕疵** | `winit` 为在无边框下保留系统阴影，在 `event_loop.rs:1182` 将客户区整体下移 1px（源码注释明文写着 `small black 1px border on the top`），亮色主题顶部可能露出一道深色细线 | 必须在 Win10 与 Win11 亮色模式下真机确认；若出现明显黑线，通过 `remoteops-native-host` 追加 `DWMWA_BORDER_COLOR`（属性 `34`）同步为 `Palette.border` 或 `Palette.background` 补救 |
| **2** | **`StartDrag` 焦点帧前提导致失焦首击拖不动** | `egui-winit/src/lib.rs:1726` 仅在窗口拥有焦点时才执行 `StartDrag`，且必须在鼠标左键按下的首帧发送 | 在拖动热区监听 `primary_pressed()` 并立刻发送 `StartDrag`；在 Win10/Win11 真机重点测试“窗口失焦状态下直接按住顶栏拖动”是否能首击起拖，必要时记录焦点延迟行为并在样机阶段验证补救方案 |
| **3** | **Modal 遮罩盖住自绘顶栏（最严重交互坑）** | `egui::Modal` 使用 `Order::Foreground` 铺满整个客户区（`modal.rs:45`）；打开停止确认、证书确认、控制权限或连接详情任一弹窗时，位于普通面板的自绘顶栏会完全失去响应，**证书确认期间用户甚至无法挪开窗口核对指纹** | 自绘顶栏必须脱离普通 `TopBottomPanel`，改用 `egui::Area` + `Order::Tooltip` 并在所有弹窗之后绘制；同时调整弹窗遮罩或定位使其视觉上避让顶栏（如 `top: 40px`），确保任意弹窗期间均可拖动、最小化与触发关闭确认 |
| **4** | **窗口高度契约与既有布局测试重校准** | 方案 B 面临二选一：(a) 维持 `500×375` 并在内嵌 40px 顶栏（外框更紧凑，但须重校准 `localized_main_layout_fits_native_window`、`operation_status_layout_fits_window_for_all_states_and_languages`、`compact_product_layout_matches_original_window_and_keeps_all_actions_visible` 等可用高度）；(b) 增高为 `500×415`（须同步修改 `RUNNING_WINDOW_SIZE`、`SETUP_WINDOW_SIZE`、`GuiOptions::running_size` 并打破 `GuiLayout::Compact` 文档承诺的 `500×375` 契约） | 立项前先明确是否维持 `500×375` 内嵌 40px 顶栏；并新增 4 项自动化测试：点击自绘关闭触发停止确认、点击最小化发出 `Minimized(true)`、拖动区发出 `StartDrag`、切换语言后顶栏标题实时更新 |
| **5** | **英文长标题溢出与扩展区所有权红线** | 英文 `"RemoteOps Remote Assistance"` + 版本号 + 状态胶囊 + 齿轮/最小化/关闭 3 按钮宽度超过 500px；另外若误把顶栏放进 `ExtensionSlot::Header`，定制产品选 `Replace` 会把关闭和最小化按钮一并删掉 | 顶栏实施分级退让规则：**先隐藏版本号 → 再截断标题（悬停提示全文）**；顶栏作为窗口外壳必须由底座硬编码绘制，**严禁纳入 `ExtensionSlot::Header`**，严格守住 `extension.rs` 的宿主动作边界 |
| **6** | **原生窗口细节缺失与 Glow 回退差异** | 去掉原生标题栏后，窗口失焦态、关闭按钮红底悬停、所有子页统一顶栏、任务栏标题、键盘焦点/读屏和 OpenGL（`--renderer glow`）回退均需自行维护 | 失焦态（`!viewport.focused.unwrap_or(true)`）自动将标题、版本与按钮降暗约 45%；关闭按钮悬停使用 Win11 标准红 `#C42B1C` 白字；首次配置页、日志页、主界面统一绘制同一顶栏；继续发送 `ViewportCommand::Title` 供任务栏与 Alt+Tab 展示 |

### 2.3 方案 B 第二阶段实机验收清单

在决定将方案 B 合并至主线前，必须以可点击样机逐项通过以下真机矩阵：

1. **系统矩阵**：Windows 11（22H2 / 23H2 / 24H2）与 Windows 10（22H2）均验证亮色、暗色与跟随系统。
2. **DPI 与多屏矩阵**：100%、125%、150%、175% 单屏缩放 + 双屏混合 DPI（例如主屏 150% 拖往副屏 100%），检查无 1px 黑线、圆角无裁切、窗口尺寸不漂移。
3. **焦点与拖动**：窗口失焦时顶栏正确变淡；失焦首击拖动与聚焦拖动均顺畅；双击顶栏或拖至屏顶不会意外最大化。
4. **弹窗图层**：打开证书确认、控制权限、连接详情、停止确认 4 个弹窗后，顶栏仍可拖动、最小化和点击关闭。
5. **语言与截断**：切换中文 / English 后顶栏标题与状态胶囊实时更新，英文长标题按「先隐版本 → 再截断并悬停显示全文」表现正常。
6. **渲染器回退**：使用 `--renderer wgpu`（DX12）与 `--renderer glow`（OpenGL 兼容回退）分别验证窗口外框、透明/圆角、点击热区与重绘帧率一致。
