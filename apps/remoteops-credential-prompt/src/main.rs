#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::io::{IsTerminal as _, Write as _};
#[cfg(any(target_os = "windows", target_os = "macos"))]
use std::process::{Command, Stdio};

use anyhow::{Context as _, bail};
use clap::Parser;
use serde::{Deserialize, Serialize};
#[cfg(any(target_os = "windows", target_os = "macos"))]
use zeroize::Zeroize as _;
use zeroize::Zeroizing;

#[derive(Debug, Parser)]
#[command(version, about)]
struct Args {
    /// 凭据用途；browser 不提供密码记忆，confirm 仅展示操作确认弹窗且不收取密码。
    #[arg(long, default_value="ssh", value_parser=["ssh", "browser", "confirm"])]
    purpose: String,
    /// 网页凭据的远端目标及字段说明，不含秘密。
    #[arg(long, default_value = "")]
    browser_target: String,
    #[arg(long, default_value = "")]
    host: String,
    #[arg(long, default_value_t = 22)]
    port: u16,
    #[arg(long, default_value = "")]
    username: String,
    #[arg(long, default_value = "")]
    command_sha256: String,
    /// `confirm` 模式的弹窗主标题。
    #[arg(long, default_value = "")]
    confirm_title: String,
    /// `confirm` 模式的操作说明正文。
    #[arg(long, default_value = "")]
    confirm_message: String,
    /// `confirm` 模式是否属于会话级完全控制授权。
    #[arg(long, default_value_t = false)]
    full_session: bool,
    /// 界面语言；未指定时跟随系统语言。
    #[arg(long, env = "REMOTEOPS_LANG")]
    language: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PlatformResponse {
    action: String,
    #[serde(default)]
    password: String,
}

#[derive(Debug, Serialize)]
struct PromptResponse<'a> {
    action: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    password: Option<&'a str>,
}

fn main() {
    if let Err(error) = run() {
        eprintln!("RemoteOps: {error:#}");
        std::process::exit(2);
    }
}

fn run() -> anyhow::Result<()> {
    let args = Args::parse();
    let language = prompt_language(args.language.as_deref());
    if std::io::stdout().is_terminal() {
        bail!(localized(
            language,
            "该内部程序只能由 RemoteOps MCP 通过受控管道启动",
            "This internal program must be started by RemoteOps MCP through a managed pipe"
        ));
    }
    if args.purpose == "confirm" {
        return run_confirm(&args, language);
    }
    if args.host.trim().is_empty() || (args.purpose == "ssh" && args.username.trim().is_empty()) {
        bail!(localized(
            language,
            "SSH 主机和用户名不能为空",
            "SSH host and username cannot be empty"
        ));
    }
    if args.command_sha256.len() != 64
        || !args
            .command_sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        bail!(localized(
            language,
            "命令摘要无效",
            "Invalid command digest"
        ));
    }
    let target = if args.purpose == "browser" {
        format!(
            "{} | {} | {}",
            args.host.trim(),
            args.username.trim(),
            args.browser_target
        )
    } else {
        format!(
            "{}@{}:{}",
            args.username.trim(),
            args.host.trim(),
            args.port
        )
    };
    let mut platform = platform_prompt(
        &target,
        &args.command_sha256,
        language,
        args.purpose == "browser",
    )?;
    let action = match platform.action.as_str() {
        "use_once" => "use_once",
        "remember_10_minutes" => "remember_10_minutes",
        "cancel" => "cancel",
        _ => bail!(localized(
            language,
            "安全输入窗口返回了未知操作",
            "The credential window returned an unknown action"
        )),
    };
    if action != "cancel" && platform.password.is_empty() {
        bail!(localized(
            language,
            "SSH 密码不能为空",
            "SSH password cannot be empty"
        ));
    }
    let password = Zeroizing::new(std::mem::take(&mut platform.password));
    let response = PromptResponse {
        action,
        password: (action != "cancel").then_some(password.as_str()),
    };
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, &response).context(localized(
        language,
        "无法编码安全输入结果",
        "Cannot encode the credential response",
    ))?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}

