//! `RemoteOps` AI 图形 Provider 抽象。

use async_trait::async_trait;
use remoteops_domain::{RequestId, SessionId, VisualActionResult, VisualObservation, VisualTarget};
use thiserror::Error;

#[cfg(windows)]
pub mod windows_provider;

#[cfg(windows)]
pub mod windows_mcp_stdio;

// 在任何托管 UIA 查询前加载标准控件代理，避免 PowerShell 动态调用栈使默认代理初始化失败。
#[cfg(windows)]
const UIA_CLIENT_INITIALIZATION: &str = include_str!("windows_uia_initialize.ps1");
#[cfg(windows)]
const CROSSDESK_UIA: &str = include_str!("windows_crossdesk.ps1");

/// 观察和动作共用相同的控件身份算法，区分同名、同类型的不同 UIA 实例。
#[cfg(windows)]
const UIA_CONTROL_HELPERS: &str = r"
function Safe-Text([string]$s) {
 if($null -eq $s){return ''}
 return [Text.Encoding]::UTF8.GetString([Text.Encoding]::UTF8.GetBytes($s))
}
function Get-RemoteOpsControlFingerprint($element,[string]$windowFingerprint) {
 $runtimeId=@($element.GetRuntimeId())
 if($runtimeId.Count -eq 0){throw 'uia_runtime_id_unavailable'}
 $identity=ConvertTo-Json -InputObject @($windowFingerprint,$runtimeId,(Safe-Text $element.Current.AutomationId),(Safe-Text $element.Current.Name),[string]$element.Current.ControlType.ProgrammaticName) -Compress -Depth 4
 $hash=[Security.Cryptography.SHA256]::Create()
 try{return [BitConverter]::ToString($hash.ComputeHash([Text.Encoding]::UTF8.GetBytes($identity))).Replace('-','').ToLowerInvariant()}finally{$hash.Dispose()}
}
function Test-RemoteOpsControlType([string]$actual,[string]$expected) {
 if([string]::IsNullOrEmpty($expected)){return $true}
 if($actual -ceq $expected){return $true}
 # 控制器允许传入 button 这类短名称，观察树使用 UIA 的标准 ControlType.Button。
 return $actual -ceq ('ControlType.' + $expected.Substring(0,1).ToUpperInvariant() + $expected.Substring(1).ToLowerInvariant())
}
function Get-RemoteOpsNodeRect($element) {
 # 不可见或已销毁的元素没有有效边界，返回空值避免污染观察结果。
 try {
  $bounds=$element.Current.BoundingRectangle
  if([double]::IsNaN($bounds.Width) -or [double]::IsInfinity($bounds.Width) -or $bounds.Width -le 0 -or $bounds.Height -le 0){return $null}
  return [pscustomobject]@{ x=[int][math]::Round($bounds.X); y=[int][math]::Round($bounds.Y); width=[int][math]::Round($bounds.Width); height=[int][math]::Round($bounds.Height) }
 } catch { return $null }
}
function Find-RemoteOpsControl($node,[int]$depth) {
 if($null -eq $node -or $depth -gt 8){return $null}
 if(-not $env:REMOTEOPS_TARGET_FINGERPRINT){throw 'uia_target_fingerprint_required'}
 $id=Safe-Text $node.Current.AutomationId; $nodeName=Safe-Text $node.Current.Name
 $nodeType=[string]$node.Current.ControlType.ProgrammaticName
 if(((-not $env:REMOTEOPS_AUTOMATION_ID) -or $id -ceq $env:REMOTEOPS_AUTOMATION_ID) -and ((-not $env:REMOTEOPS_NAME) -or $nodeName -ceq $env:REMOTEOPS_NAME) -and (Test-RemoteOpsControlType $nodeType $env:REMOTEOPS_CONTROL_TYPE)){
   if((Get-RemoteOpsControlFingerprint $node $env:REMOTEOPS_WINDOW_FINGERPRINT) -ceq $env:REMOTEOPS_TARGET_FINGERPRINT){return $node}
 }
 # Explorer 的文件项目只出现在 ListView 的 RawView 子树中，与观察树保持一致。
 $walker=if($id -ceq 'listview'){[System.Windows.Automation.TreeWalker]::RawViewWalker}else{[System.Windows.Automation.TreeWalker]::ControlViewWalker}; $child=$walker.GetFirstChild($node)
 while($null -ne $child){$found=Find-RemoteOpsControl $child ($depth+1); if($null -ne $found){return $found}; $child=$walker.GetNextSibling($child)}
 return $null
}
";

