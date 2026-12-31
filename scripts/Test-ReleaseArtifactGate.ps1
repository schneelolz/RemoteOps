[CmdletBinding()]
param()

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$gate = Join-Path $PSScriptRoot 'Test-ReleaseArtifacts.ps1'
$fixtureRoot = Join-Path ([IO.Path]::GetTempPath()) ('remoteops-artifact-gate-' + [Guid]::NewGuid().ToString('N'))
$manifestPath = Join-Path $fixtureRoot 'manifest.json'

function New-VersionFixture {
    param([string]$Executable, [string]$Version, [string]$FileVersion = '0.2.0.0')
    # Add-Type alone omits native resources; Windows FileVersionInfo needs them.
    Add-Type -AssemblyName Microsoft.CodeAnalysis.CSharp
    $source = @"
using System.Reflection;
[assembly: AssemblyFileVersion("$FileVersion")]
[assembly: AssemblyInformationalVersion("$Version")]
public static class ArtifactFixture { }
"@
    $compilation = [Microsoft.CodeAnalysis.CSharp.CSharpCompilation]::Create('ArtifactFixture')
    $compilation = $compilation.WithOptions(
        $compilation.Options.WithOutputKind([Microsoft.CodeAnalysis.OutputKind]::DynamicallyLinkedLibrary)
    )
    $compilation = $compilation.AddSyntaxTrees([Microsoft.CodeAnalysis.CSharp.CSharpSyntaxTree]::ParseText($source))
    $compilation = $compilation.AddReferences([Microsoft.CodeAnalysis.MetadataReference]::CreateFromFile([object].Assembly.Location))
    $resources = $compilation.CreateDefaultWin32Resources($true, $false, $null, $null)
    $stream = [IO.File]::Create($Executable)
    try {
        $result = $compilation.Emit($stream, $null, $null, $resources)
        if (-not $result.Success) {
            throw ($result.Diagnostics -join "`n")
        }
    }
    finally {
        $stream.Dispose()
        $resources.Dispose()
    }
}

function Write-FixtureManifest {
    param([object[]]$Entries)
    [IO.File]::WriteAllText($manifestPath, (ConvertTo-Json -InputObject $Entries -Depth 4))
}

function Assert-GateRejects {
    param([string]$ExpectedMessage)
    try {
        & $gate -ArtifactRoot $fixtureRoot
    }
    catch {
        if ($_.Exception.Message.Contains($ExpectedMessage)) {
            Write-Host "Rejected as expected: $ExpectedMessage"
            return
        }
        throw
    }
    throw "Artifact gate unexpectedly accepted fixture: $ExpectedMessage"
}