fn run_confirm(args: &Args, language: &str) -> anyhow::Result<()> {
    let title = args.confirm_title.trim();
    let message = args.confirm_message.trim();
    if title.is_empty() || title.chars().count() > 120 {
        bail!(localized(
            language,
            "确认弹窗标题长度必须在 1 到 120 字符之间",
            "Confirmation title must be between 1 and 120 characters"
        ));
    }
    if message.is_empty() || message.chars().count() > 4_096 {
        bail!(localized(
            language,
            "确认弹窗正文长度必须在 1 到 4096 字符之间",
            "Confirmation message must be between 1 and 4096 characters"
        ));
    }
    if !args.command_sha256.is_empty()
        && (args.command_sha256.len() != 64
            || !args
                .command_sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit()))
    {
        bail!(localized(
            language,
            "操作摘要无效",
            "Invalid operation digest"
        ));
    }
    let allowed = platform_confirm(
        title,
        message,
        &args.command_sha256,
        language,
        args.full_session,
    )?;
    let response = PromptResponse {
        action: if allowed { "allow" } else { "cancel" },
        password: None,
    };
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, &response).context(localized(
        language,
        "无法编码确认弹窗结果",
        "Cannot encode the confirmation response",
    ))?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}

fn prompt_language(explicit: Option<&str>) -> &'static str {
    explicit
        .map_or_else(
            remoteops_i18n::Language::detect,
            remoteops_i18n::Language::parse,
        )
        .code()
}

fn localized<'a>(language: &str, chinese: &'a str, english: &'a str) -> &'a str {
    if language == "zh-CN" {
        chinese
    } else {
        english
    }
}

