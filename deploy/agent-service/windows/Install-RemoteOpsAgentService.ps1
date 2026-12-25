[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [string]$ConfigPath,
    [string]$ServiceExecutable,
    [string]$InstallRoot = "$env:ProgramFiles\RemoteOps\Agent",
    [string]$DataRoot = "$env:ProgramData\RemoteOps\Agent",
    [ValidatePattern('^[A-Za-z0-9_.-]{1,128}$')]
    [string]$ServiceName = 'RemoteOpsAgent',
    [ValidateNotNullOrEmpty()]
    [string]$DisplayName = 'RemoteOps Agent',
    [switch]$AllowLocalSystem,
    [switch]$StartService
)

$ErrorActionPreference = 'Stop'
# Windows PowerShell 5.1 在脚本正文中才能可靠取得 PSScriptRoot。
if ([string]::IsNullOrWhiteSpace($ServiceExecutable)) {
    $ServiceExecutable = Join-Path $PSScriptRoot '..\..\..\target\release\remoteops-agent-service.exe'
}
if ($ServiceName -ne 'RemoteOpsAgent' -and (-not $PSBoundParameters.ContainsKey('InstallRoot') -or -not $PSBoundParameters.ContainsKey('DataRoot'))) {
    throw '定制服务必须显式指定独立 InstallRoot 与 DataRoot，避免覆盖通用服务目录'
}
function Assert-NoReparsePointInPath {
    param(
        [Parameter(Mandatory)][string]$Path,
        [Parameter(Mandatory)][string]$Purpose
    )
    $current = [System.IO.Path]::GetFullPath($Path)
    $rootPath = [System.IO.Path]::GetPathRoot($current)
    if ($current.Length -gt $rootPath.Length) {
        $current = $current.TrimEnd('\', '/')
    }
    while (-not [string]::IsNullOrEmpty($current)) {
        $item = Get-Item -LiteralPath $current -Force -ErrorAction SilentlyContinue
        if ($null -ne $item -and ($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint)) {
            throw "拒绝${Purpose}包含符号链接或挂载点的路径：$current"
        }
        $parent = Split-Path -Parent $current
        if ([string]::IsNullOrEmpty($parent) -or $parent.Equals($current, [System.StringComparison]::OrdinalIgnoreCase)) {
            break
        }
        $current = $parent
    }
}

$resolvedExecutable = [System.IO.Path]::GetFullPath((Resolve-Path -LiteralPath $ServiceExecutable).Path)
$resolvedConfig = [System.IO.Path]::GetFullPath((Resolve-Path -LiteralPath $ConfigPath).Path)
$resolvedInstallRoot = [System.IO.Path]::GetFullPath($InstallRoot)
$resolvedDataRoot = [System.IO.Path]::GetFullPath($DataRoot)
$installedExecutable = [System.IO.Path]::GetFullPath((Join-Path $resolvedInstallRoot 'remoteops-agent-service.exe'))
$installedConfig = [System.IO.Path]::GetFullPath((Join-Path $resolvedDataRoot 'agent-config.json'))
$statusFile = [System.IO.Path]::GetFullPath((Join-Path $resolvedDataRoot 'runtime-status.json'))
$transferRoot = [System.IO.Path]::GetFullPath((Join-Path $resolvedDataRoot 'transfer'))
$logRoot = [System.IO.Path]::GetFullPath((Join-Path $resolvedDataRoot 'logs'))

if (-not (Test-Path -LiteralPath $resolvedExecutable -PathType Leaf)) {
    throw "服务程序路径无效或不是文件：$resolvedExecutable"
}
if (-not (Test-Path -LiteralPath $resolvedConfig -PathType Leaf)) {
    throw "配置文件路径无效或不是文件：$resolvedConfig"
}

Assert-NoReparsePointInPath -Path $resolvedExecutable -Purpose '源服务程序'
Assert-NoReparsePointInPath -Path $resolvedConfig -Purpose '源配置文件'
Assert-NoReparsePointInPath -Path $installedExecutable -Purpose '安装程序目录及目标文件'
Assert-NoReparsePointInPath -Path $installedConfig -Purpose '配置数据目录及目标文件'
Assert-NoReparsePointInPath -Path $transferRoot -Purpose '文件传输目录'
Assert-NoReparsePointInPath -Path $logRoot -Purpose '日志目录'

# 在停止现有服务与覆盖文件前先校验配置文件格式，避免坏配置导致线上服务停机。
$rawConfig = [System.IO.File]::ReadAllText($resolvedConfig, [System.Text.Encoding]::UTF8)
if ([string]::IsNullOrWhiteSpace($rawConfig)) {
    throw "配置文件内容为空：$resolvedConfig"
}
try {
    $parsedConfig = $rawConfig | ConvertFrom-Json -ErrorAction Stop
    if ($null -eq $parsedConfig -or $parsedConfig -isnot [pscustomobject]) {
        throw '配置根节点必须是 JSON 对象'
    }
}
catch {
    throw "配置文件 JSON 校验失败（已中止安装，未停止现有服务）：$resolvedConfig；$($_.Exception.Message)"
}

$existing = Get-Service -Name $serviceName -ErrorAction SilentlyContinue
if ($null -ne $existing -and $existing.Status -ne 'Stopped') {
    Stop-Service -Name $serviceName -Force -ErrorAction Stop
    $existing.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(30))
}

