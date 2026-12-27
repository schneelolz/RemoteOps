[CmdletBinding(SupportsShouldProcess = $true)]
param(
    [string[]]$ServiceNames,
    [string[]]$ReadPaths,
    [string[]]$WritePaths,
    [switch]$Revoke
)

$ErrorActionPreference = 'Stop'

$localServiceSid = '*S-1-5-19'
$serviceMinimalAce = '(A;;LCRPWP;;;LS)'
$serviceNamePattern = '^[A-Za-z0-9_.-]{1,128}$'

$hasServices = ($null -ne $ServiceNames -and $ServiceNames.Count -gt 0)
$hasReadPaths = ($null -ne $ReadPaths -and $ReadPaths.Count -gt 0)
$hasWritePaths = ($null -ne $WritePaths -and $WritePaths.Count -gt 0)

if (-not $hasServices -and -not $hasReadPaths -and -not $hasWritePaths) {
    throw '请至少指定 -ServiceNames、-ReadPaths 或 -WritePaths 之一。'
}

function Normalize-LocalPath {
    param([Parameter(Mandatory)][string]$Path)

    if ([string]::IsNullOrWhiteSpace($Path)) {
        throw '路径不能为空。'
    }
    $full = [System.IO.Path]::GetFullPath($Path.Trim())
    if ($full.StartsWith('\\')) {
        throw "不支持对 UNC 网络路径设置 LocalService 本地权限：$full"
    }
    $root = [System.IO.Path]::GetPathRoot($full)
    if ($full.Length -gt $root.Length) {
        $full = $full.TrimEnd('\', '/')
    }
    return $full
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
            throw "拒绝${Purpose}包含符号链接或重解析点的路径：$current"
        }
        $parent = Split-Path -Parent $current
        if ([string]::IsNullOrEmpty($parent) -or $parent.Equals($current, [System.StringComparison]::OrdinalIgnoreCase)) {
            break
        }
        $current = $parent
    }
}