#[cfg(target_os = "windows")]
#[allow(clippy::too_many_lines)]
fn platform_prompt(
    target: &str,
    command_sha256: &str,
    language: &str,
    browser: bool,
) -> anyhow::Result<PlatformResponse> {
    use std::os::windows::process::CommandExt as _;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
# 通过无 BOM UTF-8 固定 PowerShell 与 Rust 进程之间的编码。
$utf8 = New-Object System.Text.UTF8Encoding($false)
[Console]::InputEncoding = $utf8
[Console]::OutputEncoding = $utf8
$inputJson = [Console]::In.ReadToEnd() | ConvertFrom-Json
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$form = New-Object Windows.Forms.Form
$form.Text = if ($inputJson.browser) { 'RemoteOps 网页凭据 / Browser credential' } elseif ($inputJson.language -eq 'zh-CN') { 'RemoteOps SSH 凭据' } else { 'RemoteOps SSH credential' }
$form.StartPosition = 'CenterScreen'
$form.TopMost = $true
$form.FormBorderStyle = 'FixedDialog'
$form.MaximizeBox = $false
$form.MinimizeBox = $false
$form.ClientSize = New-Object Drawing.Size(520, 352)
$form.Font = New-Object Drawing.Font('Segoe UI', 10)
$form.BackColor = [Drawing.Color]::White
$label = New-Object Windows.Forms.Label
$label.Location = New-Object Drawing.Point(28, 24)
$label.Size = New-Object Drawing.Size(464, 32)
$label.Font = New-Object Drawing.Font('Segoe UI Semibold', 16)
$label.Text = if ($inputJson.browser) { '填写网页密码 / Browser password' } elseif ($inputJson.language -eq 'zh-CN') { '需要 SSH 凭据' } else { 'SSH credential required' }
$form.Controls.Add($label)
$description = New-Object Windows.Forms.Label
$description.Location = New-Object Drawing.Point(28, 62)
$description.Size = New-Object Drawing.Size(464, 24)
$description.ForeColor = [Drawing.Color]::FromArgb(90, 90, 90)
$description.Text = if ($inputJson.browser) { '仅填写指定页面，不会自动提交登录；请核对协议与站点' } elseif ($inputJson.language -eq 'zh-CN') { '输入密码以建立安全连接' } else { 'Enter your password to connect securely' }
$form.Controls.Add($description)
$targetLabel = New-Object Windows.Forms.Label
$targetLabel.Location = New-Object Drawing.Point(28, 102)
$targetLabel.Size = New-Object Drawing.Size(464, 48)
$targetLabel.Font = New-Object Drawing.Font('Consolas', 11)
$targetLabel.Text = $inputJson.target
$form.Controls.Add($targetLabel)
$fingerprint = New-Object Windows.Forms.Label
$fingerprint.Location = New-Object Drawing.Point(28, 148)
$fingerprint.Size = New-Object Drawing.Size(464, 25)
$fingerprint.ForeColor = [Drawing.Color]::FromArgb(90, 90, 90)
$fingerprint.Font = New-Object Drawing.Font('Consolas', 9)
$fingerprint.Text = if ($inputJson.browser) { '密码仅本次使用，不进入 AI 对话或日志' } elseif ($inputJson.language -eq 'zh-CN') { "命令指纹  $($inputJson.command_sha256.Substring(0, 16))..." } else { "Command fingerprint  $($inputJson.command_sha256.Substring(0, 16))..." }
$form.Controls.Add($fingerprint)
$passwordLabel = New-Object Windows.Forms.Label
$passwordLabel.Location = New-Object Drawing.Point(28, 174)
$passwordLabel.Size = New-Object Drawing.Size(464, 22)
$passwordLabel.Text = if ($inputJson.browser) { '网页密码 / Browser password' } elseif ($inputJson.language -eq 'zh-CN') { 'SSH 密码' } else { 'SSH password' }
$form.Controls.Add($passwordLabel)
$password = New-Object Windows.Forms.TextBox
$password.Location = New-Object Drawing.Point(28, 197)
$password.Size = New-Object Drawing.Size(464, 30)
$password.Font = New-Object Drawing.Font('Segoe UI', 11)
$password.UseSystemPasswordChar = $true
$form.Controls.Add($password)
$remember = New-Object Windows.Forms.CheckBox
$remember.Location = New-Object Drawing.Point(28, 233)
$remember.Size = New-Object Drawing.Size(464, 26)
$remember.Text = if ($inputJson.language -eq 'zh-CN') { '记住 10 分钟（仅保存在内存中）' } else { 'Remember for 10 minutes (stored in memory only)' }
$remember.Checked = $false
$remember.Visible = -not $inputJson.browser
$form.Controls.Add($remember)
$ok = New-Object Windows.Forms.Button
$ok.Location = New-Object Drawing.Point(390, 302)
$ok.Size = New-Object Drawing.Size(102, 34)
$ok.Text = if ($inputJson.language -eq 'zh-CN') { '仅本次使用' } else { 'Use once' }
$ok.BackColor = [Drawing.Color]::FromArgb(30, 110, 230)
$ok.ForeColor = [Drawing.Color]::White
$ok.DialogResult = [Windows.Forms.DialogResult]::OK
$form.AcceptButton = $ok
$form.Controls.Add($ok)
$cancel = New-Object Windows.Forms.Button
$cancel.Location = New-Object Drawing.Point(278, 302)
$cancel.Size = New-Object Drawing.Size(102, 34)
$cancel.Text = if ($inputJson.language -eq 'zh-CN') { '取消' } else { 'Cancel' }
$cancel.DialogResult = [Windows.Forms.DialogResult]::Cancel
$form.CancelButton = $cancel
$form.Controls.Add($cancel)
$errorLabel = New-Object Windows.Forms.Label
$errorLabel.Location = New-Object Drawing.Point(28, 263)
$errorLabel.Size = New-Object Drawing.Size(464, 24)
$errorLabel.ForeColor = [Drawing.Color]::Firebrick
$form.Controls.Add($errorLabel)
$form.Add_FormClosing({
  param($sender, $eventArgs)
  if ($form.DialogResult -eq [Windows.Forms.DialogResult]::OK -and [string]::IsNullOrEmpty($password.Text)) {
    $eventArgs.Cancel = $true
    $form.DialogResult = [Windows.Forms.DialogResult]::None
    $errorLabel.Text = if ($inputJson.browser) { '网页密码不能为空 / Password is required' } elseif ($inputJson.language -eq 'zh-CN') { 'SSH 密码不能为空' } else { 'SSH password cannot be empty' }
    $password.Focus()
  }
})
$form.Add_Shown({
  $form.Activate()
  $form.BringToFront()
  $password.Focus()
  $password.Select()
})
$deadline = [DateTime]::UtcNow.AddSeconds([int]$inputJson.timeout_seconds)
$watchdog = New-Object Windows.Forms.Timer
$watchdog.Interval = 1000
$watchdog.Add_Tick({
  $parentGone = $false
  if ($inputJson.parent_pid -gt 0) {
    try { [void](Get-Process -Id ([int]$inputJson.parent_pid) -ErrorAction Stop) } catch { $parentGone = $true }
  }
  if ($parentGone -or [DateTime]::UtcNow -ge $deadline) {
    $watchdog.Stop()
    $form.DialogResult = [Windows.Forms.DialogResult]::Cancel
    $form.Close()
  }
})
$form.Add_FormClosed({ $watchdog.Stop(); $watchdog.Dispose() })
$watchdog.Start()
$result = $form.ShowDialog()
if ($result -ne [Windows.Forms.DialogResult]::OK) {
  [Console]::Out.Write('{"action":"cancel","password":""}')
  exit 0
}
$action = if ($remember.Checked) { 'remember_10_minutes' } else { 'use_once' }
$plain = $password.Text
$password.Clear()
[Console]::Out.Write((@{ action = $action; password = $plain } | ConvertTo-Json -Compress))
"#;
    let input = serde_json::json!({
        "target": target,
        "command_sha256": command_sha256,
        "language": language,
        "browser": browser,
        "parent_pid": std::process::id(),
        "timeout_seconds": 180,
    });
    let powershell = std::env::var_os("SystemRoot")
        .map(|root| {
            std::path::PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
        })
        .filter(|path| path.is_file())
        .unwrap_or_else(|| std::path::PathBuf::from("powershell.exe"));
    let mut child = Command::new(powershell)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-STA",
            "-Command",
            SCRIPT,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .context(localized(
            language,
            "无法启动 Windows 安全输入窗口",
            "Cannot start the Windows credential window",
        ))?;
    serde_json::to_writer(
        child.stdin.as_mut().context(localized(
            language,
            "安全输入窗口 stdin 不可用",
            "Credential window stdin is unavailable",
        ))?,
        &input,
    )?;
    drop(child.stdin.take());
    decode_platform_response(child.wait_with_output()?, language)
}

