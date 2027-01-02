# RemoteOps Autopilot 官方移动端 Web Demo（`autopilot/web`）

本目录提供 RemoteOps Autopilot V1 的官方移动端友好 Web 控制台（`AGPL-3.0-only`），采用零构建原生 HTML5 + 模块化 ES Modules + 响应式 CSS 实现，默认内嵌在 `remoteops-autopilot-server` 单二进制中，也支持 `--web-dir` / `AUTOPILOT_WEB_DIR` 开发覆盖模式。

## 安全与架构边界

- **严格 CSP 零内联**：所有脚本与样式均通过同源 `/assets/*` 加载，响应强制注入严格 `Content-Security-Policy`、`X-Content-Type-Options: nosniff`、`X-Frame-Options: DENY` 与 `Referrer-Policy: no-referrer`。
- **零 DOM XSS**：前端全部使用 `document.createElement` 与 `textContent` 构建界面，禁止任何 HTML 字符串拼接注入。
- **短时会话令牌**：Bearer Token 仅存放于当前标签页 `sessionStorage`，通过 `Authorization` 请求头发送（绝不放入 URL query 参数）；登出或收到 `401` 时立刻清空令牌并中止 SSE 连接。
- **敏感输入框即用即清**：远端控制码与外部独立审批引用输入框均采用掩码输入，提交成功后立即清空且不写入任何浏览器存储。

## 本地与局域网启动方式

### 1. 单二进制默认模式（开箱即用，推荐）

仅本机回环访问（默认监听 `127.0.0.1:8787`）：

```bash
cargo run -p remoteops-autopilot-server -- --config ./autopilot.json
```

如需在同一局域网内通过手机浏览器直接访问，必须显式开启 `--allow-non-loopback` 并配置至少 16 字节强度的 `api_token`（建议仅在受信任局域网或反向代理 HTTPS 后使用）：

```bash
cargo run -p remoteops-autopilot-server -- \
  --config ./autopilot.json \
  --listen-addr 0.0.0.0:8787 \
  --allow-non-loopback
```

### 2. 开发热调试模式（`--web-dir`）

```bash
cargo run -p remoteops-autopilot-server -- \
  --config ./autopilot.json \
  --web-dir ./autopilot/web
```

也可通过环境变量 `AUTOPILOT_WEB_DIR=./autopilot/web` 指定本地覆盖目录。

## 手机端 6 步实操验收清单

启动服务后，在手机浏览器打开 `http://<本机局域网IP>:8787/`（本机调试打开 `http://127.0.0.1:8787/`），按以下 6 步完成真机闭环体验：

1. **输入 Bearer Token 登录**：在首屏输入服务端 `api_token`，确认顶部栏正确显示当前模式（离线只读 / Relay 已连接、仅只读 / 受控审批写）以及可用模型与背景目录。
2. **一屏建单与拍照传图**：切到「新建工单」，填写故障描述并从手机相册或相机选择 1~5 张图片（确认缩略图预览与移除可用），按需选填远端控制码、模型档案、项目背景与通知通道后提交。
3. **观察实时 SSE 时间线**：自动跳转「工单详情」后，确认顶部状态、模型、步数/耗时/费用与远端会话栏实时刷新，事件时间线逐条增量追加；切后台或短时断网后可自动重连并同步最新状态。
4. **验证等待态交互卡片**：当工单进入 `NeedInfo`、`NeedAccessCode`、`NeedContextSelection`、`NeedApproval`、`BudgetTopUp` 或 `HumanTakeover` 时，核对对应操作卡是否自动浮现，控制码与外部审批引用提交后是否立即清零；若存在未核对 `Unknown` 写动作，确认顶部强阻断提示卡无法被跳过。
5. **常驻控制与急停演练**：测试中途切换模型档位、「人工接管 → 恢复 AI 继续」、工单通知静音开关，以及点击红色「紧急停止 → 二次确认」查看诚实的远端急停与释放确认状态。
6. **人工最终确认与安全退出**：工单结案后在「人工最终确认」卡片提交「已解决 / 未解决 / 重开」并附备注；最后点击右上角「退出」，确认返回登录屏且 `sessionStorage` 令牌已彻底清除。

## 自动化单测

```bash
node --test autopilot/web/tests/*.test.mjs
```

更多服务端配置与 HTTP/SSE 接口说明请参阅 [`autopilot/server/README.md`](../server/README.md)。