/// 在实际执行 UIA 的子进程中重新校验窗口，避免前置观察与输入之间切换了前台。
#[cfg(windows)]
const TARGET_WINDOW_GUARD: &str = r#"
Add-Type @'
using System; using System.Text; using System.Runtime.InteropServices;
public static class RemoteOpsTarget {
 [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
 [DllImport("user32.dll")] public static extern IntPtr GetProcessWindowStation();
 [DllImport("user32.dll")] public static extern IntPtr GetThreadDesktop(uint threadId);
 [DllImport("user32.dll", SetLastError=true)] public static extern IntPtr OpenInputDesktop(uint flags, bool inherit, uint access);
 [DllImport("user32.dll")] public static extern bool CloseDesktop(IntPtr desktop);
 [DllImport("user32.dll", CharSet=CharSet.Unicode, SetLastError=true)] public static extern bool GetUserObjectInformation(IntPtr handle, int index, StringBuilder name, int size, out int needed);
 [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
 [DllImport("user32.dll", SetLastError=true)] public static extern bool GetGUIThreadInfo(uint idThread, ref GUITHREADINFO info);
 [StructLayout(LayoutKind.Sequential)] public struct GUITHREADINFO { public uint cbSize; public uint flags; public IntPtr hwndActive; public IntPtr hwndFocus; public IntPtr hwndCapture; public IntPtr hwndMenuOwner; public IntPtr hwndMoveSize; public IntPtr hwndCaret; public RECT rcCaret; }
 [DllImport("user32.dll")] public static extern IntPtr GetAncestor(IntPtr h, uint flags);
 [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
 [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, StringBuilder text, int count);
 [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT rect);
 [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr dpiContext);
 [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
 [DllImport("user32.dll")] public static extern IntPtr MonitorFromRect(ref RECT lprc, uint dwFlags);
 [DllImport("shcore.dll")] public static extern int GetDpiForMonitor(IntPtr hmonitor, int dpiType, out uint dpiX, out uint dpiY);
 [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left; public int Top; public int Right; public int Bottom; }
 public static void EnablePerMonitorDpiAwareness() {
  try { if (SetProcessDpiAwarenessContext(new IntPtr(-4))) return; } catch {}
  try { SetProcessDPIAware(); } catch {}
 }
 public static uint QueryRectDpi(int left, int top, int right, int bottom) {
  try {
   RECT rc = new RECT { Left = left, Top = top, Right = right, Bottom = bottom };
   IntPtr mon = MonitorFromRect(ref rc, 2);
   if (mon != IntPtr.Zero) {
    uint dx = 96, dy = 96;
    if (GetDpiForMonitor(mon, 0, out dx, out dy) == 0 && dx >= 72 && dx <= 960) return dx;
   }
  } catch {}
  return 96;
 }
}
'@
[RemoteOpsTarget]::EnablePerMonitorDpiAwareness()
function Get-RemoteOpsForeground {
 $handle=[RemoteOpsTarget]::GetForegroundWindow()
 if($handle -ne [IntPtr]::Zero){return [pscustomobject]@{handle=$handle; source='GetForegroundWindow'; gui_error=$null}}
 $info=New-Object RemoteOpsTarget+GUITHREADINFO
 $info.cbSize=[Runtime.InteropServices.Marshal]::SizeOf($info)
 $available=[RemoteOpsTarget]::GetGUIThreadInfo(0,[ref]$info)
 $guiError=if($available){0}else{[Runtime.InteropServices.Marshal]::GetLastWin32Error()}
 if($available -and $info.hwndActive -ne [IntPtr]::Zero){return [pscustomobject]@{handle=$info.hwndActive; source='GetGUIThreadInfo'; gui_error=$guiError}}
 return [pscustomobject]@{handle=[IntPtr]::Zero; source='unavailable'; gui_error=$guiError}
}
function Get-RemoteOpsDesktopContext {
 function Get-ObjectName([IntPtr]$handle) {
  if($handle -eq [IntPtr]::Zero){return ''}
  $buffer=New-Object Text.StringBuilder 512; $needed=0
  if(-not [RemoteOpsTarget]::GetUserObjectInformation($handle,2,$buffer,1024,[ref]$needed)){return ''}
  return $buffer.ToString()
 }
 $session=(Get-Process -Id $PID).SessionId
 $station=Get-ObjectName ([RemoteOpsTarget]::GetProcessWindowStation())
 $desktop=Get-ObjectName ([RemoteOpsTarget]::GetThreadDesktop([RemoteOpsTarget]::GetCurrentThreadId()))
 $input=[RemoteOpsTarget]::OpenInputDesktop(0,$false,1); $inputError=[Runtime.InteropServices.Marshal]::GetLastWin32Error()
 try{$inputName=Get-ObjectName $input}finally{if($input -ne [IntPtr]::Zero){[void][RemoteOpsTarget]::CloseDesktop($input)}}
 $reason=if($session -eq 0){'session_zero'}elseif($station -ine 'WinSta0'){'noninteractive_window_station'}elseif($desktop -ine 'Default' -or $inputName -ine 'Default'){'input_desktop_unavailable_or_secure'}else{$null}
 $foreground=Get-RemoteOpsForeground
 return [pscustomobject]@{interactive=($null -eq $reason); reason=$reason; process_session_id=$session; window_station=$station; thread_desktop=$desktop; input_desktop=$inputName; input_desktop_error=if($input -eq [IntPtr]::Zero){$inputError}else{0}; apartment_state=[string][Threading.Thread]::CurrentThread.ApartmentState; foreground_handle=$foreground.handle.ToInt64(); foreground_source=$foreground.source; gui_thread_info_error=$foreground.gui_error}
}
function Assert-RemoteOpsTarget {
 $context=Get-RemoteOpsDesktopContext
 if(-not $context.interactive){throw $context.reason}
 $handle=(Get-RemoteOpsForeground).handle
 if($handle -eq [IntPtr]::Zero){throw 'foreground_window_unavailable'}
 $handle=[RemoteOpsTarget]::GetAncestor($handle,2)
 $windowPid=[uint32]0; [void][RemoteOpsTarget]::GetWindowThreadProcessId($handle,[ref]$windowPid)
 $owner=Get-Process -Id $windowPid -ErrorAction Stop
 if($owner.SessionId -eq 0 -or $owner.SessionId -ne (Get-Process -Id $PID).SessionId){throw 'interactive_session_mismatch'}
 $title=New-Object Text.StringBuilder 512; [void][RemoteOpsTarget]::GetWindowText($handle,$title,$title.Capacity)
 $rect=New-Object RemoteOpsTarget+RECT
 if(-not [RemoteOpsTarget]::GetWindowRect($handle,[ref]$rect)){throw 'target_window_unavailable'}
 $hash=[Security.Cryptography.SHA256]::Create()
 try{$actual=[BitConverter]::ToString($hash.ComputeHash([Text.Encoding]::UTF8.GetBytes("$windowPid|$($title.ToString())|$($rect.Left)|$($rect.Top)|$($rect.Right)|$($rect.Bottom)"))).Replace('-','').ToLowerInvariant()}finally{$hash.Dispose()}
 if($actual -cne $env:REMOTEOPS_WINDOW_FINGERPRINT){throw 'foreground_target_changed'}
 return $handle
}
function Assert-RemoteOpsTargetUnchanged([IntPtr]$initialHandle) {
 # 拖拽和窗口按钮会改变窗口位置、尺寸甚至标题，完整指纹复核必然失效；
 # 窗口句柄在移动或改标题时保持不变，只在真正切换前台时才变化。
 $current=(Get-RemoteOpsForeground).handle
 if($current -eq [IntPtr]::Zero){throw 'foreground_window_unavailable'}
 $current=[RemoteOpsTarget]::GetAncestor($current,2)
 if($current -ne $initialHandle){throw 'foreground_window_changed'}
}
"#;

/// Win32 `SendInput` 统一辅助类，支持非密码控件的 Unicode 文本输入兜底与扩展键发送。
#[cfg(windows)]
const UNICODE_SENDINPUT_HELPER: &str = r#"
if (-not ('RemoteOpsUnicodeInput' -as [type])) { Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class RemoteOpsUnicodeInput {
  private const uint INPUT_KEYBOARD = 1;
  private const uint KEYEVENTF_EXTENDEDKEY = 0x0001;
  private const uint KEYEVENTF_KEYUP = 0x0002;
  private const uint KEYEVENTF_UNICODE = 0x0004;
  private const ushort VK_RETURN = 0x0D;
  [StructLayout(LayoutKind.Sequential)]
  public struct INPUT {
    public uint type;
    public InputUnion u;
  }
  [StructLayout(LayoutKind.Explicit)]
  public struct InputUnion {
    [FieldOffset(0)] public MOUSEINPUT mi;
    [FieldOffset(0)] public KEYBDINPUT ki;
    [FieldOffset(0)] public HARDWAREINPUT hi;
  }
  [StructLayout(LayoutKind.Sequential)]
  public struct MOUSEINPUT {
    public int dx; public int dy; public uint mouseData; public uint dwFlags; public uint time; public IntPtr dwExtraInfo;
  }
  [StructLayout(LayoutKind.Sequential)]
  public struct KEYBDINPUT {
    public ushort wVk; public ushort wScan; public uint dwFlags; public uint time; public IntPtr dwExtraInfo;
  }
  [StructLayout(LayoutKind.Sequential)]
  public struct HARDWAREINPUT {
    public uint uMsg; public ushort wParamL; public ushort wParamH;
  }
  [StructLayout(LayoutKind.Sequential)]
  public struct RECT { public int Left; public int Top; public int Right; public int Bottom; }
  [StructLayout(LayoutKind.Sequential)]
  public struct GUITHREADINFO {
    public uint cbSize; public uint flags; public IntPtr hwndActive; public IntPtr hwndFocus;
    public IntPtr hwndCapture; public IntPtr hwndMenuOwner; public IntPtr hwndMoveSize; public IntPtr hwndCaret; public RECT rcCaret;
  }
  [DllImport("user32.dll", SetLastError=true)]
  private static extern uint SendInput(uint nInputs, INPUT[] pInputs, int cbSize);
  [DllImport("user32.dll")]
  private static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll", SetLastError=true)]
  private static extern bool GetGUIThreadInfo(uint idThread, ref GUITHREADINFO info);
  [DllImport("user32.dll")]
  private static extern IntPtr GetAncestor(IntPtr h, uint flags);
  private static void EnsureForegroundRoot(IntPtr expectedRoot) {
    IntPtr current = GetForegroundWindow();
    if (current == IntPtr.Zero) {
      GUITHREADINFO info = new GUITHREADINFO();
      info.cbSize = (uint)Marshal.SizeOf(typeof(GUITHREADINFO));
      if (GetGUIThreadInfo(0, ref info)) { current = info.hwndActive; }
    }
    if (current == IntPtr.Zero) throw new InvalidOperationException("foreground_window_unavailable");
    if (GetAncestor(current, 2) != expectedRoot) throw new InvalidOperationException("foreground_window_changed");
  }
  private static void Dispatch(INPUT[] inputs) {
    int size = Marshal.SizeOf(typeof(INPUT));
    uint sent = SendInput((uint)inputs.Length, inputs, size);
    if (sent != (uint)inputs.Length) {
      throw new InvalidOperationException("SendInput failed with Win32 error " + Marshal.GetLastWin32Error());
    }
  }
  public static void SendVirtualKey(ushort vk, bool extended) {
    uint baseFlags = extended ? KEYEVENTF_EXTENDEDKEY : 0;
    INPUT[] inputs = new INPUT[2];
    inputs[0].type = INPUT_KEYBOARD;
    inputs[0].u.ki.wVk = vk;
    inputs[0].u.ki.dwFlags = baseFlags;
    inputs[1].type = INPUT_KEYBOARD;
    inputs[1].u.ki.wVk = vk;
    inputs[1].u.ki.dwFlags = baseFlags | KEYEVENTF_KEYUP;
    Dispatch(inputs);
  }
  public static void SendUnicodeText(IntPtr expectedRoot, string text) {
    if (string.IsNullOrEmpty(text)) return;
    for (int i = 0; i < text.Length; i++) {
      EnsureForegroundRoot(expectedRoot);
      char ch = text[i];
      if (char.IsControl(ch)) {
        throw new InvalidOperationException("control_character_not_allowed");
      }
      if (char.IsHighSurrogate(ch) && i + 1 < text.Length && char.IsLowSurrogate(text[i + 1])) {
        char low = text[++i];
        INPUT[] pair = new INPUT[4];
        pair[0].type = INPUT_KEYBOARD; pair[0].u.ki.wScan = ch; pair[0].u.ki.dwFlags = KEYEVENTF_UNICODE;
        pair[1].type = INPUT_KEYBOARD; pair[1].u.ki.wScan = low; pair[1].u.ki.dwFlags = KEYEVENTF_UNICODE;
        pair[2].type = INPUT_KEYBOARD; pair[2].u.ki.wScan = low; pair[2].u.ki.dwFlags = KEYEVENTF_UNICODE | KEYEVENTF_KEYUP;
        pair[3].type = INPUT_KEYBOARD; pair[3].u.ki.wScan = ch; pair[3].u.ki.dwFlags = KEYEVENTF_UNICODE | KEYEVENTF_KEYUP;
        Dispatch(pair);
        continue;
      }
      INPUT[] inputs = new INPUT[2];
      inputs[0].type = INPUT_KEYBOARD; inputs[0].u.ki.wScan = ch; inputs[0].u.ki.dwFlags = KEYEVENTF_UNICODE;
      inputs[1].type = INPUT_KEYBOARD; inputs[1].u.ki.wScan = ch; inputs[1].u.ki.dwFlags = KEYEVENTF_UNICODE | KEYEVENTF_KEYUP;
      Dispatch(inputs);
    }
  }
}
'@ }
"#;

#[cfg(windows)]
fn hidden_powershell_command() -> tokio::process::Command {
    let executable = std::env::var_os("SystemRoot")
        .map(|root| {
            std::path::PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
        })
        .filter(|path| path.is_file())
        .unwrap_or_else(|| std::path::PathBuf::from("powershell.exe"));
    let mut command = tokio::process::Command::new(executable);
    // 后台采集进程不能弹出控制台或抢占 RDP 前台窗口。
    command.creation_flags(0x0800_0000);
    command.kill_on_drop(true);
    command
}

/// 限制桌面调用时长，超时后回收子进程并记录明确错误。
#[cfg(windows)]
async fn run_desktop_command(
    mut command: tokio::process::Command,
) -> Result<std::process::Output, VisualProviderError> {
    command.env_remove("REMOTEOPS_VALIDATED_GFX_DLL");
    // 保持只读映像锁直到受监管的子进程结束，避免校验后被替换。
    let _image = if let Some(expected) = option_env!("REMOTEOPS_CROSSDESK_CAPTURE_SHA256") {
        use sha2::{Digest, Sha256};
        use std::os::windows::fs::OpenOptionsExt;
        let path = std::env::current_exe()
            .map_err(|e| VisualProviderError::Protocol(e.to_string()))?
            .with_file_name("remoteops-crossdesk-native.dll");
        let mut image = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&path)
            .map_err(|_| VisualProviderError::Protocol("定制包缺少 CrossDesk 现场组件".into()))?;
        let mut hasher = Sha256::new();
        std::io::copy(&mut image, &mut hasher)
            .map_err(|e| VisualProviderError::Protocol(e.to_string()))?;
        if !expected.eq_ignore_ascii_case(&format!("{:x}", hasher.finalize())) {
            return Err(VisualProviderError::Rejected(
                "CrossDesk 现场组件摘要不一致".into(),
            ));
        }
        command.env("REMOTEOPS_VALIDATED_GFX_DLL", path);
        Some(image)
    } else {
        None
    };
    if let Ok(result) =
        tokio::time::timeout(std::time::Duration::from_secs(30), command.output()).await
    {
        result.map_err(|error| {
            tracing::error!(%error, "visual provider process failed");
            VisualProviderError::Protocol(format!("桌面子进程执行失败：{error}"))
        })
    } else {
        tracing::error!("visual provider process timed out after 30 seconds");
        Err(VisualProviderError::Protocol(
            "桌面子进程超时（30 秒），已请求终止".into(),
        ))
    }
}

/// Provider 运行错误。
#[derive(Debug, Error)]
pub enum VisualProviderError {
    /// 当前没有可用的交互式桌面。
    #[error("没有可用的交互式桌面")]
    NoInteractiveDesktop,
    /// Provider 尚未连接或已停止。
    #[error("图形 Provider 未连接")]
    Unavailable,
    /// Provider 返回了安全拒绝。
    #[error("图形操作被拒绝：{0}")]
    Rejected(String),
    /// Provider 协议或进程错误。
    #[error("图形 Provider 错误：{0}")]
    Protocol(String),
}

/// 交互式 Windows 图形 Provider 的最小接口。
#[async_trait]
pub trait VisualProvider: Send + Sync {
    /// 获取当前桌面状态；`display_id` 为 `None` 时默认截取主屏。
    async fn observe(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        include_screenshot: bool,
        include_ui_tree: bool,
        display_id: Option<&str>,
    ) -> Result<VisualObservation, VisualProviderError>;

    /// 按已观察到的窗口指纹前置激活指定顶级窗口。
    async fn focus_window(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        window_fingerprint: &str,
    ) -> Result<VisualActionResult, VisualProviderError>;

    /// 等待 Provider 内部状态条件满足。
    async fn wait_for(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        condition: &str,
        timeout_millis: u64,
    ) -> Result<VisualObservation, VisualProviderError>;

    /// 调用 UIA 控件动作。
    async fn invoke(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        target: &VisualTarget,
        action: &str,
    ) -> Result<VisualActionResult, VisualProviderError>;

    /// 向 UIA 文本控件输入文字。
    async fn type_text(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        target: &VisualTarget,
        text: &str,
    ) -> Result<VisualActionResult, VisualProviderError>;

    /// 发送经过坐标校验的输入回退。
    async fn send_input(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        target: &VisualTarget,
        input: &str,
    ) -> Result<VisualActionResult, VisualProviderError>;

    /// 停止当前图形会话。
    async fn stop(&self, session_id: SessionId) -> Result<(), VisualProviderError>;
}

/// 默认 Provider，明确报告当前宿主没有交互式图形能力。
#[derive(Default)]
pub struct UnavailableVisualProvider;

/// Windows 用户 Session 中的真实图形 Provider。
///
/// 默认使用本机 UIA/截图适配器；配置 `REMOTEOPS_WINDOWS_MCP_ENABLED=1` 时，
/// Provider 会先校验并监管锁定版本的 Windows-MCP，再通过用户 Session 的
/// Named Pipe 建立外部 Provider 生命周期边界。
#[cfg(windows)]
pub struct WindowsVisualProvider {
    mcp_supervisor: tokio::sync::Mutex<Option<windows_provider::WindowsMcpSupervisor>>,
    stdio_mcp: tokio::sync::Mutex<Option<windows_mcp_stdio::WindowsMcpStdioClient>>,
    stdio_config: Option<windows_provider::WindowsMcpConfig>,
    mcp_configuration_error: Option<String>,
}

#[cfg(windows)]
impl Default for WindowsVisualProvider {
    fn default() -> Self {
        let (mcp_supervisor, mut mcp_configuration_error) =
            match windows_provider::WindowsMcpSupervisor::from_environment() {
                Ok(supervisor) => (supervisor, None),
                Err(error) => {
                    tracing::error!(%error, "Windows-MCP configuration rejected");
                    (None, Some(error))
                }
            };
        let stdio_config = if std::env::var("REMOTEOPS_WINDOWS_MCP_ENABLED")
            .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            && std::env::var("REMOTEOPS_WINDOWS_MCP_PROTOCOL")
                .map_or(true, |value| !value.eq_ignore_ascii_case("remoteops-pipe"))
        {
            match (
                std::env::var_os("REMOTEOPS_WINDOWS_MCP_PATH"),
                std::env::var("REMOTEOPS_WINDOWS_MCP_SHA256"),
            ) {
                (Some(executable), Ok(sha256)) => {
                    let config = windows_provider::WindowsMcpConfig {
                        executable: executable.into(),
                        sha256,
                    };
                    config.validate().map_or_else(
                        |error| {
                            tracing::error!(%error, "Windows-MCP stdio configuration rejected");
                            None
                        },
                        |()| Some(config),
                    )
                }
                _ => None,
            }
        } else {
            None
        };
        let stdio_enabled = std::env::var("REMOTEOPS_WINDOWS_MCP_ENABLED")
            .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            && std::env::var("REMOTEOPS_WINDOWS_MCP_PROTOCOL")
                .map_or(true, |value| !value.eq_ignore_ascii_case("remoteops-pipe"));
        if stdio_enabled && stdio_config.is_none() && mcp_configuration_error.is_none() {
            mcp_configuration_error =
                Some("已启用 Windows-MCP stdio，但路径或 SHA-256 配置无效".to_owned());
        }
        Self {
            mcp_supervisor: tokio::sync::Mutex::new(mcp_supervisor),
            stdio_mcp: tokio::sync::Mutex::new(None),
            stdio_config,
            mcp_configuration_error,
        }
    }
}

#[cfg(windows)]
impl WindowsVisualProvider {
    async fn ensure_mcp_started(&self) -> Result<(), VisualProviderError> {
        if let Some(error) = &self.mcp_configuration_error {
            return Err(VisualProviderError::Protocol(format!(
                "Windows-MCP 配置无效：{error}"
            )));
        }
        let mut supervisor = self.mcp_supervisor.lock().await;
        if let Some(supervisor) = supervisor.as_mut() {
            supervisor.start().map_err(|error| {
                VisualProviderError::Protocol(format!("Windows-MCP 启动失败：{error}"))
            })?;
        }
        drop(supervisor);
        if let Some(config) = self.stdio_config.as_ref() {
            let mut client = self.stdio_mcp.lock().await;
            if client.as_mut().is_some_and(|client| !client.is_usable())
                && let Some(mut stopped) = client.take()
            {
                stopped.stop().await;
            }
            if client.is_none() {
                let mut started = windows_mcp_stdio::WindowsMcpStdioClient::start(config)
                    .await
                    .map_err(|error| {
                        VisualProviderError::Protocol(format!(
                            "Windows-MCP stdio 启动失败：{error}"
                        ))
                    })?;
                let tools = started.list_tools().await.map_err(|error| {
                    VisualProviderError::Protocol(format!("Windows-MCP 工具发现失败：{error}"))
                })?;
                if !tools.iter().any(|tool| tool == "Snapshot")
                    || !tools.iter().any(|tool| tool == "Screenshot")
                {
                    started.stop().await;
                    return Err(VisualProviderError::Protocol(
                        "Windows-MCP 缺少 Snapshot/Screenshot 工具".into(),
                    ));
                }
                *client = Some(started);
            }
        }
        Ok(())
    }

    async fn observe_external_mcp(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        include_screenshot: bool,
        include_ui_tree: bool,
    ) -> Result<Option<VisualObservation>, VisualProviderError> {
        let mut supervisor = self.mcp_supervisor.lock().await;
        if self.stdio_config.is_some() {
            return Ok(None);
        }
        let Some(supervisor) = supervisor.as_mut() else {
            return Ok(None);
        };
        let value = supervisor
            .request(&windows_provider::ProviderCommand::Observe {
                screenshot: include_screenshot,
                ui_tree: include_ui_tree,
            })
            .await
            .map_err(|error| {
                VisualProviderError::Protocol(format!("Windows-MCP 观察失败：{error}"))
            })?;
        let mut observation: VisualObservation =
            serde_json::from_value(value).map_err(|error| {
                VisualProviderError::Protocol(format!("Windows-MCP 观察结果无效：{error}"))
            })?;
        observation.request_id = request_id;
        observation.session_id = session_id;
        Ok(Some(observation))
    }

    async fn verify_foreground_target(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        target: &VisualTarget,
    ) -> Result<VisualObservation, VisualProviderError> {
        let expected = match target {
            VisualTarget::Control {
                window_fingerprint, ..
            }
            | VisualTarget::Coordinate {
                window_fingerprint, ..
            } => window_fingerprint,
        };
        let observation = self
            .observe_desktop(request_id, session_id, false, true, None)
            .await?;
        if observation.active_window_fingerprint.as_deref() != Some(expected.as_str()) {
            return Err(VisualProviderError::Rejected(
                "目标窗口已不是当前前台窗口，拒绝图形输入".into(),
            ));
        }
        Ok(observation)
    }

    #[allow(clippy::too_many_lines)]
    async fn focus_window_native(
        &self,
        window_fingerprint: &str,
    ) -> Result<FocusedWindowIdentity, VisualProviderError> {
        let fingerprint = window_fingerprint.trim();
        if fingerprint.is_empty() {
            return Err(VisualProviderError::Rejected(
                "window_fingerprint 不能为空".into(),
            ));
        }
        let script = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$desktopContext = Get-RemoteOpsDesktopContext
if (-not $desktopContext.interactive) { throw $desktopContext.reason }
if (-not ('RemoteOpsFocus' -as [type])) { Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class RemoteOpsFocus {
  public delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumWindowsProc cb, IntPtr lParam);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
  [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr hWnd);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int nCmdShow);
  [DllImport("user32.dll")] public static extern bool AllowSetForegroundWindow(uint dwProcessId);
  [DllImport("user32.dll")] public static extern bool AttachThreadInput(uint idAttach, uint idAttachTo, bool fAttach);
  [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr hWnd);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
}
'@ }
$script:foundHandle = [IntPtr]::Zero
$script:foundPid = [uint32]0
$targetFp = $env:REMOTEOPS_WINDOW_FINGERPRINT
$callback = [RemoteOpsFocus+EnumWindowsProc]{ param($handle, $unused)
  if (-not [RemoteOpsFocus]::IsWindowVisible($handle)) { return $true }
  $text = New-Object Text.StringBuilder 512
  [void][RemoteOpsTarget]::GetWindowText($handle, $text, $text.Capacity)
  if ($text.Length -eq 0) { return $true }
  $windowPid = [uint32]0
  [void][RemoteOpsTarget]::GetWindowThreadProcessId($handle, [ref]$windowPid)
  $rect = New-Object RemoteOpsTarget+RECT
  if (-not [RemoteOpsTarget]::GetWindowRect($handle, [ref]$rect)) { return $true }
  $hash = [Security.Cryptography.SHA256]::Create()
  try {
    $fp = [BitConverter]::ToString($hash.ComputeHash([Text.Encoding]::UTF8.GetBytes("$windowPid|$($text.ToString())|$($rect.Left)|$($rect.Top)|$($rect.Right)|$($rect.Bottom)"))).Replace('-','').ToLowerInvariant()
  } finally { $hash.Dispose() }
  if ($fp -ceq $targetFp) {
    $script:foundHandle = $handle
    $script:foundPid = $windowPid
    return $false
  }
  return $true
}
[void][RemoteOpsFocus]::EnumWindows($callback, [IntPtr]::Zero)
if ($script:foundHandle -eq [IntPtr]::Zero) { throw 'target_window_not_found' }
$owner = Get-Process -Id $script:foundPid -ErrorAction Stop
$currentSession = (Get-Process -Id $PID).SessionId
if ($owner.SessionId -eq 0 -or $owner.SessionId -ne $currentSession) { throw 'interactive_session_mismatch' }
$recheck = Get-RemoteOpsDesktopContext
if (-not $recheck.interactive) { throw $recheck.reason }
if ([RemoteOpsFocus]::IsIconic($script:foundHandle)) {
  [void][RemoteOpsFocus]::ShowWindow($script:foundHandle, 9)
}
$fgHandle = (Get-RemoteOpsForeground).handle
$fgPid = [uint32]0
$fgThread = if ($fgHandle -ne [IntPtr]::Zero) { [RemoteOpsTarget]::GetWindowThreadProcessId($fgHandle, [ref]$fgPid) } else { [uint32]0 }
$targetPidOut = [uint32]0
$targetThread = [RemoteOpsTarget]::GetWindowThreadProcessId($script:foundHandle, [ref]$targetPidOut)
$curThread = [RemoteOpsTarget]::GetCurrentThreadId()
[void][RemoteOpsFocus]::AllowSetForegroundWindow([uint32]0xFFFFFFFF)
$attachedFg = $false
$attachedTarget = $false
try {
  if ($fgThread -ne 0 -and $fgThread -ne $curThread) {
    $attachedFg = [RemoteOpsFocus]::AttachThreadInput($curThread, $fgThread, $true)
  }
  if ($targetThread -ne 0 -and $targetThread -ne $curThread -and $targetThread -ne $fgThread) {
    $attachedTarget = [RemoteOpsFocus]::AttachThreadInput($curThread, $targetThread, $true)
  }
  [void][RemoteOpsFocus]::BringWindowToTop($script:foundHandle)
  [void][RemoteOpsFocus]::SetForegroundWindow($script:foundHandle)
} finally {
  if ($attachedTarget) { [void][RemoteOpsFocus]::AttachThreadInput($curThread, $targetThread, $false) }
  if ($attachedFg) { [void][RemoteOpsFocus]::AttachThreadInput($curThread, $fgThread, $false) }
}
Start-Sleep -Milliseconds 120
[pscustomobject]@{
  ok = $true
  window_id = "0x$('{0:x}' -f $script:foundHandle.ToInt64())"
  process_id = $script:foundPid
  session_id = [string]$owner.SessionId
} | ConvertTo-Json -Compress
"#;
        let script = format!("{TARGET_WINDOW_GUARD}\n{script}");
        let mut command = hidden_powershell_command();
        command.args([
            "-NoProfile",
            "-NonInteractive",
            "-STA",
            "-WindowStyle",
            "Hidden",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ]);
        command.env("REMOTEOPS_WINDOW_FINGERPRINT", fingerprint);
        let output = run_desktop_command(command).await?;
        if !output.status.success() {
            return Err(VisualProviderError::Rejected(
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ));
        }
        let parsed: serde_json::Value = serde_json::from_slice(&output.stdout)
            .map_err(|e| VisualProviderError::Protocol(format!("窗口激活结果无效：{e}")))?;
        let window_id = parsed
            .get("window_id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| VisualProviderError::Protocol("窗口激活结果缺少 window_id".into()))?
            .to_owned();
        let process_id = parsed
            .get("process_id")
            .and_then(serde_json::Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| VisualProviderError::Protocol("窗口激活结果缺少 process_id".into()))?;
        let session_id = parsed
            .get("session_id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| VisualProviderError::Protocol("窗口激活结果缺少 session_id".into()))?
            .to_owned();
        Ok(FocusedWindowIdentity {
            window_handle: window_id,
            pid: process_id,
            windows_session: session_id,
        })
    }

    #[allow(clippy::too_many_lines)]
    async fn invoke_uia(
        &self,
        target: &VisualTarget,
        action: &str,
    ) -> Result<String, VisualProviderError> {
        let VisualTarget::Control {
            window_fingerprint,
            automation_id,
            name,
            control_type,
            target_fingerprint,
            ..
        } = target
        else {
            return Err(VisualProviderError::Rejected(
                "坐标目标必须经过单独审批，当前拒绝回退输入".into(),
            ));
        };
        if !is_supported_uia_action(action) {
            return Err(VisualProviderError::Rejected(format!(
                "不支持的 UIA 动作：{action}"
            )));
        }
        let script = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
if (-not ('RemoteOpsCom' -as [type])) { Add-Type @'
using System; using System.Runtime.InteropServices;
public static class RemoteOpsCom { [DllImport("ole32.dll")] public static extern int CoInitializeEx(IntPtr p, uint f); [DllImport("ole32.dll")] public static extern void CoUninitialize(); }
'@ }
if (-not ('RemoteOpsUser32' -as [type])) { Add-Type @'
using System; using System.Runtime.InteropServices;
public static class RemoteOpsUser32 { [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow(); }
'@ }
$comResult=[RemoteOpsCom]::CoInitializeEx([IntPtr]::Zero,0x2); if ($comResult -lt 0) { throw 'UIA COM initialization failed' }
try {
$targetHandle=Assert-RemoteOpsTarget
$root=[System.Windows.Automation.AutomationElement]::FromHandle($targetHandle)
if($null -eq $root){ throw '没有可验证的前台窗口' }
if(-not $env:REMOTEOPS_AUTOMATION_ID -and -not $env:REMOTEOPS_NAME){throw 'UIA 目标缺少 automation_id 或 name'}
$element=Find-RemoteOpsControl $root 0
if($null -eq $element){throw '前台窗口中未找到 UIA 目标'}
$action=$env:REMOTEOPS_UIA_ACTION
$usedPattern=''
if($action -eq 'press_enter') {
  [void](Assert-RemoteOpsTarget)
  Add-Type -AssemblyName System.Windows.Forms
  [void]$element.SetFocus()
  Assert-RemoteOpsTargetUnchanged $targetHandle
  [System.Windows.Forms.SendKeys]::SendWait('{ENTER}')
  $usedPattern='SendKeys(Enter)'
} elseif($action -eq 'toggle') {
  $pattern=$element.GetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern)
  [void](Assert-RemoteOpsTarget)
  $pattern.Toggle()
  $usedPattern='TogglePattern'
} elseif($action -eq 'select') {
  $pattern=$element.GetCurrentPattern([System.Windows.Automation.SelectionItemPattern]::Pattern)
  [void](Assert-RemoteOpsTarget)
  $pattern.Select()
  $usedPattern='SelectionItemPattern'
} elseif($action -eq 'expand') {
  $pattern=$element.GetCurrentPattern([System.Windows.Automation.ExpandCollapsePattern]::Pattern)
  [void](Assert-RemoteOpsTarget)
  $pattern.Expand()
  $usedPattern='ExpandCollapsePattern.Expand'
} elseif($action -eq 'collapse') {
  $pattern=$element.GetCurrentPattern([System.Windows.Automation.ExpandCollapsePattern]::Pattern)
  [void](Assert-RemoteOpsTarget)
  $pattern.Collapse()
  $usedPattern='ExpandCollapsePattern.Collapse'
} elseif($action -eq 'scroll_up' -or $action -eq 'scroll_down') {
  $pattern=$element.GetCurrentPattern([System.Windows.Automation.ScrollPattern]::Pattern)
  [void](Assert-RemoteOpsTarget)
  $amount=if($action -eq 'scroll_up'){[System.Windows.Automation.ScrollAmount]::SmallDecrement}else{[System.Windows.Automation.ScrollAmount]::SmallIncrement}
  $pattern.ScrollVertical($amount)
  $usedPattern=if($action -eq 'scroll_up'){'ScrollPattern.SmallDecrement'}else{'ScrollPattern.SmallIncrement'}
} elseif($action -in @('invoke','click','submit')) {
  $invokePattern=$null
  $supportsInvoke=$element.TryGetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern,[ref]$invokePattern)
  if($supportsInvoke -and $env:REMOTEOPS_VALIDATED_GFX_DLL) {
    [void](Assert-RemoteOpsTarget)
    [RemoteOpsCrossDesk]::Act($targetHandle,$element.GetRuntimeId(),1,'')
    $usedPattern='CrossDesk.InvokePattern'
  } elseif($supportsInvoke) {
    [void](Assert-RemoteOpsTarget)
    $invokePattern.Invoke()
    $usedPattern='InvokePattern'
  } elseif($action -in @('click','invoke')) {
    $fallback=$null
    if($element.TryGetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern,[ref]$fallback)) {
      [void](Assert-RemoteOpsTarget); $fallback.Toggle(); $usedPattern='TogglePattern'
    } elseif($element.TryGetCurrentPattern([System.Windows.Automation.SelectionItemPattern]::Pattern,[ref]$fallback)) {
      [void](Assert-RemoteOpsTarget); $fallback.Select(); $usedPattern='SelectionItemPattern'
    } elseif($element.TryGetCurrentPattern([System.Windows.Automation.ExpandCollapsePattern]::Pattern,[ref]$fallback)) {
      [void](Assert-RemoteOpsTarget)
      if($fallback.Current.ExpandCollapseState -eq [System.Windows.Automation.ExpandCollapseState]::Expanded) {
        $fallback.Collapse(); $usedPattern='ExpandCollapsePattern.Collapse'
      } else {
        $fallback.Expand(); $usedPattern='ExpandCollapsePattern.Expand'
      }
    } else {
      throw 'UIA 控件不支持 InvokePattern、TogglePattern、SelectionItemPattern 或 ExpandCollapsePattern'
    }
  } else {
    throw 'UIA 控件不支持 InvokePattern'
  }
} else {
  throw ('不支持的 UIA 动作：' + $action)
}
[pscustomobject]@{ok=$true; pattern=$usedPattern}|ConvertTo-Json -Compress
} finally { if($comResult -ge 0){[RemoteOpsCom]::CoUninitialize()} }
"#;
        let script = format!(
            "{TARGET_WINDOW_GUARD}
{UIA_CONTROL_HELPERS}
{UIA_CLIENT_INITIALIZATION}
{CROSSDESK_UIA}
{script}"
        );
        let mut command = hidden_powershell_command();
        command.args([
            "-NoProfile",
            "-NonInteractive",
            "-STA",
            "-WindowStyle",
            "Hidden",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ]);
        command.env("REMOTEOPS_WINDOW_FINGERPRINT", window_fingerprint);
        command.env(
            "REMOTEOPS_AUTOMATION_ID",
            automation_id.as_deref().unwrap_or_default(),
        );
        command.env("REMOTEOPS_NAME", name.as_deref().unwrap_or_default());
        command.env(
            "REMOTEOPS_CONTROL_TYPE",
            control_type.as_deref().unwrap_or_default(),
        );
        command.env("REMOTEOPS_TARGET_FINGERPRINT", target_fingerprint);
        command.env("REMOTEOPS_UIA_ACTION", action);
        let output = run_desktop_command(command).await?;
        if !output.status.success() {
            return Err(VisualProviderError::Rejected(
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ));
        }
        let pattern = serde_json::from_slice::<serde_json::Value>(&output.stdout)
            .ok()
            .and_then(|value| {
                value
                    .get("pattern")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "InvokePattern".to_owned());
        Ok(pattern)
    }

    #[allow(clippy::too_many_lines)]
    async fn type_text_uia(
        &self,
        target: &VisualTarget,
        text: &str,
    ) -> Result<TextInputMethod, VisualProviderError> {
        let VisualTarget::Control {
            window_fingerprint,
            automation_id,
            name,
            target_fingerprint,
            control_type,
            ..
        } = target
        else {
            return Err(VisualProviderError::Rejected(
                "文本输入必须定位到 UIA 控件，拒绝坐标回退".into(),
            ));
        };
        if automation_id.is_none() && name.is_none() {
            return Err(VisualProviderError::Rejected(
                "UIA 文本目标缺少 automation_id 或 name".into(),
            ));
        }
        let script = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
if (-not ('RemoteOpsCom' -as [type])) { Add-Type @'
using System; using System.Runtime.InteropServices;
public static class RemoteOpsCom { [DllImport("ole32.dll")] public static extern int CoInitializeEx(IntPtr p, uint f); [DllImport("ole32.dll")] public static extern void CoUninitialize(); }
'@ }
if (-not ('RemoteOpsUser32' -as [type])) { Add-Type @'
using System; using System.Runtime.InteropServices;
public static class RemoteOpsUser32 { [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow(); }
'@ }
$comResult=[RemoteOpsCom]::CoInitializeEx([IntPtr]::Zero,0x2); if ($comResult -lt 0) { throw 'UIA COM initialization failed' }
try {
$targetHandle=Assert-RemoteOpsTarget
$root=[System.Windows.Automation.AutomationElement]::FromHandle($targetHandle)
if($null -eq $root){ throw '没有可验证的前台窗口' }
$element=Find-RemoteOpsControl $root 0
if($null -eq $element){throw '前台窗口中未找到 UIA 文本目标'}
if($element.Current.IsPassword){throw '密码框禁止使用 type_text，请使用专用安全输入通道'}
$pattern=$null
$supportsValue=$element.TryGetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern,[ref]$pattern)
$method='value_pattern'
if($supportsValue) {
  if($pattern.Current.IsReadOnly){throw 'UIA 文本控件为只读'}
  [void](Assert-RemoteOpsTarget)
  if($env:REMOTEOPS_VALIDATED_GFX_DLL){[RemoteOpsCrossDesk]::Act($targetHandle,$element.GetRuntimeId(),2,$env:REMOTEOPS_TEXT)}else{$pattern.SetValue($env:REMOTEOPS_TEXT)}
  if($pattern.Current.Value -cne $env:REMOTEOPS_TEXT){throw 'UIA value verification failed'}
} else {
  if(-not $element.Current.IsEnabled){throw 'UIA 文本控件已禁用'}
  if(-not $element.Current.IsKeyboardFocusable){throw 'UIA 控件不支持 ValuePattern 且不可键盘聚焦'}
  if($env:REMOTEOPS_TEXT -match '[\x00-\x1F\x7F]'){throw 'Win32 SendInput 兜底文本输入禁止包含回车或控制字符，避免意外提交表单'}
  [void](Assert-RemoteOpsTarget)
  [void]$element.SetFocus()
  Start-Sleep -Milliseconds 50
  Assert-RemoteOpsTargetUnchanged $targetHandle
  $focused=[System.Windows.Automation.AutomationElement]::FocusedElement
  if($null -eq $focused){throw '焦点控件不可验证，拒绝使用 Win32 SendInput 兜底输入'}
  if($focused.Current.IsPassword){throw '密码框禁止使用 type_text，请使用专用安全输入通道'}
  $focusedHwnd=[IntPtr]$focused.Current.NativeWindowHandle
  if($focusedHwnd -ne [IntPtr]::Zero -and [RemoteOpsTarget]::GetAncestor($focusedHwnd,2) -ne $targetHandle){throw '焦点控件不在目标前台窗口内，拒绝输入'}
  [RemoteOpsUnicodeInput]::SendUnicodeText($targetHandle,$env:REMOTEOPS_TEXT)
  Assert-RemoteOpsTargetUnchanged $targetHandle
  $method='unicode_send_input'
}
[pscustomobject]@{ok=$true; method=$method}|ConvertTo-Json -Compress
} finally { if($comResult -ge 0){[RemoteOpsCom]::CoUninitialize()} }
"#;
        let script = format!(
            "{TARGET_WINDOW_GUARD}
{UNICODE_SENDINPUT_HELPER}
{UIA_CONTROL_HELPERS}
{UIA_CLIENT_INITIALIZATION}
{CROSSDESK_UIA}
{script}"
        );
        let mut command = hidden_powershell_command();
        command.args([
            "-NoProfile",
            "-NonInteractive",
            "-STA",
            "-WindowStyle",
            "Hidden",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ]);
        command.env("REMOTEOPS_WINDOW_FINGERPRINT", window_fingerprint);
        command.env(
            "REMOTEOPS_AUTOMATION_ID",
            automation_id.as_deref().unwrap_or_default(),
        );
        command.env("REMOTEOPS_NAME", name.as_deref().unwrap_or_default());
        command.env(
            "REMOTEOPS_CONTROL_TYPE",
            control_type.as_deref().unwrap_or_default(),
        );
        command.env("REMOTEOPS_TARGET_FINGERPRINT", target_fingerprint);
        command.env("REMOTEOPS_TEXT", text);
        let output = run_desktop_command(command).await?;
        if !output.status.success() {
            return Err(VisualProviderError::Rejected(
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ));
        }
        let method = serde_json::from_slice::<serde_json::Value>(&output.stdout)
            .ok()
            .and_then(|value| {
                value
                    .get("method")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            });
        Ok(if method.as_deref() == Some("unicode_send_input") {
            TextInputMethod::UnicodeSendInput
        } else {
            TextInputMethod::ValuePattern
        })
    }

    #[allow(clippy::too_many_lines)]
    async fn send_coordinate_input(
        &self,
        target: &VisualTarget,
        input: &str,
        observation: &VisualObservation,
    ) -> Result<(), VisualProviderError> {
        let VisualTarget::Coordinate {
            x,
            y,
            window_fingerprint,
            screenshot_scale_percent,
            end_x,
            end_y,
            display_id,
            ..
        } = target
        else {
            return Err(VisualProviderError::Rejected(
                "非坐标目标禁止使用鼠标键盘回退".into(),
            ));
        };
        if *screenshot_scale_percent == 0 {
            return Err(VisualProviderError::Rejected("截图缩放比例无效".into()));
        }
        let is_drag = matches!(input, "drag" | "drag_left");
        let endpoint = match (end_x, end_y) {
            (Some(end_x), Some(end_y)) => Some((*end_x, *end_y)),
            (None, None) => None,
            _ => {
                return Err(VisualProviderError::Rejected(
                    "拖拽终点必须同时提供 end_x 和 end_y".into(),
                ));
            }
        };
        if is_drag != endpoint.is_some() {
            return Err(VisualProviderError::Rejected(
                if is_drag {
                    "拖拽输入缺少终点"
                } else {
                    "只有拖拽输入允许提供终点"
                }
                .into(),
            ));
        }
        let supported = is_supported_input(input);
        if !supported {
            return Err(VisualProviderError::Rejected("不支持的图形输入".into()));
        }
        let display = observation
            .displays
            .iter()
            .find(|display| &display.display_id == display_id)
            .ok_or_else(|| VisualProviderError::Rejected("目标显示器不存在".into()))?;
        let start = map_screenshot_point(*x, *y, display, *screenshot_scale_percent)?;
        let end = endpoint
            .map(|(x, y)| map_screenshot_point(x, y, display, *screenshot_scale_percent))
            .transpose()?;
        let script = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
if (-not ('RemoteOpsInput' -as [type])) { Add-Type @'
using System; using System.Runtime.InteropServices;
public static class RemoteOpsInput {
 [DllImport("user32.dll", SetLastError=true)] public static extern bool SetCursorPos(int x, int y);
 [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint dx, uint dy, int data, UIntPtr extra);
}
'@ }
$targetHandle=Assert-RemoteOpsTarget
$inputName=$env:REMOTEOPS_INPUT
if($env:REMOTEOPS_VALIDATED_GFX_DLL -and $inputName -notlike 'key:*' -and $inputName -notlike 'text:*') {
 $actions=@{move=0;click=1;left_click=1;double_click=2;right_click=3;middle_click=4;wheel_up=5;wheel_down=6;drag=7;drag_left=7}
 if(-not $actions.ContainsKey($inputName)){throw '不支持的坐标操作'}
 [RemoteOpsCrossDesk]::Pointer($targetHandle,[int]$env:REMOTEOPS_X,[int]$env:REMOTEOPS_Y,[int]$env:REMOTEOPS_END_X,[int]$env:REMOTEOPS_END_Y,$actions[$inputName])
 Assert-RemoteOpsTargetUnchanged $targetHandle
 [pscustomobject]@{ok=$true}|ConvertTo-Json -Compress
 exit 0
}
$allowForegroundSwitch=$false
if($inputName.StartsWith('text:')) {
 Add-Type -AssemblyName UIAutomationClient
 Add-Type -AssemblyName UIAutomationTypes
 if (-not ('RemoteOpsCom' -as [type])) { Add-Type @'
using System; using System.Runtime.InteropServices;
public static class RemoteOpsCom { [DllImport("ole32.dll")] public static extern int CoInitializeEx(IntPtr p, uint f); [DllImport("ole32.dll")] public static extern void CoUninitialize(); }
'@ }
 $comResult=[RemoteOpsCom]::CoInitializeEx([IntPtr]::Zero,0x2)
 if ($comResult -lt 0) { throw 'UIA COM initialization failed' }
 try {
   $focused=[System.Windows.Automation.AutomationElement]::FocusedElement
   if($null -ne $focused -and $focused.Current.IsPassword){throw '密码框禁止使用 send_input text 输入，请使用专用安全输入通道'}
 } finally {
   if($comResult -ge 0){[RemoteOpsCom]::CoUninitialize()}
 }
 $targetHandle=Assert-RemoteOpsTarget
 [RemoteOpsUnicodeInput]::SendUnicodeText($targetHandle,$inputName.Substring(5))
} else {
 if($inputName -notlike 'key:*') {
   if(-not [RemoteOpsInput]::SetCursorPos([int]$env:REMOTEOPS_X,[int]$env:REMOTEOPS_Y)){throw '无法定位鼠标'}
 }
 $targetHandle=Assert-RemoteOpsTarget
 switch -Regex ($inputName) {
  '^move$' { break }
  '^(click|left_click)$' { [RemoteOpsInput]::mouse_event(0x0002,0,0,0,[UIntPtr]::Zero); [RemoteOpsInput]::mouse_event(0x0004,0,0,0,[UIntPtr]::Zero); break }
  '^double_click$' { 1..2 | ForEach-Object { [RemoteOpsInput]::mouse_event(0x0002,0,0,0,[UIntPtr]::Zero); [RemoteOpsInput]::mouse_event(0x0004,0,0,0,[UIntPtr]::Zero); if($_ -eq 1){Start-Sleep -Milliseconds 80} }; break }
  '^right_click$' { [RemoteOpsInput]::mouse_event(0x0008,0,0,0,[UIntPtr]::Zero); [RemoteOpsInput]::mouse_event(0x0010,0,0,0,[UIntPtr]::Zero); break }
  '^middle_click$' { [RemoteOpsInput]::mouse_event(0x0020,0,0,0,[UIntPtr]::Zero); [RemoteOpsInput]::mouse_event(0x0040,0,0,0,[UIntPtr]::Zero); break }
  '^wheel_up$' { [RemoteOpsInput]::mouse_event(0x0800,0,0,120,[UIntPtr]::Zero); break }
  '^wheel_down$' { [RemoteOpsInput]::mouse_event(0x0800,0,0,-120,[UIntPtr]::Zero); break }
  '^drag(_left)?$' {
    if($null -eq $env:REMOTEOPS_END_X -or $null -eq $env:REMOTEOPS_END_Y){throw '拖拽终点缺失'}
    [RemoteOpsInput]::mouse_event(0x0002,0,0,0,[UIntPtr]::Zero)
    $sx=[int]$env:REMOTEOPS_X; $sy=[int]$env:REMOTEOPS_Y; $ex=[int]$env:REMOTEOPS_END_X; $ey=[int]$env:REMOTEOPS_END_Y
    1..8 | ForEach-Object { $t=$_ / 8.0; $nx=[int][math]::Round($sx + (($ex-$sx)*$t)); $ny=[int][math]::Round($sy + (($ey-$sy)*$t)); if(-not [RemoteOpsInput]::SetCursorPos($nx,$ny)){throw '无法移动拖拽指针'}; Start-Sleep -Milliseconds 15 }
    [RemoteOpsInput]::mouse_event(0x0004,0,0,0,[UIntPtr]::Zero); break
  }
  '^key:(.+)$' {
    $key=$inputName.Substring(4); $upper=$key.ToUpperInvariant()
    if($upper -in @('WIN','LWIN')) {
      $allowForegroundSwitch=$true
      [RemoteOpsUnicodeInput]::SendVirtualKey(0x5B,$true)
      break
    }
    if($upper -in @('ALT+TAB','ALT+F4')) { $allowForegroundSwitch=$true }
    Add-Type -AssemblyName System.Windows.Forms
    $sendKey=switch ($upper) {
      'ENTER' {'{ENTER}'} 'TAB' {'{TAB}'} 'SHIFT+TAB' {'+{TAB}'} 'ESC' {'{ESC}'} 'ESCAPE' {'{ESC}'} 'BACKSPACE' {'{BACKSPACE}'} 'DELETE' {'{DELETE}'} 'UP' {'{UP}'} 'DOWN' {'{DOWN}'} 'LEFT' {'{LEFT}'} 'RIGHT' {'{RIGHT}'} 'HOME' {'{HOME}'} 'END' {'{END}'} 'SPACE' {' '}
      'PGUP' {'{PGUP}'} 'PAGEUP' {'{PGUP}'} 'PGDN' {'{PGDN}'} 'PAGEDOWN' {'{PGDN}'} 'INSERT' {'{INSERT}'} 'INS' {'{INSERT}'}
      'CTRL+L' {'^l'} 'CTRL+C' {'^c'} 'CTRL+V' {'^v'} 'CTRL+X' {'^x'} 'CTRL+A' {'^a'} 'CTRL+Z' {'^z'} 'CTRL+Y' {'^y'} 'CTRL+W' {'^w'} 'CTRL+TAB' {'^{TAB}'}
      'CTRL+S' {'^s'} 'CTRL+F' {'^f'} 'CTRL+N' {'^n'} 'CTRL+T' {'^t'} 'CTRL+P' {'^p'} 'CTRL+R' {'^r'} 'CTRL+H' {'^h'} 'CTRL+O' {'^o'} 'CTRL+K' {'^k'} 'CTRL+D' {'^d'} 'CTRL+B' {'^b'}
      'CTRL+ENTER' {'^{ENTER}'} 'SHIFT+ENTER' {'+{ENTER}'}
      'CTRL+SHIFT+S' {'^+s'} 'CTRL+SHIFT+Z' {'^+z'} 'CTRL+SHIFT+T' {'^+t'} 'CTRL+SHIFT+N' {'^+n'} 'CTRL+SHIFT+P' {'^+p'} 'CTRL+SHIFT+F' {'^+f'} 'CTRL+SHIFT+TAB' {'^+{TAB}'}
      'ALT+F4' {'%{F4}'} 'ALT+TAB' {'%{TAB}'} 'ALT+LEFT' {'%{LEFT}'} 'ALT+RIGHT' {'%{RIGHT}'} 'ALT+UP' {'%{UP}'} 'ALT+ENTER' {'%{ENTER}'} 'ALT+D' {'%d'}
      default { if($key.Length -eq 1 -and $key -match '^[A-Za-z0-9]$'){ $key } elseif($upper -match '^F([1-9]|1[0-2])$'){ '{' + $upper + '}' } else { throw '不支持的键盘输入' } }
    }
    [System.Windows.Forms.SendKeys]::SendWait($sendKey); break
  }
  default { throw '不支持的图形输入' }
 }
}
if(-not $allowForegroundSwitch){ Assert-RemoteOpsTargetUnchanged $targetHandle }
[pscustomobject]@{ok=$true}|ConvertTo-Json -Compress
"#;
        let script = format!(
            "{TARGET_WINDOW_GUARD}
{UNICODE_SENDINPUT_HELPER}
{UIA_CLIENT_INITIALIZATION}
{CROSSDESK_UIA}
{script}"
        );
        let mut command = hidden_powershell_command();
        command.args([
            "-NoProfile",
            "-NonInteractive",
            "-STA",
            "-WindowStyle",
            "Hidden",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ]);
        command.env("REMOTEOPS_X", start.0.to_string());
        command.env("REMOTEOPS_WINDOW_FINGERPRINT", window_fingerprint);
        command.env("REMOTEOPS_Y", start.1.to_string());
        if let Some((end_x, end_y)) = end {
            command.env("REMOTEOPS_END_X", end_x.to_string());
            command.env("REMOTEOPS_END_Y", end_y.to_string());
        }
        command.env("REMOTEOPS_INPUT", input);
        let output = run_desktop_command(command).await?;
        if !output.status.success() {
            return Err(VisualProviderError::Rejected(
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ));
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    async fn observe_desktop(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        include_screenshot: bool,
        include_ui_tree: bool,
        display_id: Option<&str>,
    ) -> Result<VisualObservation, VisualProviderError> {
        self.ensure_mcp_started().await?;
        let requested_display = display_id.map(str::trim).filter(|value| !value.is_empty());
        // 上游文本仅用于状态证据；安全窗口指纹仍由下方原生句柄采集产生。
        let upstream_snapshot = if self.stdio_config.is_some() {
            let mut client = self.stdio_mcp.lock().await;
            Some(
                client
                    .as_mut()
                    .ok_or_else(|| {
                        VisualProviderError::Protocol("Windows-MCP stdio 尚未初始化".into())
                    })?
                    .snapshot(include_ui_tree)
                    .await
                    .map_err(|error| {
                        VisualProviderError::Protocol(format!("Windows-MCP 观察失败：{error}"))
                    })?,
            )
        } else {
            None
        };
        if requested_display.is_none()
            && let Some(observation) = self
                .observe_external_mcp(request_id, session_id, include_screenshot, include_ui_tree)
                .await?
        {
            return Ok(observation);
        }
        let script = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$desktopContext=Get-RemoteOpsDesktopContext
if(-not $desktopContext.interactive){
 [pscustomobject]@{state='no_interactive_desktop'; displays=@(); windows=@(); ui_tree=[pscustomobject]@{available=$false; reason=$desktopContext.reason; diagnostics=$desktopContext; children=@()}} | ConvertTo-Json -Compress -Depth 32
 exit 0
}
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
if (-not ('RemoteOpsCom' -as [type])) { Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class RemoteOpsCom {
  [DllImport("ole32.dll")] public static extern int CoInitializeEx(IntPtr p, uint f);
  [DllImport("ole32.dll")] public static extern void CoUninitialize();
}
'@ }
if (-not ('RemoteOpsUser32' -as [type])) { Add-Type @'
using System;
using System.Text;
using System.Runtime.InteropServices;
public static class RemoteOpsUser32 {
  public delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumWindowsProc cb, IntPtr p);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern IntPtr GetAncestor(IntPtr hWnd, uint flags);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint pid);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowText(IntPtr hWnd, StringBuilder text, int count);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT rect);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left; public int Top; public int Right; public int Bottom; }
  [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X; public int Y; }
  [DllImport("user32.dll")] public static extern bool GetCursorPos(out POINT point);
}
'@ }
if ($env:REMOTEOPS_INCLUDE_SCREENSHOT -eq '1') { Add-Type -AssemblyName System.Drawing }
$screens = [System.Windows.Forms.Screen]::AllScreens
$displays = @($screens | ForEach-Object {
  $b = $_.Bounds
  $dpi = [int][RemoteOpsTarget]::QueryRectDpi($b.Left, $b.Top, $b.Right, $b.Bottom)
  $scalePct = [int][math]::Max(100, [math]::Round($dpi * 100.0 / 96.0))
  [pscustomobject]@{ display_id=$_.DeviceName; physical_width=$b.Width; physical_height=$b.Height; logical_width=$b.Width; logical_height=$b.Height; dpi=$dpi; scale_percent=$scalePct; origin_x=$b.X; origin_y=$b.Y; physical_origin_x=$b.X; physical_origin_y=$b.Y }
})
$windows = [System.Collections.Generic.List[object]]::new(); $foreground = (Get-RemoteOpsForeground).handle; $activeFingerprint = $null
if($foreground -ne [IntPtr]::Zero){$foreground=[RemoteOpsUser32]::GetAncestor($foreground,2)}
$callback = [RemoteOpsUser32+EnumWindowsProc]{ param($handle,$unused)
  if (-not [RemoteOpsUser32]::IsWindowVisible($handle)) { return $true }
  $text = New-Object Text.StringBuilder 512; [void][RemoteOpsUser32]::GetWindowText($handle,$text,$text.Capacity)
  if ($text.Length -eq 0) { return $true }
  $windowPid=[uint32]0; [void][RemoteOpsUser32]::GetWindowThreadProcessId($handle,[ref]$windowPid); $rect=New-Object RemoteOpsUser32+RECT
  if (-not [RemoteOpsUser32]::GetWindowRect($handle,[ref]$rect)) { return $true }
  $proc=Get-Process -Id $windowPid -ErrorAction SilentlyContinue; $name=if($proc){$proc.ProcessName}else{'unknown'}
  $fingerprint=[BitConverter]::ToString(([Security.Cryptography.SHA256]::Create().ComputeHash([Text.Encoding]::UTF8.GetBytes("$windowPid|$($text.ToString())|$($rect.Left)|$($rect.Top)|$($rect.Right)|$($rect.Bottom)")))).Replace('-','').ToLowerInvariant()
  if ($handle -eq $foreground) { $script:activeFingerprint = $fingerprint }
  $pobj=Get-Process -Id $windowPid -ErrorAction SilentlyContinue; $sid=if($pobj){[string]$pobj.SessionId}else{'-1'}
  $windows.Add([pscustomobject]@{ window_id="0x$('{0:x}' -f $handle.ToInt64())"; process_id=$windowPid; process_name=(Safe-Text $name); title=(Safe-Text $text.ToString()); automation_id=$null; session_id=$sid; left=$rect.Left; top=$rect.Top; width=[math]::Max(0,$rect.Right-$rect.Left); height=[math]::Max(0,$rect.Bottom-$rect.Top); fingerprint=$fingerprint })
  return $true
}; [void][RemoteOpsUser32]::EnumWindows($callback,[IntPtr]::Zero)
if ($foreground -ne [IntPtr]::Zero -and [string]::IsNullOrEmpty($script:activeFingerprint)) {
  $activeText = New-Object Text.StringBuilder 512
  [void][RemoteOpsUser32]::GetWindowText($foreground,$activeText,$activeText.Capacity)
  $activePid=[uint32]0; [void][RemoteOpsUser32]::GetWindowThreadProcessId($foreground,[ref]$activePid)
  $activeRect=New-Object RemoteOpsUser32+RECT
  if ($activeText.Length -gt 0 -and [RemoteOpsUser32]::GetWindowRect($foreground,[ref]$activeRect)) {
    $script:activeFingerprint=[BitConverter]::ToString(([Security.Cryptography.SHA256]::Create().ComputeHash([Text.Encoding]::UTF8.GetBytes("$activePid|$($activeText.ToString())|$($activeRect.Left)|$($activeRect.Top)|$($activeRect.Right)|$($activeRect.Bottom)")))).Replace('-','').ToLowerInvariant()
  }
}
$state = if($foreground -ne [IntPtr]::Zero -and $windows.Count -gt 0){'ready'}else{'no_interactive_desktop'}
$stateReason = if($state -eq 'ready'){$null}elseif($foreground -eq [IntPtr]::Zero){'foreground_window_unavailable'}else{'window_enumeration_unavailable'}
$ui = $null
if ($env:REMOTEOPS_INCLUDE_UI_TREE -eq '1') {
  if ($foreground -eq [IntPtr]::Zero) {
    $ui=[pscustomobject]@{available=$false; provider='windows-powershell'; reason='foreground_window_unavailable'; children=@()}
  } else {
  function Convert-Uia([System.Windows.Automation.AutomationElement]$e,[int]$depth,[string]$windowFingerprint) {
    if($null -eq $e){return $null}
    $nodeName=Safe-Text $e.Current.Name; $nodeId=Safe-Text $e.Current.AutomationId; $nodeType=Safe-Text $e.Current.ControlType.ProgrammaticName
    $nodeFingerprint=Get-RemoteOpsControlFingerprint $e $windowFingerprint
    $nodeRect=Get-RemoteOpsNodeRect $e
    $n=[pscustomobject]@{name=$nodeName; automation_id=$nodeId; control_type=$nodeType; target_fingerprint=$nodeFingerprint; rect=$nodeRect; children=@()}
    # Explorer 的磁盘/文件项目通常位于 ListView -> ListItem 的第四层；
    # 保留硬上限，避免大型目录导致观察结果失控。
    if($depth -ge 6){return $n}
    $walker=if($nodeId -eq 'listview'){
      [System.Windows.Automation.TreeWalker]::RawViewWalker
    } else {
      [System.Windows.Automation.TreeWalker]::ControlViewWalker
    }
    $c=$walker.GetFirstChild($e); $list=@(); $visited=0
    while($null -ne $c -and $visited -lt 120){
      $visited++; $child=Convert-Uia $c ($depth+1) $windowFingerprint
      if($null -ne $child){$list += $child}
      $c=$walker.GetNextSibling($c)
    }
    $n.children=$list
    return $n
  }
  $comResult=[RemoteOpsCom]::CoInitializeEx([IntPtr]::Zero,0x2); if ($comResult -lt 0) { throw 'UIA COM initialization failed' }
  try {
    $root=[System.Windows.Automation.AutomationElement]::FromHandle($foreground)
    if ($null -eq $root) { $ui=[pscustomobject]@{available=$false; provider='windows-powershell'; reason='uia_root_unavailable'; children=@()} }
    else { $ui=Convert-Uia $root 0 $script:activeFingerprint; if ($null -ne $ui) { $ui | Add-Member -NotePropertyName available -NotePropertyValue $true }; if ($null -eq $ui) { $ui=[pscustomobject]@{available=$false; provider='windows-powershell'; reason='uia_tree_unavailable'; children=@()} } }
  } catch { $ui=[pscustomobject]@{available=$false; provider='windows-powershell'; reason=(Safe-Text $_.Exception.Message); children=@()} }
  finally { if ($comResult -ge 0) { [RemoteOpsCom]::CoUninitialize() } }
  }
}
$shot = $null; $w = $null; $h = $null; $shotScale = $null; $screenshotError = $null
if ($env:REMOTEOPS_INCLUDE_SCREENSHOT -eq '1' -and $screens.Count -gt 0) {
  $g = $null; $bmp = $null; $ms = $null
  try {
    $targetScreen = if (-not [string]::IsNullOrEmpty($env:REMOTEOPS_DISPLAY_ID)) {
      $screens | Where-Object { $_.DeviceName -ceq $env:REMOTEOPS_DISPLAY_ID } | Select-Object -First 1
    } else {
      $primary = $screens | Where-Object { $_.Primary } | Select-Object -First 1
      if ($null -ne $primary) { $primary } else { $screens[0] }
    }
    if ($null -eq $targetScreen) {
      $screenshotError = ('display_not_found:' + $env:REMOTEOPS_DISPLAY_ID)
    } else {
      $b = $targetScreen.Bounds; $w=$b.Width; $h=$b.Height
      $bmp = New-Object System.Drawing.Bitmap($w,$h)
      # 仅主屏允许走 CrossDesk 加速捕获，副屏统一走原生 CopyFromScreen，避免 CrossDesk 仅截主屏冲突。
      if($env:REMOTEOPS_VALIDATED_GFX_DLL -and $targetScreen.Primary -and $w%2 -eq 0 -and $h%2 -eq 0) {
        $bytes=[RemoteOpsCrossDesk]::Capture($w,$h)
        $rect=[System.Drawing.Rectangle]::new(0,0,$w,$h)
        $surface=$bmp.LockBits($rect,[Drawing.Imaging.ImageLockMode]::WriteOnly,[Drawing.Imaging.PixelFormat]::Format32bppRgb)
        try {
          if($surface.Stride -ne $w*4){throw '图形缓冲区行宽不匹配'}
          [Runtime.InteropServices.Marshal]::Copy($bytes,0,$surface.Scan0,$bytes.Length)
        } finally {$bmp.UnlockBits($surface)}
      } else {
        $g=[System.Drawing.Graphics]::FromImage($bmp)
        $g.CopyFromScreen($b.Location,[System.Drawing.Point]::Empty,$b.Size)
      }
      $shotScale = 100
      $maxEdge = [math]::Max($w, $h)
      if ($maxEdge -gt 1600) {
        $shotScale = [int][math]::Max(1, [math]::Floor(1600.0 * 100.0 / $maxEdge))
        $sw = [int][math]::Max(1, [math]::Round($w * $shotScale / 100.0))
        $sh = [int][math]::Max(1, [math]::Round($h * $shotScale / 100.0))
        $scaledBmp = New-Object System.Drawing.Bitmap($sw, $sh)
        $sg = $null
        try {
          $sg = [System.Drawing.Graphics]::FromImage($scaledBmp)
          $sg.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
          $sg.DrawImage($bmp, 0, 0, $sw, $sh)
        } finally {
          if ($null -ne $sg) { $sg.Dispose() }
        }
        $bmp.Dispose()
        $bmp = $scaledBmp
        $w = $sw
        $h = $sh
      }
      $ms=New-Object System.IO.MemoryStream
      $bmp.Save($ms,[System.Drawing.Imaging.ImageFormat]::Png); $shot=[Convert]::ToBase64String($ms.ToArray())
    }
  } catch { $screenshotError = (Safe-Text $_.Exception.Message); $shot = $null; $w = $null; $h = $null; $shotScale = $null }
  finally { if ($null -ne $g) { $g.Dispose() }; if ($null -ne $bmp) { $bmp.Dispose() }; if ($null -ne $ms) { $ms.Dispose() } }
}
# 右键菜单等弹出层不在前台窗口的 UIA 子树里，也不带标题，单独枚举无标题的顶级窗口。
# 弹出窗口不是前台窗口，控制器只能用 rect 做坐标操作；最多保留 4 个避免噪音。
$popups=@()
if($null -ne $ui -and $env:REMOTEOPS_INCLUDE_UI_TREE -eq '1'){
 try {
  $rootElement=[System.Windows.Automation.AutomationElement]::RootElement
  foreach($topWindow in $rootElement.FindAll([System.Windows.Automation.TreeScope]::Children,[System.Windows.Automation.Condition]::TrueCondition)){
   try {
    if($topWindow.Current.NativeWindowHandle -eq $foreground.ToInt64()){continue}
    if(-not [string]::IsNullOrEmpty((Safe-Text $topWindow.Current.Name))){continue}
    $bounds=$topWindow.Current.BoundingRectangle
    if([double]::IsNaN($bounds.Width) -or [double]::IsInfinity($bounds.Width)){continue}
    if($bounds.Width -lt 24 -or $bounds.Height -lt 24){continue}
    $popupNode=Convert-Uia $topWindow 0 'popup'
    if($null -ne $popupNode){$popupNode | Add-Member -NotePropertyName popup -NotePropertyValue $true; $popups += $popupNode}
   } catch {}
   if($popups.Count -ge 4){break}
  }
 } catch {}
 $ui | Add-Member -NotePropertyName popups -NotePropertyValue $popups
}
if($null -ne $ui){$ui | Add-Member -NotePropertyName diagnostics -NotePropertyValue $desktopContext}
if($null -ne $ui -and $null -ne $screenshotError){$ui | Add-Member -NotePropertyName screenshot_error -NotePropertyValue $screenshotError}
[void]0
$cursor = $null
try { $p = New-Object RemoteOpsUser32+POINT; if ([RemoteOpsUser32]::GetCursorPos([ref]$p)) { $cursor = [pscustomobject]@{ x=$p.X; y=$p.Y } } } catch { $cursor = $null }
if ($env:REMOTEOPS_VALIDATED_GFX_DLL -and $ui -and $env:REMOTEOPS_INCLUDE_UI_TREE -eq '1' -and $script:activeFingerprint) {
 $current=[RemoteOpsUser32]::GetForegroundWindow()
 if ($current -eq $foreground -and $foreground -ne [IntPtr]::Zero) {
  $nativeTree=[RemoteOpsCrossDesk]::Tree($current) | ConvertFrom-Json
  $ui | Add-Member -NotePropertyName crossdesk -NotePropertyValue $nativeTree -Force
 }
}
# UIA 树通常有 6 层，JSON 深度不足会让 ListItem 等深层节点退化成字符串，控制器将无法定位文件项目。
[pscustomobject]@{ state=$state; state_reason=$stateReason; displays=$displays; windows=$windows; active_window_fingerprint=$script:activeFingerprint; screenshot_base64=$shot; screenshot_width=$w; screenshot_height=$h; screenshot_scale_percent=$shotScale; cursor=$cursor; ui_tree=$ui } | ConvertTo-Json -Compress -Depth 32
"#;
        let script = format!(
            "{TARGET_WINDOW_GUARD}
{UIA_CONTROL_HELPERS}
{UIA_CLIENT_INITIALIZATION}
{CROSSDESK_UIA}
{script}"
        );
        let mut command = hidden_powershell_command();
        command.args([
            "-NoProfile",
            "-NonInteractive",
            "-STA",
            "-WindowStyle",
            "Hidden",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ]);
        command.env(
            "REMOTEOPS_INCLUDE_SCREENSHOT",
            if include_screenshot { "1" } else { "0" },
        );
        command.env(
            "REMOTEOPS_INCLUDE_UI_TREE",
            if include_ui_tree { "1" } else { "0" },
        );
        command.env(
            "REMOTEOPS_DISPLAY_ID",
            requested_display.unwrap_or_default(),
        );
        let output = run_desktop_command(command).await?;
        if !output.status.success() {
            return Err(VisualProviderError::Protocol(
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ));
        }
        let output_text = String::from_utf8_lossy(&output.stdout);
        let value: serde_json::Value = serde_json::from_str(&output_text)
            .map_err(|e| VisualProviderError::Protocol(format!("桌面采集结果无效：{e}")))?;
        let displays: Vec<remoteops_domain::VisualDisplay> = serde_json::from_value(
            value.get("displays").cloned().unwrap_or_default(),
        )
        .map_err(|error| VisualProviderError::Protocol(format!("显示器采集结构无效：{error}")))?;
        let windows = serde_json::from_value(value.get("windows").cloned().unwrap_or_default())
            .map_err(|error| VisualProviderError::Protocol(format!("窗口采集结构无效：{error}")))?;
        let active_window_fingerprint = value
            .get("active_window_fingerprint")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let screenshot_base64 = value
            .get("screenshot_base64")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let screenshot_width = value
            .get("screenshot_width")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let screenshot_height = value
            .get("screenshot_height")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let screenshot_scale_percent = value
            .get("screenshot_scale_percent")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let cursor_x = value
            .get("cursor")
            .and_then(|v| v.get("x"))
            .and_then(serde_json::Value::as_i64)
            .and_then(|v| i32::try_from(v).ok());
        let cursor_y = value
            .get("cursor")
            .and_then(|v| v.get("y"))
            .and_then(serde_json::Value::as_i64)
            .and_then(|v| i32::try_from(v).ok());
        let state = value
            .get("state")
            .cloned()
            .and_then(|state| serde_json::from_value(state).ok())
            .unwrap_or(remoteops_domain::VisualSessionState::NoInteractiveDesktop);
        if state == remoteops_domain::VisualSessionState::Ready
            && let Some(requested) = requested_display
            && !displays
                .iter()
                .any(|display| display.display_id == requested)
        {
            return Err(VisualProviderError::Rejected(format!(
                "目标显示器不存在：{requested}"
            )));
        }
        let mut ui_tree = value.get("ui_tree").cloned().filter(|v| !v.is_null());
        if let Some(tree) = ui_tree.as_mut().and_then(serde_json::Value::as_object_mut) {
            tree.insert(
                "provider".into(),
                serde_json::json!(if tree.contains_key("crossdesk") {
                    "crossdesk-uia"
                } else {
                    "windows-native-uia"
                }),
            );
            if let Some(snapshot) = upstream_snapshot {
                tree.insert(
                    "upstream".into(),
                    serde_json::json!({
                        "provider":"windows-mcp-stdio", "initialized":true, "snapshot":snapshot
                    }),
                );
            }
        }
        Ok(VisualObservation {
            request_id,
            session_id,
            provider_instance_id: "windows-powershell-desktop".into(),
            state,
            windows,
            displays,
            active_window_fingerprint,
            ui_tree,
            screenshot_base64,
            screenshot_width,
            screenshot_height,
            screenshot_scale_percent,
            cursor_x,
            cursor_y,
            redacted: false,
        })
    }
}

#[cfg(windows)]
struct FocusedWindowIdentity {
    window_handle: String,
    pid: u32,
    windows_session: String,
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TextInputMethod {
    ValuePattern,
    UnicodeSendInput,
}

#[cfg(windows)]
#[async_trait]
impl VisualProvider for WindowsVisualProvider {
    async fn observe(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        include_screenshot: bool,
        include_ui_tree: bool,
        display_id: Option<&str>,
    ) -> Result<VisualObservation, VisualProviderError> {
        self.observe_desktop(
            request_id,
            session_id,
            include_screenshot,
            include_ui_tree,
            display_id,
        )
        .await
    }
    async fn focus_window(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        window_fingerprint: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        let focused = self.focus_window_native(window_fingerprint).await?;
        let observation = self
            .observe_desktop(request_id, session_id, false, true, None)
            .await?;
        let effect_verified = focus_window_verified(
            &observation,
            &focused.window_handle,
            focused.pid,
            &focused.windows_session,
            window_fingerprint,
        );
        Ok(VisualActionResult {
            request_id,
            session_id,
            action_sent: true,
            effect_verified,
            observation: Some(observation),
            error_code: (!effect_verified).then(|| "window_focus_not_verified".to_owned()),
            message: if effect_verified {
                "目标窗口已前置激活并验证为当前前台窗口".into()
            } else {
                "已发送窗口前置激活请求，但后置观察未确认前台窗口已切换至目标窗口".into()
            },
        })
    }
    async fn wait_for(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        condition: &str,
        timeout_millis: u64,
    ) -> Result<VisualObservation, VisualProviderError> {
        let condition = remoteops_domain::VisualWaitCondition::parse(condition)
            .map_err(VisualProviderError::Rejected)?;
        let timeout_millis = remoteops_domain::normalize_visual_wait_timeout(Some(timeout_millis))
            .map_err(VisualProviderError::Rejected)?;
        let include_screenshot = matches!(
            condition,
            remoteops_domain::VisualWaitCondition::Hash { .. }
        );
        let deadline =
            tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_millis);
        loop {
            let observation = self
                .observe_desktop(request_id, session_id, include_screenshot, true, None)
                .await?;
            if condition.matches(&observation) {
                return Ok(observation);
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(VisualProviderError::Rejected(
                    "图形等待超时：条件未满足".to_owned(),
                ));
            }
            tokio::time::sleep_until(std::cmp::min(
                deadline,
                now + std::time::Duration::from_millis(250),
            ))
            .await;
        }
    }
    async fn invoke(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        target: &VisualTarget,
        action: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        let before = self
            .verify_foreground_target(request_id, session_id, target)
            .await?;
        let used_pattern = self.invoke_uia(target, action).await?;
        let observation = self
            .observe_desktop(request_id, session_id, false, true, None)
            .await?;
        let effect_verified = observed_uia_change(&before, &observation)
            || foreground_window_switched(&before, &observation);
        Ok(VisualActionResult {
            request_id,
            session_id,
            action_sent: true,
            effect_verified,
            observation: Some(observation),
            error_code: None,
            message: format!(
                "UIA 控件动作（{action}，经 {used_pattern}）已发送；效果状态依据 UIA 变化或前台切换判定"
            ),
        })
    }
    async fn type_text(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        target: &VisualTarget,
        text: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        let before = self
            .verify_foreground_target(request_id, session_id, target)
            .await?;
        let method = self.type_text_uia(target, text).await?;
        let observation = self
            .observe_desktop(request_id, session_id, false, true, None)
            .await?;
        let (effect_verified, message) = match method {
            TextInputMethod::ValuePattern => (
                true,
                "已通过 UIA ValuePattern 完成文本输入并完成后置观察".to_owned(),
            ),
            TextInputMethod::UnicodeSendInput => (
                text.is_empty() || observed_uia_change(&before, &observation),
                "控件不支持 ValuePattern，已通过 Win32 Unicode SendInput 兜底发送文本并完成后置观察"
                    .to_owned(),
            ),
        };
        Ok(VisualActionResult {
            request_id,
            session_id,
            action_sent: true,
            effect_verified,
            observation: Some(observation),
            error_code: None,
            message,
        })
    }
    async fn send_input(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        target: &VisualTarget,
        input: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        let (action, embedded_endpoint) = parse_visual_input(input)?;
        let effective_target = target_with_drag_endpoint(target, embedded_endpoint)?;
        let before = self
            .verify_foreground_target(request_id, session_id, &effective_target)
            .await?;
        let VisualTarget::Coordinate { display_id, .. } = &effective_target else {
            return Err(VisualProviderError::Rejected(
                "回退输入必须是坐标目标".into(),
            ));
        };
        let Some(display) = before
            .displays
            .iter()
            .find(|display| &display.display_id == display_id)
        else {
            return Err(VisualProviderError::Rejected("目标显示器不存在".into()));
        };
        if !effective_target.is_valid_for_display(display) {
            return Err(VisualProviderError::Rejected(
                "坐标目标或拖拽终点超出目标显示器边界".into(),
            ));
        }
        self.send_coordinate_input(&effective_target, action, &before)
            .await?;
        let observation = self
            .observe_desktop(request_id, session_id, false, true, None)
            .await?;
        let effect_verified = if matches!(action, "move" | "drag" | "drag_left") {
            cursor_effect_verified(&effective_target, action, display, &observation)
        } else {
            observed_uia_change(&before, &observation)
                || foreground_window_switched(&before, &observation)
        };
        let is_text = action.starts_with("text:");
        Ok(VisualActionResult {
            request_id,
            session_id,
            action_sent: true,
            effect_verified,
            observation: Some(observation),
            error_code: (!effect_verified).then(|| "effect_not_observable".to_owned()),
            message: if effect_verified {
                if is_text {
                    "受控 Unicode 文本输入已发送并完成 UIA 后置观察".into()
                } else {
                    "坐标或快捷键输入已发送并完成 UIA 后置观察".into()
                }
            } else if is_text {
                "受控 Unicode 文本输入已发送；当前 Provider 未取得可证明的界面变化".into()
            } else {
                "坐标或快捷键输入已发送；当前 Provider 未取得可证明的界面变化".into()
            },
        })
    }
    async fn stop(&self, _session_id: SessionId) -> Result<(), VisualProviderError> {
        if let Some(mut client) = self.stdio_mcp.lock().await.take() {
            client.stop().await;
        }
        if let Some(supervisor) = self.mcp_supervisor.lock().await.as_mut() {
            supervisor.stop().await;
        }
        Ok(())
    }
}

// 以下解析与校验函数只服务 Windows 的坐标回退路径；
// 缺少 cfg 时 Linux 构建会把它们当成 dead code 并在 -D warnings 下编译失败。
#[cfg(windows)]
type VisualInputParts<'a> = (&'a str, Option<(i32, i32)>);

#[cfg(windows)]
fn parse_visual_input(input: &str) -> Result<VisualInputParts<'_>, VisualProviderError> {
    if let Some(value) = input.strip_prefix("drag_to:") {
        let (x, y) = value
            .split_once(',')
            .ok_or_else(|| VisualProviderError::Rejected("拖拽终点格式无效".into()))?;
        let x = x
            .parse::<i32>()
            .map_err(|_| VisualProviderError::Rejected("拖拽终点 X 无效".into()))?;
        let y = y
            .parse::<i32>()
            .map_err(|_| VisualProviderError::Rejected("拖拽终点 Y 无效".into()))?;
        return Ok(("drag", Some((x, y))));
    }
    Ok((input, None))
}

#[cfg(windows)]
fn target_with_drag_endpoint(
    target: &VisualTarget,
    endpoint: Option<(i32, i32)>,
) -> Result<VisualTarget, VisualProviderError> {
    let Some((end_x, end_y)) = endpoint else {
        return Ok(target.clone());
    };
    let VisualTarget::Coordinate {
        window_fingerprint,
        display_id,
        x,
        y,
        screenshot_scale_percent,
        end_x: current_end_x,
        end_y: current_end_y,
    } = target
    else {
        return Err(VisualProviderError::Rejected(
            "拖拽终点只能用于坐标目标".into(),
        ));
    };
    if current_end_x.is_some() || current_end_y.is_some() {
        return Err(VisualProviderError::Rejected("拖拽终点重复提供".into()));
    }
    Ok(VisualTarget::Coordinate {
        window_fingerprint: window_fingerprint.clone(),
        display_id: display_id.clone(),
        x: *x,
        y: *y,
        screenshot_scale_percent: *screenshot_scale_percent,
        end_x: Some(end_x),
        end_y: Some(end_y),
    })
}

#[cfg(windows)]
fn is_supported_uia_action(action: &str) -> bool {
    matches!(
        action,
        "invoke"
            | "click"
            | "submit"
            | "press_enter"
            | "toggle"
            | "select"
            | "expand"
            | "collapse"
            | "scroll_up"
            | "scroll_down"
    )
}

#[cfg(windows)]
fn is_supported_key(key: &str) -> bool {
    if key.is_empty() {
        return false;
    }
    if key.len() == 1 && key.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return true;
    }
    let upper = key.to_ascii_uppercase();
    if let Some(num) = upper.strip_prefix('F')
        && let Ok(index) = num.parse::<u8>()
        && (1..=12).contains(&index)
    {
        return true;
    }
    matches!(
        upper.as_str(),
        "ENTER"
            | "TAB"
            | "SHIFT+TAB"
            | "ESC"
            | "ESCAPE"
            | "BACKSPACE"
            | "DELETE"
            | "UP"
            | "DOWN"
            | "LEFT"
            | "RIGHT"
            | "HOME"
            | "END"
            | "SPACE"
            | "PGUP"
            | "PAGEUP"
            | "PGDN"
            | "PAGEDOWN"
            | "INSERT"
            | "INS"
            | "WIN"
            | "LWIN"
            | "CTRL+L"
            | "CTRL+C"
            | "CTRL+V"
            | "CTRL+X"
            | "CTRL+A"
            | "CTRL+Z"
            | "CTRL+Y"
            | "CTRL+W"
            | "CTRL+TAB"
            | "CTRL+S"
            | "CTRL+F"
            | "CTRL+N"
            | "CTRL+T"
            | "CTRL+P"
            | "CTRL+R"
            | "CTRL+H"
            | "CTRL+O"
            | "CTRL+K"
            | "CTRL+D"
            | "CTRL+B"
            | "CTRL+ENTER"
            | "SHIFT+ENTER"
            | "CTRL+SHIFT+S"
            | "CTRL+SHIFT+Z"
            | "CTRL+SHIFT+T"
            | "CTRL+SHIFT+N"
            | "CTRL+SHIFT+P"
            | "CTRL+SHIFT+F"
            | "CTRL+SHIFT+TAB"
            | "ALT+F4"
            | "ALT+TAB"
            | "ALT+LEFT"
            | "ALT+RIGHT"
            | "ALT+UP"
            | "ALT+ENTER"
            | "ALT+D"
    )
}

#[cfg(windows)]
fn is_supported_text_input(text: &str) -> bool {
    !text.is_empty() && text.chars().count() <= 4_096 && !text.chars().any(char::is_control)
}

#[cfg(windows)]
fn is_supported_input(input: &str) -> bool {
    matches!(
        input,
        "move"
            | "click"
            | "left_click"
            | "double_click"
            | "right_click"
            | "middle_click"
            | "wheel_up"
            | "wheel_down"
            | "drag"
            | "drag_left"
    ) || input.strip_prefix("key:").is_some_and(is_supported_key)
        || input
            .strip_prefix("text:")
            .is_some_and(is_supported_text_input)
}

/// 校验窗口前置激活后当前前台窗口是否为预期窗口（句柄/进程一致，兼容最小化还原后指纹变化）。
#[cfg(windows)]
fn focus_window_verified(
    observation: &VisualObservation,
    target_window_id: &str,
    target_pid: u32,
    target_session_id: &str,
    requested_fingerprint: &str,
) -> bool {
    if observation.state != remoteops_domain::VisualSessionState::Ready {
        return false;
    }
    let Some(active_fp) = observation.active_window_fingerprint.as_deref() else {
        return false;
    };
    if active_fp == requested_fingerprint {
        return true;
    }
    observation.windows.iter().any(|window| {
        window.fingerprint == active_fp
            && window.window_id.eq_ignore_ascii_case(target_window_id)
            && window.process_id == target_pid
            && window.session_id == target_session_id
    })
}

#[cfg(windows)]
fn map_screenshot_point(
    x: i32,
    y: i32,
    display: &remoteops_domain::VisualDisplay,
    screenshot_scale_percent: u32,
) -> Result<(i32, i32), VisualProviderError> {
    if screenshot_scale_percent == 0 || display.logical_width == 0 || display.logical_height == 0 {
        return Err(VisualProviderError::Rejected("显示器缩放信息无效".into()));
    }
    let logical_x = i64::from(display.origin_x)
        + ((i64::from(x) - i64::from(display.origin_x)) * 100
            + i64::from(screenshot_scale_percent) / 2)
            / i64::from(screenshot_scale_percent);
    let logical_y = i64::from(display.origin_y)
        + ((i64::from(y) - i64::from(display.origin_y)) * 100
            + i64::from(screenshot_scale_percent) / 2)
            / i64::from(screenshot_scale_percent);
    let logical_x = i32::try_from(logical_x)
        .map_err(|_| VisualProviderError::Rejected("X 坐标超出整数范围".into()))?;
    let logical_y = i32::try_from(logical_y)
        .map_err(|_| VisualProviderError::Rejected("Y 坐标超出整数范围".into()))?;
    if !display.contains_logical_point(logical_x, logical_y) {
        return Err(VisualProviderError::Rejected(
            "坐标超出目标显示器边界".into(),
        ));
    }
    let physical_x = i64::from(display.physical_origin_x)
        + (i64::from(logical_x - display.origin_x) * i64::from(display.physical_width)
            + i64::from(display.logical_width) / 2)
            / i64::from(display.logical_width);
    let physical_y = i64::from(display.physical_origin_y)
        + (i64::from(logical_y - display.origin_y) * i64::from(display.physical_height)
            + i64::from(display.logical_height) / 2)
            / i64::from(display.logical_height);
    Ok((
        i32::try_from(physical_x)
            .map_err(|_| VisualProviderError::Rejected("物理 X 坐标超出整数范围".into()))?,
        i32::try_from(physical_y)
            .map_err(|_| VisualProviderError::Rejected("物理 Y 坐标超出整数范围".into()))?,
    ))
}

#[cfg(windows)]
fn cursor_effect_verified(
    target: &VisualTarget,
    input: &str,
    display: &remoteops_domain::VisualDisplay,
    observation: &VisualObservation,
) -> bool {
    let Some(((start_x, start_y), end)) = target.coordinate_points() else {
        return false;
    };
    let point = if matches!(input, "drag" | "drag_left") {
        end.unwrap_or((start_x, start_y))
    } else {
        (start_x, start_y)
    };
    let Ok((expected_x, expected_y)) = map_screenshot_point(
        point.0,
        point.1,
        display,
        match target {
            VisualTarget::Coordinate {
                screenshot_scale_percent,
                ..
            } => *screenshot_scale_percent,
            VisualTarget::Control { .. } => return false,
        },
    ) else {
        return false;
    };
    let (Some(actual_x), Some(actual_y)) = (observation.cursor_x, observation.cursor_y) else {
        return false;
    };
    (actual_x - expected_x).abs() <= 2 && (actual_y - expected_y).abs() <= 2
}

/// 仅将同一前台窗口中可见的 UIA 变化作为动作效果证据。
#[cfg(windows)]
fn observed_uia_change(before: &VisualObservation, after: &VisualObservation) -> bool {
    after.state == remoteops_domain::VisualSessionState::Ready
        && before.active_window_fingerprint.is_some()
        && same_observed_window(before, after)
        && before
            .ui_tree
            .as_ref()
            .is_some_and(|tree| tree.get("available") == Some(&serde_json::Value::Bool(true)))
        && after
            .ui_tree
            .as_ref()
            .is_some_and(|tree| tree.get("available") == Some(&serde_json::Value::Bool(true)))
        && before.ui_tree.as_ref().map(native_uia_state)
            != after.ui_tree.as_ref().map(native_uia_state)
}

/// 标题或位置变化会刷新窗口指纹，使用两次观察中的原生句柄和进程核对同一窗口。
#[cfg(windows)]
fn same_observed_window(before: &VisualObservation, after: &VisualObservation) -> bool {
    if before.active_window_fingerprint == after.active_window_fingerprint {
        return before.active_window_fingerprint.is_some();
    }
    let find = |observation: &VisualObservation| {
        observation
            .windows
            .iter()
            .find(|window| {
                Some(window.fingerprint.as_str())
                    == observation.active_window_fingerprint.as_deref()
            })
            .map(|window| {
                (
                    window.window_id.clone(),
                    window.process_id,
                    window.session_id.clone(),
                )
            })
    };
    let previous = find(before);
    previous.is_some() && previous == find(after)
}

/// 点击等动作可能通过切换前台窗口产生效果（例如任务栏按钮），此时窗口内 UIA 树不再可比。
#[cfg(windows)]
fn foreground_window_switched(before: &VisualObservation, after: &VisualObservation) -> bool {
    after.state == remoteops_domain::VisualSessionState::Ready
        && before.active_window_fingerprint.is_some()
        && after.active_window_fingerprint.is_some()
        && before.active_window_fingerprint != after.active_window_fingerprint
}

/// 剔除上游光标、其他窗口和诊断元信息；它们不能证明目标控件操作生效。
/// 弹出层参与比较，右键菜单出现或消失都算可观测变化。
#[cfg(windows)]
fn native_uia_state(node: &serde_json::Value) -> serde_json::Value {
    fn map_nodes(value: Option<&serde_json::Value>) -> Option<Vec<serde_json::Value>> {
        value
            .and_then(serde_json::Value::as_array)
            .map(|items| items.iter().map(native_uia_state).collect())
    }
    serde_json::json!({
        "name":node.get("name"),
        "automation_id":node.get("automation_id"),
        "control_type":node.get("control_type"),
        "children":map_nodes(node.get("children")),
        "popups":map_nodes(node.get("popups"))
    })
}

/// 创建当前宿主的默认图形 Provider。
#[must_use]
pub fn default_visual_provider() -> std::sync::Arc<dyn VisualProvider> {
    #[cfg(windows)]
    {
        std::sync::Arc::new(WindowsVisualProvider::default())
    }
    #[cfg(not(windows))]
    {
        std::sync::Arc::new(UnavailableVisualProvider)
    }
}

#[async_trait]
impl VisualProvider for UnavailableVisualProvider {
    async fn observe(
        &self,
        _request_id: RequestId,
        _session_id: SessionId,
        _include_screenshot: bool,
        _include_ui_tree: bool,
        _display_id: Option<&str>,
    ) -> Result<VisualObservation, VisualProviderError> {
        Err(VisualProviderError::Unavailable)
    }
    async fn focus_window(
        &self,
        _request_id: RequestId,
        _session_id: SessionId,
        _window_fingerprint: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        Err(VisualProviderError::Unavailable)
    }
    async fn wait_for(
        &self,
        _request_id: RequestId,
        _session_id: SessionId,
        _condition: &str,
        _timeout_millis: u64,
    ) -> Result<VisualObservation, VisualProviderError> {
        Err(VisualProviderError::Unavailable)
    }
    async fn invoke(
        &self,
        _request_id: RequestId,
        _session_id: SessionId,
        _target: &VisualTarget,
        _action: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        Err(VisualProviderError::Unavailable)
    }
    async fn type_text(
        &self,
        _request_id: RequestId,
        _session_id: SessionId,
        _target: &VisualTarget,
        _text: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        Err(VisualProviderError::Unavailable)
    }
    async fn send_input(
        &self,
        _request_id: RequestId,
        _session_id: SessionId,
        _target: &VisualTarget,
        _input: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        Err(VisualProviderError::Unavailable)
    }
    async fn stop(&self, _session_id: SessionId) -> Result<(), VisualProviderError> {
        Err(VisualProviderError::Unavailable)
    }
}

/// 跨平台测试使用的内存 Provider。
#[derive(Default)]
pub struct MockVisualProvider;

#[async_trait]
impl VisualProvider for MockVisualProvider {
    async fn observe(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        include_screenshot: bool,
        include_ui_tree: bool,
        _display_id: Option<&str>,
    ) -> Result<VisualObservation, VisualProviderError> {
        Ok(VisualObservation {
            request_id,
            session_id,
            provider_instance_id: "mock".to_owned(),
            state: remoteops_domain::VisualSessionState::Ready,
            windows: Vec::new(),
            displays: Vec::new(),
            active_window_fingerprint: None,
            ui_tree: include_ui_tree.then(|| serde_json::json!({"mock": true})),
            screenshot_base64: include_screenshot.then(|| "mock".to_owned()),
            screenshot_width: include_screenshot.then_some(1),
            screenshot_height: include_screenshot.then_some(1),
            screenshot_scale_percent: include_screenshot.then_some(100),
            cursor_x: None,
            cursor_y: None,
            redacted: true,
        })
    }

    async fn focus_window(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        _window_fingerprint: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        Ok(VisualActionResult {
            request_id,
            session_id,
            action_sent: true,
            effect_verified: true,
            observation: Some(
                self.observe(request_id, session_id, false, true, None)
                    .await?,
            ),
            error_code: None,
            message: "mock focus_window completed".to_owned(),
        })
    }

    async fn wait_for(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        _condition: &str,
        _timeout_millis: u64,
    ) -> Result<VisualObservation, VisualProviderError> {
        self.observe(request_id, session_id, false, true, None)
            .await
    }

    async fn invoke(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        _target: &VisualTarget,
        _action: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        Ok(VisualActionResult {
            request_id,
            session_id,
            action_sent: true,
            effect_verified: true,
            observation: Some(
                self.observe(request_id, session_id, false, true, None)
                    .await?,
            ),
            error_code: None,
            message: "mock invoke completed".to_owned(),
        })
    }

    async fn type_text(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        target: &VisualTarget,
        _text: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        self.invoke(request_id, session_id, target, "type_text")
            .await
    }

    async fn send_input(
        &self,
        request_id: RequestId,
        session_id: SessionId,
        target: &VisualTarget,
        _input: &str,
    ) -> Result<VisualActionResult, VisualProviderError> {
        self.invoke(request_id, session_id, target, "send_input")
            .await
    }

    async fn stop(&self, _session_id: SessionId) -> Result<(), VisualProviderError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[tokio::test]
    async fn managed_uia_proxies_initialize_before_dynamic_powershell_calls() {
        // 冷启动进程覆盖 WPF 的默认代理栈遍历错误；不依赖已打开的桌面窗口。
        let script = format!(
            r"{UIA_CLIENT_INITIALIZATION}
[RemoteOpsUiaClientBootstrap]::Initialize()
[System.Windows.Automation.ClientSettings]::RegisterClientSideProviders([System.Windows.Automation.ClientSideProviderDescription[]]@())
[pscustomobject]@{{initialized=$true}} | ConvertTo-Json -Compress
"
        );
        let mut command = hidden_powershell_command();
        command.args(["-NoProfile", "-NonInteractive", "-STA", "-Command", &script]);
        let output = run_desktop_command(command).await.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["initialized"], true);
    }

    #[cfg(windows)]
    #[test]
    fn keyboard_input_requires_non_empty_key_name() {
        assert!(is_supported_input("key:ENTER"));
        assert!(is_supported_input("key:CTRL+A"));
        assert!(is_supported_input("key:PGUP"));
        assert!(is_supported_input("key:PAGEUP"));
        assert!(is_supported_input("key:PGDN"));
        assert!(is_supported_input("key:PAGEDOWN"));
        assert!(is_supported_input("key:INSERT"));
        assert!(is_supported_input("key:WIN"));
        assert!(is_supported_input("key:LWIN"));
        assert!(is_supported_input("key:CTRL+S"));
        assert!(is_supported_input("key:CTRL+F"));
        assert!(is_supported_input("key:CTRL+N"));
        assert!(is_supported_input("key:CTRL+T"));
        assert!(is_supported_input("key:CTRL+P"));
        assert!(is_supported_input("key:CTRL+R"));
        assert!(is_supported_input("key:CTRL+H"));
        assert!(is_supported_input("key:CTRL+O"));
        assert!(is_supported_input("key:CTRL+ENTER"));
        assert!(is_supported_input("key:SHIFT+ENTER"));
        assert!(is_supported_input("key:CTRL+SHIFT+S"));
        assert!(is_supported_input("key:CTRL+SHIFT+Z"));
        assert!(is_supported_input("key:CTRL+SHIFT+T"));
        assert!(is_supported_input("key:ALT+LEFT"));
        assert!(is_supported_input("key:ALT+RIGHT"));
        assert!(is_supported_input("key:F12"));
        assert!(is_supported_input("key:a"));
        assert!(is_supported_input("text:你好 RemoteOps! 123"));
        assert!(!is_supported_input("key:"));
        assert!(!is_supported_input("key:CTRL+ALT+DEL"));
        assert!(!is_supported_input("key:F13"));
        assert!(!is_supported_input("keyboard:ENTER"));
        assert!(!is_supported_input("text:"));
        assert!(!is_supported_input("text:line1\nline2"));
        assert!(!is_supported_input("text:bad\x00char"));
        assert!(!is_supported_input(&format!("text:{}", "a".repeat(4_097))));
        assert!(is_supported_input(&format!("text:{}", "中".repeat(4_096))));
    }

    #[cfg(windows)]
    #[test]
    fn uia_actions_cover_all_standard_patterns() {
        for action in [
            "invoke",
            "click",
            "submit",
            "press_enter",
            "toggle",
            "select",
            "expand",
            "collapse",
            "scroll_up",
            "scroll_down",
        ] {
            assert!(is_supported_uia_action(action), "{action}");
        }
        assert!(!is_supported_uia_action("delete"));
        assert!(!is_supported_uia_action(""));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn unicode_sendinput_struct_matches_win32_abi_size() {
        let script = format!(
            r"$ErrorActionPreference='Stop'
{UNICODE_SENDINPUT_HELPER}
$size=[Runtime.InteropServices.Marshal]::SizeOf([type][RemoteOpsUnicodeInput+INPUT])
[pscustomobject]@{{size=$size; ptr=[IntPtr]::Size}} | ConvertTo-Json -Compress
"
        );
        let mut command = hidden_powershell_command();
        command.args(["-NoProfile", "-NonInteractive", "-STA", "-Command", &script]);
        let output = run_desktop_command(command).await.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let expected = if value["ptr"].as_u64() == Some(8) {
            40
        } else {
            28
        };
        assert_eq!(value["size"].as_u64(), Some(expected));
    }

    #[cfg(windows)]
    #[test]
    fn focus_window_verification_handles_restored_window_fingerprint_change() {
        let window = remoteops_domain::VisualWindow {
            window_id: "0x12ab".to_owned(),
            process_id: 4242,
            process_name: "notepad".to_owned(),
            title: "记事本".to_owned(),
            automation_id: None,
            session_id: "1".to_owned(),
            left: 100,
            top: 100,
            width: 800,
            height: 600,
            fingerprint: "restored-fingerprint".to_owned(),
        };
        let observation = VisualObservation {
            request_id: RequestId::new(),
            session_id: SessionId::new(),
            provider_instance_id: "test".to_owned(),
            state: remoteops_domain::VisualSessionState::Ready,
            windows: vec![window],
            displays: Vec::new(),
            active_window_fingerprint: Some("restored-fingerprint".to_owned()),
            ui_tree: None,
            screenshot_base64: None,
            screenshot_width: None,
            screenshot_height: None,
            screenshot_scale_percent: None,
            cursor_x: None,
            cursor_y: None,
            redacted: false,
        };
        assert!(focus_window_verified(
            &observation,
            "0x12AB",
            4242,
            "1",
            "minimized-old-fingerprint"
        ));
        assert!(!focus_window_verified(
            &observation,
            "0x9999",
            4242,
            "1",
            "minimized-old-fingerprint"
        ));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn runtime_ids_distinguish_duplicate_controls_and_preserve_unicode() {
        let script = format!(
            r"{UIA_CONTROL_HELPERS}
[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false)
$a=[pscustomobject]@{{Current=[pscustomobject]@{{Name=('Control'+[char]0xD83D+[char]0xDE80);AutomationId='same';ControlType=[pscustomobject]@{{ProgrammaticName='ControlType.Button'}}}}}}
$b=[pscustomobject]@{{Current=$a.Current}}
$a | Add-Member -MemberType ScriptMethod -Name GetRuntimeId -Value {{return @(1,2)}}
$b | Add-Member -MemberType ScriptMethod -Name GetRuntimeId -Value {{return @(1,3)}}
[pscustomobject]@{{first=(Get-RemoteOpsControlFingerprint $a 'window');repeat=(Get-RemoteOpsControlFingerprint $a 'window');second=(Get-RemoteOpsControlFingerprint $b 'window');name=(Safe-Text $a.Current.Name);short_type=(Test-RemoteOpsControlType 'ControlType.Button' 'button')}} | ConvertTo-Json -Compress
"
        );
        let mut command = hidden_powershell_command();
        command.args(["-NoProfile", "-NonInteractive", "-STA", "-Command", &script]);
        let output = run_desktop_command(command).await.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["first"], value["repeat"]);
        assert_ne!(value["first"], value["second"]);
        assert_eq!(value["name"], "Control🚀");
        assert_eq!(value["short_type"], true);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn foreground_probe_has_complete_native_layout_and_honest_source() {
        let script = format!(
            r"$ErrorActionPreference='Stop'
{TARGET_WINDOW_GUARD}
$info=New-Object RemoteOpsTarget+GUITHREADINFO
$size=[Runtime.InteropServices.Marshal]::SizeOf($info)
$offset=[Runtime.InteropServices.Marshal]::OffsetOf([RemoteOpsTarget+GUITHREADINFO],'rcCaret').ToInt64()
$info.cbSize=$size
$success=[RemoteOpsTarget]::GetGUIThreadInfo(0,[ref]$info)
$errorCode=if($success){{0}}else{{[Runtime.InteropServices.Marshal]::GetLastWin32Error()}}
$foreground=Get-RemoteOpsForeground
[pscustomobject]@{{size=$size; caret_offset=$offset; pointer_size=[IntPtr]::Size; error_code=$errorCode; handle=$foreground.handle.ToInt64(); source=$foreground.source}} | ConvertTo-Json -Compress
"
        );
        let mut command = hidden_powershell_command();
        command.args(["-NoProfile", "-NonInteractive", "-STA", "-Command", &script]);
        let output = run_desktop_command(command).await.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let pointer_size = value["pointer_size"].as_u64().unwrap();
        assert_eq!(value["size"], 24 + 6 * pointer_size);
        assert_eq!(value["caret_offset"], 8 + 6 * pointer_size);
        // ERROR_INVALID_PARAMETER 会暴露遗漏 rcCaret 导致的错误 cbSize。
        assert_ne!(value["error_code"], 87);
        if value["handle"] == 0 {
            assert_eq!(value["source"], "unavailable");
        } else {
            assert!(matches!(
                value["source"].as_str(),
                Some("GetForegroundWindow" | "GetGUIThreadInfo")
            ));
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "需要已登录的 Windows 交互桌面；仅做只读观察"]
    async fn native_interactive_observation_reports_windows_and_uia_diagnostics() {
        let provider = WindowsVisualProvider {
            mcp_supervisor: tokio::sync::Mutex::new(None),
            stdio_mcp: tokio::sync::Mutex::new(None),
            stdio_config: None,
            mcp_configuration_error: None,
        };
        let observation = provider
            .observe(RequestId::new(), SessionId::new(), false, true, None)
            .await
            .unwrap();
        assert_eq!(
            observation.state,
            remoteops_domain::VisualSessionState::Ready
        );
        assert_ne!(
            observation.windows,
            [] as [remoteops_domain::VisualWindow; 0]
        );
        assert!(observation.active_window_fingerprint.is_some());
        let tree = observation.ui_tree.unwrap();
        assert!(tree["diagnostics"]["process_session_id"].as_u64().unwrap() > 0);
        assert_eq!(tree["diagnostics"]["window_station"], "WinSta0");
        assert_eq!(tree["diagnostics"]["apartment_state"], "STA");
        assert_eq!(
            tree["available"], true,
            "UIA 不可用原因：{}",
            tree["reason"]
        );
        assert_eq!(tree["target_fingerprint"].as_str().unwrap().len(), 64);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn effect_verification_rejects_noop_failed_tree_and_changed_window() {
        let mut before = MockVisualProvider
            .observe(RequestId::new(), SessionId::new(), false, true, None)
            .await
            .expect("测试观察应成功");
        before.active_window_fingerprint = Some("target".into());
        before.ui_tree = Some(serde_json::json!({"available":true,"children":[]}));
        assert!(!observed_uia_change(&before, &before));
        let mut metadata_only = before.clone();
        metadata_only.ui_tree.as_mut().unwrap()["upstream"] =
            serde_json::json!({"snapshot":"Cursor Position: (100, 200)"});
        assert!(!observed_uia_change(&before, &metadata_only));
        metadata_only.ui_tree.as_mut().unwrap()["diagnostics"] =
            serde_json::json!({"capture_ms":50});
        assert!(!observed_uia_change(&before, &metadata_only));
        let mut after = before.clone();
        after.ui_tree = Some(serde_json::json!({"available":true,"children":[{"name":"menu"}]}));
        assert!(observed_uia_change(&before, &after));
        after.active_window_fingerprint = Some("different-window".into());
        assert!(!observed_uia_change(&before, &after));
        after
            .active_window_fingerprint
            .clone_from(&before.active_window_fingerprint);
        after.ui_tree = Some(serde_json::json!({"available":false,"reason":"timeout"}));
        assert!(!observed_uia_change(&before, &after));
    }

    #[tokio::test]
    async fn mock_provider_returns_redacted_observation_and_verified_action() {
        let provider = MockVisualProvider;
        let session_id = SessionId::new();
        let observation = provider
            .observe(RequestId::new(), session_id, true, true, None)
            .await
            .expect("mock observation should succeed");
        assert!(observation.redacted);
        assert!(observation.screenshot_base64.is_some());
        assert!(observation.ui_tree.is_some());

        let focused = provider
            .focus_window(RequestId::new(), session_id, "window")
            .await
            .expect("mock focus_window should succeed");
        assert!(focused.action_sent);
        assert!(focused.effect_verified);

        let target = VisualTarget::Control {
            window_fingerprint: "window".to_owned(),
            automation_id: Some("ok".to_owned()),
            name: Some("OK".to_owned()),
            control_type: Some("button".to_owned()),
            target_fingerprint: "control".to_owned(),
        };
        let result = provider
            .invoke(RequestId::new(), session_id, &target, "invoke")
            .await
            .expect("mock invoke should succeed");
        assert!(result.action_sent);
        assert!(result.effect_verified);
    }

    #[cfg(windows)]
    #[test]
    fn listview_helpers_keep_file_children_and_control_rectangles() {
        // Explorer 的文件项目只在 ListView 的 RawView 子树里可见，退化成 ControlView 就看不到文件列表。
        assert!(UIA_CONTROL_HELPERS.contains("RawViewWalker"));
        assert!(UIA_CONTROL_HELPERS.contains("if($id -ceq 'listview')"));
        // 节点必须带矩形，控制器才能据此换算坐标，而不是靠截图目测。
        assert!(UIA_CONTROL_HELPERS.contains("function Get-RemoteOpsNodeRect"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn control_rect_helper_reports_visible_bounds_and_skips_empty_elements() {
        let script = format!(
            r"{UIA_CONTROL_HELPERS}
[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false)
$visible=[pscustomobject]@{{Current=[pscustomobject]@{{BoundingRectangle=[pscustomobject]@{{X=10.4;Y=20.6;Width=100.2;Height=30.9}}}}}}
$empty=[pscustomobject]@{{Current=[pscustomobject]@{{BoundingRectangle=[pscustomobject]@{{X=0;Y=0;Width=0;Height=0}}}}}}
$offscreen=[pscustomobject]@{{Current=[pscustomobject]@{{BoundingRectangle=[pscustomobject]@{{X=-32000;Y=-32000;Width=160;Height=28}}}}}}
[pscustomobject]@{{visible=(Get-RemoteOpsNodeRect $visible);empty=(Get-RemoteOpsNodeRect $empty);offscreen=(Get-RemoteOpsNodeRect $offscreen)}} | ConvertTo-Json -Compress -Depth 4
"
        );
        let mut command = hidden_powershell_command();
        command.args(["-NoProfile", "-NonInteractive", "-STA", "-Command", &script]);
        let output = run_desktop_command(command).await.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["visible"]["x"], 10);
        assert_eq!(value["visible"]["y"], 21);
        assert_eq!(value["visible"]["width"], 100);
        assert_eq!(value["visible"]["height"], 31);
        assert!(value["empty"].is_null());
        assert_eq!(value["offscreen"]["x"], -32000);
    }

    #[cfg(windows)]
    #[test]
    fn foreground_window_switch_counts_as_observable_effect() {
        fn observation(fingerprint: Option<&str>) -> VisualObservation {
            VisualObservation {
                request_id: RequestId::new(),
                session_id: SessionId::new(),
                provider_instance_id: "test".to_owned(),
                state: remoteops_domain::VisualSessionState::Ready,
                windows: Vec::new(),
                displays: Vec::new(),
                active_window_fingerprint: fingerprint.map(str::to_owned),
                ui_tree: None,
                screenshot_base64: None,
                screenshot_width: None,
                screenshot_height: None,
                screenshot_scale_percent: None,
                cursor_x: None,
                cursor_y: None,
                redacted: false,
            }
        }
        // 点击任务栏图标会切换前台窗口，切换本身就是可观测效果。
        assert!(foreground_window_switched(
            &observation(Some("before-window")),
            &observation(Some("after-window"))
        ));
        // 前台丢失或未识别时不能当作效果证据。
        assert!(!foreground_window_switched(
            &observation(Some("before-window")),
            &observation(None)
        ));
        assert!(!foreground_window_switched(
            &observation(None),
            &observation(Some("after-window"))
        ));
        assert!(!foreground_window_switched(
            &observation(Some("same-window")),
            &observation(Some("same-window"))
        ));
    }

    #[cfg(windows)]
    #[test]
    fn popup_appearance_counts_as_observable_effect() {
        let tree = |popups: serde_json::Value| {
            serde_json::json!({
                "available": true,
                "name": "Temp - 文件资源管理器",
                "children": [{"name": "项目视图"}],
                "popups": popups
            })
        };
        let make = |ui: serde_json::Value| VisualObservation {
            request_id: RequestId::new(),
            session_id: SessionId::new(),
            provider_instance_id: "test".to_owned(),
            state: remoteops_domain::VisualSessionState::Ready,
            windows: Vec::new(),
            displays: Vec::new(),
            active_window_fingerprint: Some("window".to_owned()),
            ui_tree: Some(ui),
            screenshot_base64: None,
            screenshot_width: None,
            screenshot_height: None,
            screenshot_scale_percent: None,
            cursor_x: None,
            cursor_y: None,
            redacted: false,
        };
        let closed = make(tree(serde_json::json!([])));
        let opened = make(tree(
            serde_json::json!([{"name": "打开", "control_type": "ControlType.MenuItem"}]),
        ));
        // 右键菜单弹出虽然没有改变前台窗口子树，仍然是可观测的界面变化。
        assert!(observed_uia_change(&closed, &opened));
        // 弹出层保持不变时不产生误判。
        assert!(!observed_uia_change(&closed, &closed.clone()));
    }

    #[cfg(windows)]
    #[test]
    fn target_recheck_tolerates_window_geometry_changes() {
        // 拖拽和窗口按钮会改变窗口位置或标题；末尾复核必须用句柄，
        // 否则拿包含位置与标题的完整指纹复比一定会报 foreground_target_changed。
        assert!(TARGET_WINDOW_GUARD.contains("function Assert-RemoteOpsTargetUnchanged"));
        assert!(
            TARGET_WINDOW_GUARD
                .contains("if($current -ne $initialHandle){throw 'foreground_window_changed'}")
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn dpi_awareness_helper_queries_valid_monitor_dpi_and_sendinput_rejects_control_chars() {
        let script = format!(
            r#"$ErrorActionPreference='Stop'
{TARGET_WINDOW_GUARD}
{UNICODE_SENDINPUT_HELPER}
$dpi=[RemoteOpsTarget]::QueryRectDpi(0,0,100,100)
$rejected=$false
try {{
  [RemoteOpsUnicodeInput]::SendUnicodeText([IntPtr]::Zero, "a`nb")
}} catch {{
  if ($_.Exception.Message -match 'control_character_not_allowed|foreground_window_') {{ $rejected=$true }}
}}
[pscustomobject]@{{dpi=$dpi; rejected=$rejected}} | ConvertTo-Json -Compress
"#
        );
        let mut command = hidden_powershell_command();
        command.args(["-NoProfile", "-NonInteractive", "-STA", "-Command", &script]);
        let output = run_desktop_command(command).await.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let dpi = value["dpi"].as_u64().unwrap();
        assert!((72..=960).contains(&dpi), "unexpected dpi: {dpi}");
        assert_eq!(value["rejected"], true);
    }
}