#[cfg(target_os = "windows")]
#[allow(clippy::too_many_lines)]
fn platform_confirm(
    title: &str,
    message: &str,
    command_sha256: &str,
    language: &str,
    full_session: bool,
) -> anyhow::Result<bool> {
    use std::os::windows::process::CommandExt as _;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$utf8 = New-Object System.Text.UTF8Encoding($false)
[Console]::InputEncoding = $utf8
[Console]::OutputEncoding = $utf8
$inputJson = [Console]::In.ReadToEnd() | ConvertFrom-Json
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$zh = ($inputJson.language -eq 'zh-CN')
$form = New-Object Windows.Forms.Form
$form.Text = if ($zh) { 'RemoteOps 操作确认' } else { 'RemoteOps Confirmation' }
$form.StartPosition = 'CenterScreen'
$form.TopMost = $true
$form.FormBorderStyle = 'FixedDialog'
$form.MaximizeBox = $false
$form.MinimizeBox = $false
$form.ClientSize = New-Object Drawing.Size(540, 340)
$form.Font = New-Object Drawing.Font('Segoe UI', 10)
$form.BackColor = [Drawing.Color]::White
$header = New-Object Windows.Forms.Label
$header.Location = New-Object Drawing.Point(24, 20)
$header.Size = New-Object Drawing.Size(492, 32)
$header.Font = New-Object Drawing.Font('Segoe UI Semibold', 15)
$header.Text = [string]$inputJson.title
$form.Controls.Add($header)
$box = New-Object Windows.Forms.TextBox
$box.Location = New-Object Drawing.Point(24, 62)
$box.Size = New-Object Drawing.Size(492, 160)
$box.Multiline = $true
$box.ReadOnly = $true
$box.ScrollBars = 'Vertical'
$box.BackColor = [Drawing.Color]::FromArgb(248, 249, 250)
$box.BorderStyle = 'FixedSingle'
$box.Font = New-Object Drawing.Font('Segoe UI', 10)
$box.Text = ([string]$inputJson.message).Replace("`r`n", "`n").Replace("`n", "`r`n")
$form.Controls.Add($box)
$note = New-Object Windows.Forms.Label
$note.Location = New-Object Drawing.Point(24, 232)
$note.Size = New-Object Drawing.Size(492, 40)
$note.ForeColor = if ($inputJson.full_session) { [Drawing.Color]::Firebrick } else { [Drawing.Color]::FromArgb(90, 90, 90) }
$digestPart = if (-not [string]::IsNullOrEmpty([string]$inputJson.command_sha256)) { " [$(([string]$inputJson.command_sha256).Substring(0, [math]::Min(16, ([string]$inputJson.command_sha256).Length)))]" } else { '' }
$note.Text = if ($inputJson.full_session) {
  if ($zh) { "该操作将授权本次连接完全控制，直至断开、撤销或到期；请仔细核对目标主机。$digestPart" } else { "This authorizes full control for the current connection until disconnected, revoked, or expired.$digestPart" }
} else {
  if ($zh) { "仅允许本次操作，不收取密码、不缓存凭据。$digestPart" } else { "Allows this single operation only. No password is collected or cached.$digestPart" }
}
$form.Controls.Add($note)
$ok = New-Object Windows.Forms.Button
$ok.Location = New-Object Drawing.Point(378, 286)
$ok.Size = New-Object Drawing.Size(138, 34)
$ok.Text = if ($inputJson.full_session) {
  if ($zh) { '确认授权' } else { 'Authorize' }
} else {
  if ($zh) { '允许本次操作' } else { 'Allow once' }
}
$ok.BackColor = if ($inputJson.full_session) { [Drawing.Color]::Firebrick } else { [Drawing.Color]::FromArgb(30, 110, 230) }
$ok.ForeColor = [Drawing.Color]::White
$ok.DialogResult = [Windows.Forms.DialogResult]::OK
$form.Controls.Add($ok)
$cancel = New-Object Windows.Forms.Button
$cancel.Location = New-Object Drawing.Point(260, 286)
$cancel.Size = New-Object Drawing.Size(108, 34)
$cancel.Text = if ($zh) { '取消' } else { 'Cancel' }
$cancel.DialogResult = [Windows.Forms.DialogResult]::Cancel
$form.CancelButton = $cancel
if (-not $inputJson.full_session) { $form.AcceptButton = $ok }
$form.Controls.Add($cancel)
$form.Add_Shown({
  $form.Activate()
  $form.BringToFront()
  if ($inputJson.full_session) { $cancel.Focus() } else { $ok.Focus() }
})
$deadline = [DateTime]::UtcNow.AddSeconds([int]$inputJson.timeout_seconds)
$watchdog = New-Object Windows.Forms.Timer
$watchdog.Interval = 1000
$watchdog.Add_Tick({
  $parentGone = $false
  if ($inputJson.parent_pid -gt 0) {
    try { [void](Get-Process -Id ([int]$inputJson.parent_pid) -ErrorAction Stop) } catch { $parentGone = $true }
  }
  if ($parentGone -or [DateTime]::UtcNow -ge $deadline) {
    $watchdog.Stop()
    $form.DialogResult = [Windows.Forms.DialogResult]::Cancel
    $form.Close()
  }
})
$form.Add_FormClosed({ $watchdog.Stop(); $watchdog.Dispose() })
$watchdog.Start()
$result = $form.ShowDialog()
if ($result -eq [Windows.Forms.DialogResult]::OK) {
  [Console]::Out.Write('{"action":"allow"}')
} else {
  [Console]::Out.Write('{"action":"cancel"}')
}
"#;
    let input = serde_json::json!({
        "title": title,
        "message": message,
        "command_sha256": command_sha256,
        "language": language,
        "full_session": full_session,
        "parent_pid": std::process::id(),
        "timeout_seconds": 120,
    });
    let powershell = std::env::var_os("SystemRoot")
        .map(|root| {
            std::path::PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
        })
        .filter(|path| path.is_file())
        .unwrap_or_else(|| std::path::PathBuf::from("powershell.exe"));
    let mut child = Command::new(powershell)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-STA",
            "-Command",
            SCRIPT,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .context(localized(
            language,
            "无法启动 Windows 操作确认窗口",
            "Cannot start the Windows confirmation dialog",
        ))?;
    serde_json::to_writer(
        child.stdin.as_mut().context(localized(
            language,
            "确认窗口 stdin 不可用",
            "Confirmation dialog stdin is unavailable",
        ))?,
        &input,
    )?;
    drop(child.stdin.take());
    let response = decode_platform_response(child.wait_with_output()?, language)?;
    match response.action.as_str() {
        "allow" => Ok(true),
        "cancel" => Ok(false),
        _ => bail!(localized(
            language,
            "操作确认窗口返回了未知操作",
            "The confirmation dialog returned an unknown action"
        )),
    }
}

