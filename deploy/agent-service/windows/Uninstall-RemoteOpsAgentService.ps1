[CmdletBinding(SupportsShouldProcess)]
param(
    [ValidatePattern('^[A-Za-z0-9_.-]{1,128}$')]
    [string]$ServiceName = 'RemoteOpsAgent',
    [string]$InstallRoot = "$env:ProgramFiles\RemoteOps\Agent",
    [string]$DataRoot = "$env:ProgramData\RemoteOps\Agent",
    [switch]$PurgeData
)

$ErrorActionPreference = 'Stop'
if ($ServiceName -ne 'RemoteOpsAgent' -and (-not $PSBoundParameters.ContainsKey('InstallRoot') -or -not $PSBoundParameters.ContainsKey('DataRoot'))) {
    throw '卸载定制服务必须显式指定独立 InstallRoot 与 DataRoot'
}
function Assert-SafeChildPath([string]$Path, [string]$Root, [string]$Label) {
    $resolvedPath = [System.IO.Path]::GetFullPath($Path).TrimEnd('\')
    $resolvedRoot = [System.IO.Path]::GetFullPath($Root).TrimEnd('\')
    $requiredPrefix = "$resolvedRoot\"
    if ($resolvedPath.Equals($resolvedRoot, [System.StringComparison]::OrdinalIgnoreCase) -or
        -not $resolvedPath.StartsWith($requiredPrefix, [System.StringComparison]::OrdinalIgnoreCase)) {
        throw "拒绝清理不在 $Label 子目录下的路径：$resolvedPath"
    }
    $current = $resolvedPath
    while (-not [string]::IsNullOrEmpty($current)) {
        $item = Get-Item -LiteralPath $current -Force -ErrorAction SilentlyContinue
        if ($null -ne $item -and ($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint)) {
            throw "拒绝清理包含符号链接或挂载点的路径：$current"
        }
        $parent = Split-Path -Parent $current
        if ([string]::IsNullOrEmpty($parent) -or $parent.Equals($current, [System.StringComparison]::OrdinalIgnoreCase)) {
            break
        }
        $current = $parent
    }
    return $resolvedPath
}

$service = Get-Service -Name $serviceName -ErrorAction SilentlyContinue
if ($null -ne $service) {
    if ($service.Status -ne 'Stopped' -and $PSCmdlet.ShouldProcess($serviceName, '停止 RemoteOps Agent Service')) {
        Stop-Service -Name $serviceName -Force -ErrorAction Stop
        $service.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(30))
    }
    if ($PSCmdlet.ShouldProcess($serviceName, '删除 RemoteOps Agent Service')) {
        & sc.exe delete $serviceName | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "删除 Windows Service 失败：$serviceName" }
    }
}
if (Test-Path -LiteralPath $InstallRoot) {
    $programFilesRoot = [System.IO.Path]::GetFullPath($env:ProgramFiles)
    $resolvedInstallRoot = Assert-SafeChildPath $InstallRoot $programFilesRoot 'Program Files'
    if ($PSCmdlet.ShouldProcess($resolvedInstallRoot, '删除 RemoteOps Agent Service 程序目录')) {
        Remove-Item -LiteralPath $resolvedInstallRoot -Recurse -Force
    }
}
if ($PurgeData -and (Test-Path -LiteralPath $DataRoot)) {
    $programDataRoot = [System.IO.Path]::GetFullPath($env:ProgramData)
    $resolvedDataRoot = Assert-SafeChildPath $DataRoot $programDataRoot 'ProgramData'
    if ($PSCmdlet.ShouldProcess($resolvedDataRoot, '清理 RemoteOps Agent Service 数据目录')) {
        Remove-Item -LiteralPath $resolvedDataRoot -Recurse -Force
    }
}
Write-Output "已卸载 $serviceName；默认保留 Agent 配置、身份状态和传输目录。"