New-Item -ItemType Directory -Path $fixtureRoot | Out-Null
try {
    # Real PE version resources allow this regression to run on Windows and Unix.
    # The preview numbers intentionally differ, matching independent components.
    $manifest = @(
        foreach ($component in @(
            @{ Package = 'remoteops-agent-native-prototype'; Version = '0.5.7'; FileVersion = '0.5.7.0' },
            @{ Package = 'remoteops-agent-gui'; Version = '0.2.0-preview.9'; FileVersion = '0.2.0.0' },
            @{ Package = 'remoteops-ssh-askpass'; Version = '0.2.0-preview.6'; FileVersion = '0.2.0.0' }
        )) {
            $executable = Join-Path $fixtureRoot ($component.Package + '.exe')
            New-VersionFixture -Executable $executable -Version $component.Version -FileVersion $component.FileVersion
            $item = Get-Item -LiteralPath $executable
            if (
                $item.VersionInfo.FileVersion -cne $component.FileVersion -or
                $item.VersionInfo.ProductVersion -cne $component.Version
            ) {
                throw "Fixture is missing expected Windows version resources: $($component.Package)"
            }
            [PSCustomObject]@{
                File = $item.Name
                Package = $component.Package
                CargoVersion = $component.Version
                FileVersion = $item.VersionInfo.FileVersion
                ProductVersion = $item.VersionInfo.ProductVersion
                Length = $item.Length
                Sha256 = (Get-FileHash -LiteralPath $executable -Algorithm SHA256).Hash.ToLowerInvariant()
            }
        }
    )
    $baseline = ConvertTo-Json -InputObject $manifest -Depth 4
    Write-FixtureManifest $manifest
    & $gate -ArtifactRoot $fixtureRoot

    $manifest[2].CargoVersion = $manifest[1].CargoVersion
    Write-FixtureManifest $manifest
    Assert-GateRejects 'Windows 文件版本与自身 Cargo 版本不匹配'

    $manifest = @($baseline | ConvertFrom-Json)
    $manifest[2].CargoVersion = ''
    Write-FixtureManifest $manifest
    Assert-GateRejects 'manifest.json 中缺少 Cargo 版本'

    foreach ($field in @('FileVersion', 'ProductVersion')) {
        $manifest = @($baseline | ConvertFrom-Json)
        $manifest[2].$field = '0.0.0'
        Write-FixtureManifest $manifest
        Assert-GateRejects 'manifest.json 中的 Windows 文件版本不匹配'
    }

    $manifest = @($baseline | ConvertFrom-Json)
    $manifest[2].Sha256 = '0' * 64
    Write-FixtureManifest $manifest
    Assert-GateRejects 'manifest.json 中的 SHA-256 不匹配'

    $manifest = @($baseline | ConvertFrom-Json)
    $manifest[2].Length += 1
    Write-FixtureManifest $manifest
    Assert-GateRejects 'manifest.json 中的文件大小不匹配'

    $manifest = @($baseline | ConvertFrom-Json)
    Write-FixtureManifest @($manifest[0], $manifest[1], $manifest[2], $manifest[2])
    Assert-GateRejects 'manifest.json 必须且只能包含一个 remoteops-ssh-askpass.exe 条目'

    Write-FixtureManifest @($manifest[0], $manifest[1])
    Assert-GateRejects 'manifest.json 必须且只能包含一个 remoteops-ssh-askpass.exe 条目'

    # 默认仅交付 Win32 原生 Agent（不含遗留 egui 也不再要求 remoteops-ssh-askpass.exe）时门禁同样通过。
    Remove-Item -LiteralPath (Join-Path $fixtureRoot 'remoteops-agent-gui.exe')
    Remove-Item -LiteralPath (Join-Path $fixtureRoot 'remoteops-ssh-askpass.exe')
    Write-FixtureManifest @($manifest[0])
    & $gate -ArtifactRoot $fixtureRoot

    # Verify macOS Desktop .app path sanitization boundaries: first-party dylibs must not
    # leak user profile paths, and third-party runtime dylibs must still reject workspace paths.
    $macosFixtureRoot = Join-Path $fixtureRoot 'macos-desktop-bundle'
    $macosBinDir = Join-Path $macosFixtureRoot 'RemoteOps Desktop.app/Contents/MacOS'
    New-Item -ItemType Directory -Path $macosBinDir -Force | Out-Null
    $thirdPartyLib = Join-Path $macosBinDir 'libcoreclr.dylib'
    $firstPartyLib = Join-Path $macosBinDir 'libremoteops_human_controller.dylib'
    $workspaceRoot = [IO.Path]::GetFullPath((Split-Path -Parent $PSScriptRoot))
    $userProfile = [Environment]::GetFolderPath('UserProfile')
    $shellExe = (Get-Process -Id $PID).Path
    $shellArgs = @('-NoProfile')
    if ([Environment]::OSVersion.Platform -eq [PlatformID]::Win32NT) {
        $shellArgs += @('-ExecutionPolicy', 'Bypass')
    }

    [IO.File]::WriteAllText($thirdPartyLib, '/Users/runner/work/1/s/src/coreclr/vm/appdomain.cpp')
    [IO.File]::WriteAllText($firstPartyLib, '@rpath/libremoteops_human_controller.dylib')
    $cleanOutput = & $shellExe @shellArgs -File $gate -ArtifactRoot $macosFixtureRoot 2>&1 | Out-String
    if ($LASTEXITCODE -ne 0) {
        throw "Artifact gate unexpectedly rejected clean macOS Desktop bundle fixture: $cleanOutput"
    }

    [IO.File]::WriteAllText($thirdPartyLib, "$workspaceRoot/leaked-path")
    $leakOutput = & $shellExe @shellArgs -File $gate -ArtifactRoot $macosFixtureRoot 2>&1 | Out-String
    if ($LASTEXITCODE -eq 0 -or -not $leakOutput.Contains('libcoreclr.dylib contains a local absolute build path')) {
        throw "Artifact gate failed to reject workspace path in third-party dylib: $leakOutput"
    }

    [IO.File]::WriteAllText($thirdPartyLib, '/Users/runner/work/1/s/src/coreclr/vm/appdomain.cpp')
    [IO.File]::WriteAllText($firstPartyLib, "$userProfile/leaked-first-party")
    $leakOutput = & $shellExe @shellArgs -File $gate -ArtifactRoot $macosFixtureRoot 2>&1 | Out-String
    if ($LASTEXITCODE -eq 0 -or -not $leakOutput.Contains('libremoteops_human_controller.dylib contains a local absolute build path')) {
        throw "Artifact gate failed to reject user profile path in first-party dylib: $leakOutput"
    }
    $global:LASTEXITCODE = 0

    Write-Host 'Release artifact gate regression checks passed.'
}
finally {
    Remove-Item -LiteralPath $fixtureRoot -Recurse -Force
}