#[cfg(target_os = "macos")]
fn platform_prompt(
    target: &str,
    command_sha256: &str,
    language: &str,
    browser: bool,
) -> anyhow::Result<PlatformResponse> {
    const SCRIPT: &str = r"
ObjC.import('Cocoa')

function run(argv) {
  const targetName = argv[0]
  const commandHash = argv[1]
  const chinese = argv[2] === 'zh-CN'
  const browser = argv[3] === 'browser'
  const alert = $.NSAlert.alloc.init
  const title = browser ? (chinese ? '需要网页凭据' : 'Browser credential required') : (chinese ? '需要 SSH 凭据' : 'SSH credential required')
  const description = chinese ? '输入密码以建立安全连接' : 'Enter your password to connect securely'
  const fingerprint = chinese ? '命令指纹  ' : 'Command fingerprint  '
  const placeholder = chinese ? '输入 SSH 密码' : 'Enter SSH password'
  const rememberTitle = chinese ? '记住 10 分钟（仅保存在内存中）' : 'Remember for 10 minutes (stored in memory only)'
  const useTitle = chinese ? '仅本次使用' : 'Use once'
  const cancelTitle = chinese ? '取消' : 'Cancel'

  alert.setMessageText($(title))
  alert.setInformativeText($(description + '\n' + targetName + '\n' + fingerprint + commandHash.slice(0, 16) + '…'))
  alert.addButtonWithTitle($(useTitle))
  alert.addButtonWithTitle($(cancelTitle))

  const accessory = $.NSView.alloc.initWithFrame($.NSMakeRect(0, 0, 360, 72))
  const password = $.NSSecureTextField.alloc.initWithFrame($.NSMakeRect(0, 40, 360, 28))
  password.setPlaceholderString($(placeholder))
  const remember = $.NSButton.alloc.initWithFrame($.NSMakeRect(0, 8, 360, 24))
  remember.setButtonType($.NSSwitchButton)
  remember.setTitle($(rememberTitle))
  accessory.addSubview(password)
  if (!browser) accessory.addSubview(remember)
  alert.setAccessoryView(accessory)
  alert.window.setInitialFirstResponder(password)

  while (true) {
    const result = alert.runModal
    if (result == $.NSAlertSecondButtonReturn) return 'cancel\n'
    if (password.stringValue.js.length > 0) break
    const emptyMessage = chinese ? 'SSH 密码不能为空' : 'SSH password cannot be empty'
    alert.setInformativeText($(description + '\n' + targetName + '\n' + fingerprint + commandHash.slice(0, 16) + '…\n' + emptyMessage))
    alert.window.makeFirstResponder(password)
  }
  const action = remember.state == $.NSControlStateValueOn ? 'remember_10_minutes' : 'use_once'
  const secret = password.stringValue.js
  password.setStringValue($(''))
  return action + '\n' + secret
}
";
    let output = Command::new("osascript")
        .args([
            "-l",
            "JavaScript",
            "-e",
            SCRIPT,
            "--",
            target,
            command_sha256,
            language,
            if browser { "browser" } else { "ssh" },
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context(localized(
            language,
            "无法启动 macOS 安全输入窗口",
            "Cannot start the macOS credential window",
        ))?;
    if !output.status.success() {
        bail!(
            "{}: {}",
            localized(
                language,
                "macOS 安全输入窗口失败",
                "macOS credential window failed"
            ),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let mut text = Zeroizing::new(String::from_utf8(output.stdout).context(localized(
        language,
        "安全输入结果不是 UTF-8",
        "Credential response is not UTF-8",
    ))?);
    let (action, password) =
        text.split_once('\n')
            .map_or((text.trim(), ""), |(action, password)| {
                (
                    action.trim(),
                    password
                        .strip_suffix("\r\n")
                        .or_else(|| password.strip_suffix('\n'))
                        .unwrap_or(password),
                )
            });
    let response = PlatformResponse {
        action: action.to_owned(),
        password: password.to_owned(),
    };
    text.zeroize();
    Ok(response)
}

#[cfg(any(target_os = "macos", test))]
const MACOS_CONFIRM_TIMEOUT_SECONDS: &str = "120";

#[cfg(any(target_os = "macos", test))]
const MACOS_CONFIRM_JXA_SCRIPT: &str = r"
ObjC.import('Cocoa')

function run(argv) {
  const title = argv[0]
  const message = argv[1]
  const digest = argv[2]
  const chinese = argv[3] === 'zh-CN'
  const fullSession = argv[4] === '1'
  const alert = $.NSAlert.alloc.init
  const allowTitle = fullSession
    ? (chinese ? '确认授权' : 'Authorize')
    : (chinese ? '允许本次操作' : 'Allow once')
  const cancelTitle = chinese ? '取消' : 'Cancel'
  const note = fullSession
    ? (chinese ? '该操作将授权本次连接完全控制，直至断开、撤销或到期。' : 'Authorizes full control for the current connection.')
    : (chinese ? '仅允许本次操作，不收取密码、不缓存凭据。' : 'Allows this single operation only.')
  const suffix = digest.length > 0 ? ('\n[' + digest.slice(0, 16) + ']') : ''

  alert.setMessageText($(title))
  alert.setInformativeText($(message + '\n\n' + note + suffix))
  if (fullSession) {
    alert.setAlertStyle($.NSAlertStyleCritical)
    alert.addButtonWithTitle($(cancelTitle))
    alert.addButtonWithTitle($(allowTitle))
    alert.buttons.objectAtIndex(1).setKeyEquivalent($(''))
    const result = alert.runModal
    return result == $.NSAlertSecondButtonReturn ? 'allow' : 'cancel'
  }
  alert.addButtonWithTitle($(allowTitle))
  alert.addButtonWithTitle($(cancelTitle))
  const result = alert.runModal
  return result == $.NSAlertFirstButtonReturn ? 'allow' : 'cancel'
}
";

#[cfg(any(target_os = "macos", test))]
const MACOS_CONFIRM_WATCHDOG_SH: &str = r#"
parent_pid="$1"
timeout_secs="$2"
shift 2
osascript -l JavaScript -e "$1" -- "$2" "$3" "$4" "$5" "$6" &
child_pid=$!
trap 'kill -TERM "$child_pid" 2>/dev/null || true; sleep 1; kill -KILL "$child_pid" 2>/dev/null || true; exit 143' INT TERM HUP
elapsed=0
while kill -0 "$child_pid" 2>/dev/null; do
  if ! kill -0 "$parent_pid" 2>/dev/null || [ "$elapsed" -ge "$timeout_secs" ]; then
    kill -TERM "$child_pid" 2>/dev/null || true
    sleep 1
    kill -KILL "$child_pid" 2>/dev/null || true
    wait "$child_pid" 2>/dev/null || true
    exit 124
  fi
  sleep 1
  elapsed=$((elapsed + 1))
done
wait "$child_pid"
"#;

#[cfg(target_os = "macos")]
fn platform_confirm(
    title: &str,
    message: &str,
    command_sha256: &str,
    language: &str,
    full_session: bool,
) -> anyhow::Result<bool> {
    let parent_pid = std::process::id().to_string();
    let output = Command::new("/bin/sh")
        .args([
            "-c",
            MACOS_CONFIRM_WATCHDOG_SH,
            "remoteops-confirm-watchdog",
            &parent_pid,
            MACOS_CONFIRM_TIMEOUT_SECONDS,
            MACOS_CONFIRM_JXA_SCRIPT,
            title,
            message,
            command_sha256,
            language,
            if full_session { "1" } else { "0" },
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context(localized(
            language,
            "无法启动 macOS 操作确认窗口",
            "Cannot start the macOS confirmation dialog",
        ))?;
    if output.status.code() == Some(124) {
        bail!(localized(
            language,
            "macOS 操作确认窗口已超时或因父进程终止而取消",
            "macOS confirmation dialog timed out or was cancelled because the parent exited"
        ));
    }
    if !output.status.success() {
        bail!(
            "{}: {}",
            localized(
                language,
                "macOS 操作确认窗口失败",
                "macOS confirmation dialog failed"
            ),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let text = String::from_utf8(output.stdout).context(localized(
        language,
        "操作确认结果不是 UTF-8",
        "Confirmation response is not UTF-8",
    ))?;
    match text.trim() {
        "allow" => Ok(true),
        "cancel" => Ok(false),
        _ => bail!(localized(
            language,
            "操作确认窗口返回了未知操作",
            "The confirmation dialog returned an unknown action"
        )),
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn platform_confirm(
    _title: &str,
    _message: &str,
    _command_sha256: &str,
    language: &str,
    _full_session: bool,
) -> anyhow::Result<bool> {
    bail!(localized(
        language,
        "本机操作确认弹窗仅支持 Windows 和 macOS Controller",
        "Native confirmation dialogs support Windows and macOS Controllers only"
    ))
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn platform_prompt(
    _target: &str,
    _command_sha256: &str,
    language: &str,
    _browser: bool,
) -> anyhow::Result<PlatformResponse> {
    bail!(localized(
        language,
        "SSH 密码安全输入仅支持 Windows 和 macOS Controller",
        "SSH password prompting supports Windows and macOS Controllers only"
    ))
}

#[cfg(target_os = "windows")]
fn decode_platform_response(
    output: std::process::Output,
    language: &str,
) -> anyhow::Result<PlatformResponse> {
    if !output.status.success() {
        bail!(
            "{}: {}",
            localized(
                language,
                "Windows 安全输入窗口失败",
                "Windows credential window failed"
            ),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let mut text = Zeroizing::new(String::from_utf8(output.stdout).context(localized(
        language,
        "安全输入结果不是 UTF-8",
        "Credential response is not UTF-8",
    ))?);
    let response = serde_json::from_str(text.trim()).context(localized(
        language,
        "安全输入结果格式无效",
        "Invalid credential response format",
    ))?;
    text.zeroize();
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_language_overrides_controller_environment() {
        assert_eq!(prompt_language(Some("zh-CN")), "zh-CN");
        assert_eq!(prompt_language(Some("en-US")), "en-US");
        assert_eq!(
            prompt_language(None),
            remoteops_i18n::Language::detect().code()
        );
        assert_eq!(localized("zh-CN", "密码", "Password"), "密码");
        assert_eq!(localized("en-US", "密码", "Password"), "Password");
    }

    #[test]
    fn helper_accepts_target_language_and_retains_optional_legacy_argument() {
        let arguments = [
            "prompt",
            "--host",
            "example.invalid",
            "--username",
            "admin",
            "--command-sha256",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ];
        let old = Args::try_parse_from(arguments).unwrap();
        for language in ["zh-CN", "en-US"] {
            let args = Args::try_parse_from(arguments.into_iter().chain(["--language", language]))
                .unwrap();
            assert_eq!(args.language.as_deref(), Some(language));
        }
        assert_eq!(old.host, "example.invalid");
    }

    #[test]
    fn helper_accepts_confirm_purpose_without_ssh_fields() {
        let args = Args::try_parse_from([
            "prompt",
            "--purpose",
            "confirm",
            "--confirm-title",
            "允许本次操作",
            "--confirm-message",
            "RemoteOps 将执行：图形控件动作",
            "--command-sha256",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "--full-session",
        ])
        .expect("confirm 模式参数应解析成功");
        assert_eq!(args.purpose, "confirm");
        assert_eq!(args.confirm_title, "允许本次操作");
        assert!(args.full_session);

        assert!(
            Args::try_parse_from(["prompt", "--purpose", "unknown"]).is_err(),
            "未知 purpose 必须拒绝"
        );
    }

    #[test]
    fn macos_full_session_confirm_defaults_to_cancel_and_has_parent_watchdog() {
        assert!(MACOS_CONFIRM_JXA_SCRIPT.contains("if (fullSession)"));
        assert!(MACOS_CONFIRM_JXA_SCRIPT.contains("setAlertStyle($.NSAlertStyleCritical)"));
        assert!(
            MACOS_CONFIRM_JXA_SCRIPT.contains("buttons.objectAtIndex(1).setKeyEquivalent($(''))")
        );
        assert!(MACOS_CONFIRM_JXA_SCRIPT.contains("$.NSAlertSecondButtonReturn"));
        assert!(MACOS_CONFIRM_WATCHDOG_SH.contains("kill -0 \"$parent_pid\""));
        assert!(MACOS_CONFIRM_WATCHDOG_SH.contains("exit 124"));
        assert_eq!(MACOS_CONFIRM_TIMEOUT_SECONDS, "120");
    }
}
