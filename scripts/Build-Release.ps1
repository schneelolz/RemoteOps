[CmdletBinding()]
param(
    [string]$OutputRoot,
    [switch]$SkipLinux,
    [switch]$CleanLegacyArtifacts,
    [string]$PlinkSourcePath,
    [switch]$IncludeNativePreview,
    [switch]$IncludeLegacyEgui
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if ($CleanLegacyArtifacts) {
    throw '为保留旧版，本发布流程不再自动清理旧交付；请使用新的 -OutputRoot 路径。'
}

$workspaceRoot = Split-Path -Parent $PSScriptRoot
$artifactsRoot = Join-Path $workspaceRoot 'artifacts'

function Assert-NewReleaseDirectory {
    param([Parameter(Mandatory)][string]$Path)
    if (Test-Path -LiteralPath $Path) {
        $item = Get-Item -LiteralPath $Path -Force
        if (-not $item.PSIsContainer -or
            ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
            @(Get-ChildItem -LiteralPath $Path -Force).Count -gt 0) {
            throw '发布目录已存在且非空、不是目录或为链接；保留旧交付，请使用新的 -OutputRoot 路径。'
        }
    }
    for ($ancestor = Split-Path -Parent $Path; -not [string]::IsNullOrEmpty($ancestor); $ancestor = Split-Path -Parent $ancestor) {
        if ((Test-Path -LiteralPath $ancestor) -and
            ((Get-Item -LiteralPath $ancestor -Force).Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw '发布目录父路径含重解析点，请使用新的普通目录。'
        }
    }
}

# 显式路径先做只读保护检查，不启动构建，也不删除任何已有文件。
if (-not [string]::IsNullOrWhiteSpace($OutputRoot)) {
    $requestedOutput = [IO.Path]::GetFullPath($OutputRoot)
    Assert-NewReleaseDirectory -Path $requestedOutput
    if (-not $requestedOutput.StartsWith(
            [IO.Path]::GetFullPath($artifactsRoot) + [IO.Path]::DirectorySeparatorChar,
            [StringComparison]::OrdinalIgnoreCase
        )) {
        throw '统一发布目录必须位于 artifacts 下。'
    }
}

Push-Location $workspaceRoot
try {
    $packageId = (& cargo pkgid --locked -p remoteops-agent 2>&1 | Out-String).Trim()
    if ($LASTEXITCODE -ne 0) {
        throw '读取 remoteops-agent 版本失败。'
    }
}
finally {
    Pop-Location
}

$versionMatch = [regex]::Match(
    $packageId,
    '#(?:[^@#]+@)?(?<version>[^#\s]+)$'
)
if (-not $versionMatch.Success) {
    throw '无法确定 RemoteOps 正式发布版本。'
}
$releaseVersion = $versionMatch.Groups['version'].Value

if ([string]::IsNullOrWhiteSpace($OutputRoot)) {
    $OutputRoot = Join-Path $artifactsRoot "release\$releaseVersion"
}
$resolvedArtifactsRoot = [IO.Path]::GetFullPath($artifactsRoot)
$resolvedReleaseRoot = [IO.Path]::GetFullPath($OutputRoot)
if (-not $resolvedReleaseRoot.StartsWith(
        $resolvedArtifactsRoot + [IO.Path]::DirectorySeparatorChar,
        [StringComparison]::OrdinalIgnoreCase
    )) {
    throw '统一发布目录必须位于 artifacts 下。'
}

Assert-NewReleaseDirectory -Path $resolvedReleaseRoot

if ([string]::IsNullOrWhiteSpace($PlinkSourcePath)) {
    if (-not [string]::IsNullOrWhiteSpace($env:REMOTEOPS_PLINK_PATH)) {
        $PlinkSourcePath = $env:REMOTEOPS_PLINK_PATH
    }
    else {
        $plinkCommand = Get-Command 'plink.exe' -ErrorAction SilentlyContinue
        if ($null -ne $plinkCommand) {
            $PlinkSourcePath = $plinkCommand.Source
        }
    }
}
if ([string]::IsNullOrWhiteSpace($PlinkSourcePath)) {
    throw '未指定 -PlinkSourcePath，且未在环境变量 REMOTEOPS_PLINK_PATH 或 PATH 中找到 plink.exe；请显式指定已核验的官方 x64 Plink 0.83 路径。'
}

$windowsOutput = Join-Path $resolvedReleaseRoot 'windows-x64'
$linuxOutput = Join-Path $resolvedReleaseRoot 'linux-x64'
$mcpOutput = Join-Path $resolvedReleaseRoot 'mcp'
New-Item -ItemType Directory -Force -Path $resolvedReleaseRoot | Out-Null

& (Join-Path $PSScriptRoot 'Build-Windows.ps1') `
    -OutputDirectory $windowsOutput `
    -PlinkSourcePath $PlinkSourcePath `
    -IncludeNativePreview:$IncludeNativePreview `
    -IncludeLegacyEgui:$IncludeLegacyEgui
if ($LASTEXITCODE -ne 0) {
    throw 'Windows 发布构建失败。'
}

& (Join-Path $PSScriptRoot 'Build-WindowsMcpPackage.ps1') `
    -OutputRoot $mcpOutput `
    -ArtifactDirectory $windowsOutput `
    -BuildProfile release `
    -ReuseExistingArtifacts
if ($LASTEXITCODE -ne 0) {
    throw 'MCP 安装包构建失败。'
}

if (-not $SkipLinux) {
    & (Join-Path $PSScriptRoot 'Build-LinuxRelay.ps1') `
        -OutputDirectory $linuxOutput
    if ($LASTEXITCODE -ne 0) {
        throw 'Linux Relay 发布构建失败。'
    }
}

$readme = @'
# RemoteOps {0} 发布产物

- `windows-x64`：Windows Agent、Controller、MCP、Service、GUI 与测试工具。
- `linux-x64`：Linux x64 Relay 和构建清单。
- `mcp`：本机生成的 Codex MCP Windows x64 安装 ZIP；Apple Silicon macOS MCP 由 GitHub macOS runner 生成。
- `SHA256SUMS.txt`：本目录全部发布文件的 SHA-256。

`target` 是 Cargo 构建缓存，不属于发布产物。Token、证书私钥、控制码、状态文件和审计日志不得进入本目录。
'@
$readme = $readme -f $releaseVersion
[IO.File]::WriteAllText(
    (Join-Path $resolvedReleaseRoot 'README.md'),
    $readme.Trim() + "`r`n",
    [Text.UTF8Encoding]::new($false)
)

& (Join-Path $PSScriptRoot 'Test-ReleaseArtifacts.ps1') `
    -ArtifactRoot $resolvedReleaseRoot
if ($LASTEXITCODE -ne 0) {
    throw '发布产物路径脱敏检查失败。'
}

$checksumLines = Get-ChildItem -LiteralPath $resolvedReleaseRoot -Recurse -File |
    Where-Object Name -NE 'SHA256SUMS.txt' |
    Sort-Object FullName |
    ForEach-Object {
        $relativePath = $_.FullName.Substring($resolvedReleaseRoot.Length)
        $relativePath = $relativePath.TrimStart([char[]]@('\', '/')).Replace('\', '/')
        $hash = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
        "$hash  $relativePath"
    }
[IO.File]::WriteAllLines(
    (Join-Path $resolvedReleaseRoot 'SHA256SUMS.txt'),
    $checksumLines,
    [Text.UTF8Encoding]::new($false)
)

Write-Host "统一发布目录：$resolvedReleaseRoot"
Write-Host "正式版本：$releaseVersion"
Write-Host "SHA256 清单：$(Join-Path $resolvedReleaseRoot 'SHA256SUMS.txt')"