New-Item -ItemType Directory -Path $resolvedInstallRoot, $resolvedDataRoot, $transferRoot, $logRoot -Force | Out-Null

$installAclArgs = @(
    $resolvedInstallRoot, '/inheritance:r', '/grant:r',
    '*S-1-5-18:(OI)(CI)(F)',
    '*S-1-5-32-544:(OI)(CI)(F)',
    '*S-1-5-32-545:(OI)(CI)(RX)'
)
if (-not $AllowLocalSystem) {
    $installAclArgs += '*S-1-5-19:(OI)(CI)(RX)'
}
& icacls.exe @installAclArgs | Out-Null
if ($LASTEXITCODE -ne 0) {
    throw "无法设置 Agent 服务程序目录 ACL：$resolvedInstallRoot"
}

# 数据根目录对 LocalService 仅授予遍历/新建权限（不含 DC/D），避免删除或替换只读配置文件；
# 子目录与新建运行时文件（status/state/transfer/logs）通过 (OI)(CI)(IO)(M) 继承读写改删权限。
$dataAclArgs = @(
    $resolvedDataRoot, '/inheritance:r', '/grant:r',
    '*S-1-5-18:(OI)(CI)(F)',
    '*S-1-5-32-544:(OI)(CI)(F)'
)
if (-not $AllowLocalSystem) {
    $dataAclArgs += '*S-1-5-19:(RX,WD,AD)'
    $dataAclArgs += '*S-1-5-19:(OI)(CI)(IO)(M)'
}
& icacls.exe @dataAclArgs | Out-Null
if ($LASTEXITCODE -ne 0) {
    throw "无法设置 Agent 服务数据目录 ACL：$resolvedDataRoot"
}

if (-not $resolvedExecutable.Equals($installedExecutable, [System.StringComparison]::OrdinalIgnoreCase)) {
    Copy-Item -LiteralPath $resolvedExecutable -Destination $installedExecutable -Force
}
if (-not $resolvedConfig.Equals($installedConfig, [System.StringComparison]::OrdinalIgnoreCase)) {
    Copy-Item -LiteralPath $resolvedConfig -Destination $installedConfig -Force
}

$configAclArgs = @(
    $installedConfig, '/inheritance:r', '/grant:r',
    '*S-1-5-18:(F)',
    '*S-1-5-32-544:(F)'
)
if (-not $AllowLocalSystem) {
    $configAclArgs += '*S-1-5-19:(R)'
}
& icacls.exe @configAclArgs | Out-Null
if ($LASTEXITCODE -ne 0) {
    throw "无法设置 Agent 服务配置文件 ACL：$installedConfig"
}

$account = if ($AllowLocalSystem) { 'LocalSystem' } else { 'NT AUTHORITY\LocalService' }
$binPath = "`"$installedExecutable`" --config `"$installedConfig`" --status-file `"$statusFile`""
# 结构化传递 PathName，避免 PowerShell 5.1 向 sc.exe 传参时重写内部引号。
$existingCim = Get-CimInstance -ClassName Win32_Service -Filter "Name='$serviceName'" -ErrorAction Stop
$serviceArguments = @{
    DisplayName = $DisplayName
    PathName = $binPath
    StartMode = 'Automatic'
    StartName = $account
    # 仅支持上述两个内置账户；显式空密码不用于自定义服务账户。
    StartPassword = ''
}
if ($null -eq $existingCim) {
    $serviceArguments.Name = $serviceName
    $serviceArguments.ServiceType = [byte]16
    $serviceArguments.ErrorControl = [byte]1
    $serviceArguments.DesktopInteract = $false
    $result = Invoke-CimMethod -ClassName Win32_Service -MethodName Create -Arguments $serviceArguments -ErrorAction Stop
    $operation = '创建'
}
else {
    $result = Invoke-CimMethod -InputObject $existingCim -MethodName Change -Arguments $serviceArguments -ErrorAction Stop
    $operation = '更新'
}
if ($null -eq $result -or $result.ReturnValue -ne 0) {
    throw "$operation Windows Service 失败：$serviceName；CIM 返回码：$($result.ReturnValue)"
}

Set-Service -Name $serviceName -Description 'RemoteOps 可选被控端服务；权限仍受本机 FullAccess 授权和控制者审批约束。' -ErrorAction Stop
$failureOutput = & sc.exe failure $serviceName reset= 86400 actions= restart/5000/restart/30000/none/0 2>&1
$failureExitCode = $LASTEXITCODE
if ($failureExitCode -ne 0) {
    throw "配置 Windows Service 故障恢复失败：$serviceName；sc.exe 返回码：$failureExitCode；$($failureOutput -join [Environment]::NewLine)"
}

$failureFlagOutput = & sc.exe failureflag $serviceName 1 2>&1
$failureFlagExitCode = $LASTEXITCODE
if ($failureFlagExitCode -ne 0) {
    throw "配置 Windows Service 非零退出故障恢复标志失败：$serviceName；sc.exe 返回码：$failureFlagExitCode；$($failureFlagOutput -join [Environment]::NewLine)"
}

if ($StartService) {
    Start-Service -Name $serviceName
}
Write-Output "已安装 $serviceName；配置保存在 $installedConfig；服务账户：$account"