function Test-IsDriveRoot {
    param([Parameter(Mandatory)][string]$FullPath)

    $root = [System.IO.Path]::GetPathRoot($FullPath)
    if ([string]::IsNullOrEmpty($root)) {
        return $true
    }
    return $FullPath.TrimEnd('\', '/').Equals($root.TrimEnd('\', '/'), [System.StringComparison]::OrdinalIgnoreCase)
}

function Test-IsSameOrSubPath {
    param(
        [Parameter(Mandatory)][string]$Candidate,
        [Parameter(Mandatory)][string]$BasePath
    )

    $normCandidate = $Candidate.TrimEnd('\', '/')
    $normBase = [System.IO.Path]::GetFullPath($BasePath).TrimEnd('\', '/')
    return (
        $normCandidate.Equals($normBase, [System.StringComparison]::OrdinalIgnoreCase) -or
        $normCandidate.StartsWith($normBase + '\', [System.StringComparison]::OrdinalIgnoreCase)
    )
}

function Get-SensitiveSystemSubtrees {
    $subtrees = [System.Collections.Generic.List[string]]::new()
    if (-not [string]::IsNullOrWhiteSpace($env:SystemRoot)) {
        $sysRoot = [System.IO.Path]::GetFullPath($env:SystemRoot).TrimEnd('\', '/')
        foreach ($rel in @('System32\config', 'ServiceProfiles', 'NTDS', 'Repair')) {
            $subtrees.Add((Join-Path $sysRoot $rel))
        }
    }
    if (-not [string]::IsNullOrWhiteSpace($env:ProgramData)) {
        $pd = [System.IO.Path]::GetFullPath($env:ProgramData).TrimEnd('\', '/')
        foreach ($rel in @('RemoteOps', 'Microsoft')) {
            $subtrees.Add((Join-Path $pd $rel))
        }
    }
    if (-not [string]::IsNullOrWhiteSpace($env:SystemDrive)) {
        $subtrees.Add(($env:SystemDrive.TrimEnd('\') + '\Users'))
    }
    return $subtrees
}

function Assert-SafeReadPath {
    param([Parameter(Mandatory)][string]$RawPath)

    $full = Normalize-LocalPath -Path $RawPath
    if (Test-IsDriveRoot -FullPath $full) {
        throw "拒绝将盘符或系统根目录加入 ReadPaths：$full"
    }

    $normalizedFull = $full.TrimEnd('\', '/')
    if (-not [string]::IsNullOrWhiteSpace($env:SystemRoot)) {
        $systemRoot = [System.IO.Path]::GetFullPath($env:SystemRoot).TrimEnd('\', '/')
        if ($normalizedFull.Equals($systemRoot, [System.StringComparison]::OrdinalIgnoreCase)) {
            throw "拒绝将 %SystemRoot% 根目录加入 ReadPaths：$full"
        }
    }
    foreach ($blocked in (Get-SensitiveSystemSubtrees)) {
        if (Test-IsSameOrSubPath -Candidate $normalizedFull -BasePath $blocked) {
            throw "拒绝向高危系统/用户/Agent 目录授予或撤回 ReadPaths 权限：$full"
        }
    }

    if (-not (Test-Path -LiteralPath $full)) {
        throw "ReadPaths 指定的路径不存在：$full"
    }
    Assert-NoReparsePointInPath -Path $full -Purpose '只读授权'
    return $full
}

function Assert-SafeWritePath {
    param([Parameter(Mandatory)][string]$RawPath)

    $full = Normalize-LocalPath -Path $RawPath
    if (Test-IsDriveRoot -FullPath $full) {
        throw "拒绝将盘符或系统根目录加入 WritePaths：$full"
    }

    $normalizedFull = $full.TrimEnd('\', '/')

    if (-not [string]::IsNullOrWhiteSpace($env:SystemRoot)) {
        if (Test-IsSameOrSubPath -Candidate $normalizedFull -BasePath $env:SystemRoot) {
            throw "拒绝向系统目录（%SystemRoot% 及其子目录）授予 LocalService 写权限：$full"
        }
    }

    foreach ($blocked in (Get-SensitiveSystemSubtrees)) {
        if (Test-IsSameOrSubPath -Candidate $normalizedFull -BasePath $blocked) {
            throw "拒绝向高危系统/用户/Agent 目录授予 LocalService 写权限：$full"
        }
    }

    $protectedRoots = [System.Collections.Generic.List[string]]::new()
    foreach ($candidate in @(
        $env:ProgramFiles,
        ${env:ProgramFiles(x86)},
        $env:ProgramData
    )) {
        if (-not [string]::IsNullOrWhiteSpace($candidate)) {
            $protectedRoots.Add([System.IO.Path]::GetFullPath($candidate).TrimEnd('\', '/'))
        }
    }

    foreach ($protected in $protectedRoots) {
        if ($normalizedFull.Equals($protected, [System.StringComparison]::OrdinalIgnoreCase)) {
            throw "拒绝向高危系统根目录本身授予 LocalService 写权限，请指定明确的业务子目录：$full"
        }
    }

    if (-not (Test-Path -LiteralPath $full -PathType Container)) {
        throw "WritePaths 仅允许已存在的业务子目录：$full"
    }
    Assert-NoReparsePointInPath -Path $full -Purpose '写入授权'
    return $full
}

function Update-ServiceSddlForLocalService {
    param(
        [Parameter(Mandatory)][string]$CurrentSddl,
        [Parameter(Mandatory)][bool]$RevokeAce
    )

    $trimmed = $CurrentSddl.Trim()
    $match = [regex]::Match($trimmed, '^(?<prefix>.*?D:[A-Za-z]*)(?<dacl>(?:\([^)]*\))*)(?<suffix>(?:S:.*)?)$')
    if (-not $match.Success) {
        throw "无法解析服务当前 SDDL（缺少可识别的 D: DACL 段）：$trimmed"
    }

    $prefix = $match.Groups['prefix'].Value
    $dacl = $match.Groups['dacl'].Value
    $suffix = $match.Groups['suffix'].Value

    $aceMatches = [regex]::Matches($dacl, '\([^)]*\)')
    $aces = [System.Collections.Generic.List[string]]::new()
    foreach ($aceMatch in $aceMatches) {
        $aces.Add($aceMatch.Value)
    }

    if ($RevokeAce) {
        $remaining = [System.Collections.Generic.List[string]]::new()
        $removed = $false
        foreach ($ace in $aces) {
            if ($ace.Equals($serviceMinimalAce, [System.StringComparison]::OrdinalIgnoreCase)) {
                $removed = $true
            }
            else {
                $remaining.Add($ace)
            }
        }
        return [pscustomobject]@{
            Changed = $removed
            Sddl = $prefix + ($remaining -join '') + $suffix
        }
    }

    foreach ($ace in $aces) {
        if ($ace.Equals($serviceMinimalAce, [System.StringComparison]::OrdinalIgnoreCase)) {
            return [pscustomobject]@{
                Changed = $false
                Sddl = $trimmed
            }
        }
    }

    $aces.Add($serviceMinimalAce)
    return [pscustomobject]@{
        Changed = $true
        Sddl = $prefix + ($aces -join '') + $suffix
    }
}

function Invoke-ServiceScopeUpdate {
    param(
        [Parameter(Mandatory)][string]$ServiceName,
        [Parameter(Mandatory)][bool]$RevokeAce
    )

    if ([string]::IsNullOrWhiteSpace($ServiceName) -or $ServiceName -notmatch $serviceNamePattern) {
        throw "服务名格式无效（必须匹配 $serviceNamePattern）：$ServiceName"
    }

    $sdshowOutput = & sc.exe sdshow $ServiceName 2>&1
    $sdshowCode = $LASTEXITCODE
    if ($sdshowCode -ne 0) {
        throw "读取 Windows 服务 SDDL 失败（$ServiceName，退出码 $sdshowCode）：$($sdshowOutput -join [Environment]::NewLine)"
    }

    $sddlLines = @($sdshowOutput | ForEach-Object { $_.ToString().Trim() } | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
    $currentSddl = $sddlLines | Where-Object { $_ -match 'D:' } | Select-Object -First 1
    if ([string]::IsNullOrWhiteSpace($currentSddl)) {
        throw "未能从 sc.exe sdshow 输出中提取有效 SDDL（$ServiceName）：$($sdshowOutput -join ' ')"
    }

    $plan = Update-ServiceSddlForLocalService -CurrentSddl $currentSddl -RevokeAce $RevokeAce
    if (-not $plan.Changed) {
        $statusMessage = if ($RevokeAce) { '无需撤销（未发现本脚本授予的 LS 最小权限 ACE）' } else { '已具备目标最小权限 ACE，无需重复修改' }
        Write-Output "服务 ${ServiceName}：${statusMessage}"
        return
    }

    $actionText = if ($RevokeAce) {
        "从服务 DACL 移除 LocalService 最小启停 ACE $serviceMinimalAce"
    }
    else {
        "向服务 DACL 追加 LocalService 最小启停 ACE $serviceMinimalAce（仅查询/启动/停止）"
    }

    if ($PSCmdlet.ShouldProcess("Windows Service '$ServiceName'", $actionText)) {
        $sdsetOutput = & sc.exe sdset $ServiceName $plan.Sddl 2>&1
        $sdsetCode = $LASTEXITCODE
        if ($sdsetCode -ne 0) {
            throw "更新 Windows 服务 SDDL 失败（$ServiceName，退出码 $sdsetCode）：$($sdsetOutput -join [Environment]::NewLine)"
        }
        Write-Output "服务 ${ServiceName}：已完成 $actionText"
    }
}

function New-LocalServiceAccessRule {
    param(
        [Parameter(Mandatory)][string]$FullPath,
        [Parameter(Mandatory)][ValidateSet('Read', 'Write')][string]$AccessKind
    )

    $sid = [System.Security.Principal.SecurityIdentifier]::new('S-1-5-19')
    $isDirectory = Test-Path -LiteralPath $FullPath -PathType Container
    $rights = if ($AccessKind -eq 'Read') {
        [System.Security.AccessControl.FileSystemRights]::ReadAndExecute
    }
    else {
        [System.Security.AccessControl.FileSystemRights]::Modify
    }
    $inheritance = if ($isDirectory) {
        [System.Security.AccessControl.InheritanceFlags]::ContainerInherit -bor [System.Security.AccessControl.InheritanceFlags]::ObjectInherit
    }
    else {
        [System.Security.AccessControl.InheritanceFlags]::None
    }
    return [System.Security.AccessControl.FileSystemAccessRule]::new(
        $sid,
        $rights,
        $inheritance,
        [System.Security.AccessControl.PropagationFlags]::None,
        [System.Security.AccessControl.AccessControlType]::Allow
    )
}

function Test-HasExactLocalServiceRule {
    param(
        [Parameter(Mandatory)]$Acl,
        [Parameter(Mandatory)][System.Security.AccessControl.FileSystemAccessRule]$Rule
    )

    foreach ($existing in $Acl.GetAccessRules($true, $false, [System.Security.Principal.SecurityIdentifier])) {
        if (
            $existing.IdentityReference.Value -eq $Rule.IdentityReference.Value -and
            $existing.AccessControlType -eq $Rule.AccessControlType -and
            $existing.FileSystemRights -eq $Rule.FileSystemRights -and
            $existing.InheritanceFlags -eq $Rule.InheritanceFlags -and
            $existing.PropagationFlags -eq $Rule.PropagationFlags
        ) {
            return $true
        }
    }
    return $false
}

function Get-DaclOnly {
    param([Parameter(Mandatory)][string]$FullPath)

    if (Test-Path -LiteralPath $FullPath -PathType Container) {
        return [System.Security.AccessControl.DirectorySecurity]::new(
            $FullPath,
            [System.Security.AccessControl.AccessControlSections]::Access
        )
    }
    return [System.Security.AccessControl.FileSecurity]::new(
        $FullPath,
        [System.Security.AccessControl.AccessControlSections]::Access
    )
}

function Set-DaclOnly {
    param(
        [Parameter(Mandatory)][string]$FullPath,
        [Parameter(Mandatory)][System.Security.AccessControl.FileSystemSecurity]$Acl
    )

    $isDir = Test-Path -LiteralPath $FullPath -PathType Container
    if ($null -ne ([System.Type]::GetType('System.IO.FileSystemAclExtensions, System.IO.FileSystem.AccessControl'))) {
        if ($isDir) {
            [System.IO.FileSystemAclExtensions]::SetAccessControl([System.IO.DirectoryInfo]::new($FullPath), $Acl)
        }
        else {
            [System.IO.FileSystemAclExtensions]::SetAccessControl([System.IO.FileInfo]::new($FullPath), $Acl)
        }
        return
    }
    if ($isDir) {
        [System.IO.Directory]::SetAccessControl($FullPath, $Acl)
    }
    else {
        [System.IO.File]::SetAccessControl($FullPath, $Acl)
    }
}

function Invoke-PathScopeUpdate {
    param(
        [Parameter(Mandatory)][string]$FullPath,
        [Parameter(Mandatory)][ValidateSet('Read', 'Write')][string]$AccessKind,
        [Parameter(Mandatory)][bool]$RevokeAcl
    )

    $acl = Get-DaclOnly -FullPath $FullPath
    if (-not $acl.AreAccessRulesCanonical) {
        throw "路径 ${FullPath} 的 NTFS DACL 不是规范顺序（non-canonical），出于安全原因拒绝自动改写；请先通过 Windows 安全属性或 icacls /verify 修复后再重试。"
    }
    $rule = New-LocalServiceAccessRule -FullPath $FullPath -AccessKind $AccessKind
    $exists = Test-HasExactLocalServiceRule -Acl $acl -Rule $rule
    $rightsLabel = if ($AccessKind -eq 'Read') { '只读（ReadAndExecute）' } else { '业务目录读写（Modify）' }

    if ($RevokeAcl) {
        if (-not $exists) {
            Write-Output "路径 ${FullPath}：无需撤销（未发现本脚本授予的 LocalService ${rightsLabel} 精确 ACE）"
            return
        }
        $actionText = "精确移除本脚本授予的 NT AUTHORITY\LocalService（S-1-5-19）${rightsLabel} ACE（保留原有系统 ACL）"
        if ($PSCmdlet.ShouldProcess($FullPath, $actionText)) {
            $acl.RemoveAccessRuleSpecific($rule)
            Set-DaclOnly -FullPath $FullPath -Acl $acl
            Write-Output "路径 ${FullPath}：已完成 $actionText"
        }
        return
    }

    if ($exists) {
        Write-Output "路径 ${FullPath}：已具备目标 LocalService ${rightsLabel} 精确 ACE，无需重复修改"
        return
    }
    $actionText = "授予 NT AUTHORITY\LocalService（S-1-5-19）${rightsLabel}权限"
    if ($PSCmdlet.ShouldProcess($FullPath, $actionText)) {
        $acl.AddAccessRule($rule)
        Set-DaclOnly -FullPath $FullPath -Acl $acl
        Write-Output "路径 ${FullPath}：已完成 $actionText"
    }
}

# 先完成全部输入与安全边界校验，任何一项不合规即在修改前中止。
$validatedServices = [System.Collections.Generic.List[string]]::new()
if ($hasServices) {
    foreach ($svc in $ServiceNames) {
        if ([string]::IsNullOrWhiteSpace($svc) -or $svc -notmatch $serviceNamePattern) {
            throw "服务名格式无效（必须匹配 $serviceNamePattern）：$svc"
        }
        $validatedServices.Add($svc)
    }
}

$validatedReadPaths = [System.Collections.Generic.List[string]]::new()
if ($hasReadPaths) {
    foreach ($path in $ReadPaths) {
        $validatedReadPaths.Add((Assert-SafeReadPath -RawPath $path))
    }
}

$validatedWritePaths = [System.Collections.Generic.List[string]]::new()
if ($hasWritePaths) {
    foreach ($path in $WritePaths) {
        $validatedWritePaths.Add((Assert-SafeWritePath -RawPath $path))
    }
}

foreach ($svc in $validatedServices) {
    Invoke-ServiceScopeUpdate -ServiceName $svc -RevokeAce $Revoke.IsPresent
}

foreach ($path in $validatedReadPaths) {
    Invoke-PathScopeUpdate -FullPath $path -AccessKind 'Read' -RevokeAcl $Revoke.IsPresent
}

foreach ($path in $validatedWritePaths) {
    Invoke-PathScopeUpdate -FullPath $path -AccessKind 'Write' -RevokeAcl $Revoke.IsPresent
}
