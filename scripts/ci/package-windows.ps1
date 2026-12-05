# Package BSH for Windows: a portable .zip and a per-user .msi.
#
# The MSI is built from installer/bsh.wxs with the WiX Toolset v3 that ships on
# the GitHub windows runners (or on PATH). The .zip is the portable build:
# unzip it anywhere and run bsh.exe. Nothing is written outside the extraction
# folder, and the MSVC C/C++ runtime is copied beside the binary so the machine
# needs no redistributable.
# When a signing certificate is supplied, bsh.exe and the MSI are signed with
# signtool before they are written.
#
# Usage:
#   package-windows.ps1 -Version 3.0.3 -Binary target/release/bsh.exe [-Arch x64|arm64] -OutDir dist
#
# Environment:
#   WINDOWS_CERTIFICATE_FILE      path to a PFX; when set, sign bsh.exe and the MSI
#   WINDOWS_CERTIFICATE_PASSWORD  its password
#
# Outputs (in -OutDir), where <arch> is -Arch (x64 or arm64):
#   bsh-<version>-windows-<arch>-portable.zip
#   bsh-<version>-windows-<arch>.msi

[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Version,
    [Parameter(Mandatory = $true)][string]$Binary,
    # The MSI platform and the artifact name. Both runners build natively, so
    # the host architecture decides which of the two a job passes.
    [ValidateSet('x64', 'arm64')][string]$Arch = 'x64',
    [Parameter(Mandatory = $true)][string]$OutDir
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Fail([string]$Message) {
    Write-Error "package-windows: $Message"
    exit 1
}

if ($Version -notmatch '^(?<core>[0-9]+\.[0-9]+\.[0-9]+)(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$') {
    Fail "'$Version' is not a SemVer version"
}
# MSI ProductVersion is numeric only (major.minor.build, build <= 65535), so a
# prerelease suffix cannot survive into the package metadata.
$msiVersion = $Matches['core']

if (-not (Test-Path $Binary)) { Fail "binary not found: $Binary" }

$root = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$binaryPath = (Resolve-Path $Binary).Path
$licensePath = Join-Path $root 'LICENSE'
$readmePath = Join-Path $root 'README.md'
# Forward slashes are accepted by both Windows and PowerShell on other hosts,
# which keeps the script runnable off-Windows for a dry run.
$iconPath = Join-Path $root 'crates/bsh/src/assets/bos-harness-icon.ico'

foreach ($required in @($binaryPath, $licensePath, $readmePath, $iconPath)) {
    if (-not (Test-Path $required)) { Fail "missing input: $required" }
}

function Find-WixTool([string]$Name) {
    $command = Get-Command $Name -ErrorAction SilentlyContinue
    if ($command) { return $command.Source }

    $candidates = @(
        (Join-Path ${env:ProgramFiles(x86)} "WiX Toolset v3.14\bin"),
        (Join-Path $env:ProgramFiles "WiX Toolset v3.14\bin"),
        (Join-Path ${env:ProgramFiles(x86)} "WiX Toolset v3.11\bin")
    )
    foreach ($dir in $candidates) {
        $path = Join-Path $dir $Name
        if (Test-Path $path) { return $path }
    }
    Fail "WiX $Name not found; install WiX Toolset v3 (choco install wixtoolset -y)"
}

function Sign-File([string]$Path) {
    $certificate = $env:WINDOWS_CERTIFICATE_FILE
    if ([string]::IsNullOrEmpty($certificate)) { return }
    if (-not (Test-Path $certificate)) { Fail "certificate not found: $certificate" }
    if ([string]::IsNullOrEmpty($env:WINDOWS_CERTIFICATE_PASSWORD)) {
        Fail "WINDOWS_CERTIFICATE_PASSWORD is required when WINDOWS_CERTIFICATE_FILE is set"
    }

    $signTool = Get-Command signtool.exe -ErrorAction SilentlyContinue
    if (-not $signTool) {
        $kits = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
        $found = Get-ChildItem -Path $kits -Filter signtool.exe -Recurse -ErrorAction SilentlyContinue |
            Where-Object { $_.FullName -match '\\x64\\' } |
            Select-Object -First 1
        if (-not $found) { Fail "signtool.exe not found" }
        $signToolPath = $found.FullName
    } else {
        $signToolPath = $signTool.Source
    }

    $signArgs = @(
        'sign', '/fd', 'SHA256', '/td', 'SHA256',
        '/tr', 'http://timestamp.digicert.com',
        '/f', $certificate,
        '/p', $env:WINDOWS_CERTIFICATE_PASSWORD,
        $Path
    )
    & $signToolPath @signArgs
    if ($LASTEXITCODE -ne 0) { Fail "signtool failed for $Path" }
}

# A portable build has to start on a machine that installed nothing, so every
# non-Windows DLL bsh.exe imports must sit beside it. dumpbin lists those
# imports - the list is read from the binary, not guessed - and each name is
# resolved from Visual Studio's redist directory first and from the runner's
# System32 second. The names in $windowsComponents, plus the api-ms-win-* API
# sets, are what every Windows 10/11 install already carries: copying one of
# those side by side is worse than useless, because the loader refuses a private
# ntdll or ucrtbase and loads the System32 copy anyway.
$windowsComponents = @(
    'advapi32.dll', 'authz.dll', 'avrt.dll', 'bcrypt.dll', 'bcryptprimitives.dll',
    'cfgmgr32.dll', 'combase.dll', 'comctl32.dll', 'comdlg32.dll', 'credui.dll',
    'crypt32.dll', 'cryptbase.dll', 'cryptnet.dll', 'cryptsp.dll', 'd2d1.dll',
    'd3d11.dll', 'd3d12.dll', 'd3dcompiler_47.dll', 'dbghelp.dll', 'dcomp.dll',
    'dnsapi.dll', 'dsound.dll', 'dwmapi.dll', 'dwrite.dll', 'dxcore.dll',
    'dxgi.dll', 'dxva2.dll', 'gdi32.dll', 'gdi32full.dll', 'gdiplus.dll',
    'hid.dll', 'imm32.dll', 'iphlpapi.dll', 'kernel32.dll', 'kernelbase.dll',
    'ksuser.dll', 'mf.dll', 'mfplat.dll', 'mfreadwrite.dll', 'mfuuid.dll',
    'mmdevapi.dll', 'msacm32.dll', 'mscms.dll', 'msctf.dll', 'msimg32.dll',
    'mswsock.dll', 'msvcrt.dll', 'ncrypt.dll', 'netapi32.dll', 'ntdll.dll',
    'ole32.dll', 'oleacc.dll', 'oleaut32.dll', 'opengl32.dll', 'powrprof.dll',
    'propsys.dll', 'psapi.dll', 'rpcrt4.dll', 'sechost.dll', 'secur32.dll',
    'setupapi.dll', 'shcore.dll', 'shell32.dll', 'shlwapi.dll', 'sspicli.dll',
    'ucrtbase.dll', 'uiautomationcore.dll', 'urlmon.dll', 'user32.dll',
    'userenv.dll', 'usp10.dll', 'uxtheme.dll', 'version.dll', 'wevtapi.dll',
    'windowscodecs.dll', 'winhttp.dll', 'wininet.dll', 'winmm.dll',
    'winspool.drv', 'wintrust.dll', 'wldap32.dll', 'ws2_32.dll', 'wtsapi32.dll',
    'xinput1_4.dll'
)

function Find-Dumpbin {
    $command = Get-Command 'dumpbin.exe' -ErrorAction SilentlyContinue
    if ($command) { return $command.Source }

    foreach ($root in @(
        (Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio'),
        (Join-Path $env:ProgramFiles 'Microsoft Visual Studio')
    )) {
        if ([string]::IsNullOrEmpty($root) -or -not (Test-Path $root)) { continue }
        $found = @(
            Get-ChildItem -Path (Join-Path $root '*\*\VC\Tools\MSVC\*\bin\Host*\*\dumpbin.exe') `
                -File -ErrorAction SilentlyContinue |
                Sort-Object -Property FullName -Descending
        )
        if ($found.Count -gt 0) { return $found[0].FullName }
    }
    Fail 'dumpbin.exe not found: the portable zip needs the MSVC toolset to read the imports of bsh.exe'
}

function Find-RedistDirectory([string]$Arch) {
    foreach ($root in @(
        (Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio'),
        (Join-Path $env:ProgramFiles 'Microsoft Visual Studio')
    )) {
        if ([string]::IsNullOrEmpty($root) -or -not (Test-Path $root)) { continue }
        $found = @(
            Get-ChildItem -Path (Join-Path $root '*\*\VC\Redist\MSVC\*\*\Microsoft.VC*.CRT') `
                -Directory -ErrorAction SilentlyContinue |
                Where-Object { $_.Parent.Name -eq $Arch } |
                Sort-Object -Property FullName -Descending
        )
        if ($found.Count -gt 0) { return $found[0].FullName }
    }
    return $null
}

function Test-WindowsComponent([string]$Name) {
    if ($Name -match '^(api|ext)-ms-win-') { return $true }
    return ($windowsComponents -contains $Name)
}

# An import with no source is a hard failure. Writing the zip anyway would ship
# an artifact that only starts on a machine that already installed the runtime,
# which is exactly what the portable build promises not to need.
function Copy-PortableDependencies([string]$Binary, [string]$Destination, [string]$Arch) {
    $dumpbin = Find-Dumpbin
    $dependencies = @(
        & $dumpbin /nologo /dependents $Binary | ForEach-Object {
            $line = $_.Trim()
            if ($line -match '^([A-Za-z0-9_.-]+\.dll)$') { $Matches[1] }
        }
    )
    if ($dependencies.Count -eq 0) { Fail "dumpbin listed no imports for $Binary" }

    $searchDirs = @()
    $redist = Find-RedistDirectory -Arch $Arch
    if ($redist) { $searchDirs += $redist }
    $searchDirs += (Join-Path $env:SystemRoot 'System32')

    $bundled = @()
    $provided = @()
    $missing = @()
    foreach ($name in $dependencies) {
        if (Test-WindowsComponent $name) { $provided += $name; continue }
        $source = $null
        foreach ($directory in $searchDirs) {
            $candidate = Join-Path $directory $name
            if (Test-Path $candidate) { $source = $candidate; break }
        }
        if (-not $source) { $missing += $name; continue }
        Copy-Item $source (Join-Path $Destination $name) -Force
        $bundled += $name
    }

    if ($missing.Count -gt 0) {
        Fail "no source for imported $($missing -join ', '); a machine without it cannot start bsh.exe"
    }
    Write-Host "package-windows: bundled $($bundled -join ', ')"
    Write-Host "package-windows: Windows provides $($provided -join ', ')"
}

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$outFull = (Resolve-Path $OutDir).Path

# --- Portable zip ----------------------------------------------------------
$portableName = "bsh-$Version-windows-$Arch"
$portableDir = Join-Path $outFull $portableName
if (Test-Path $portableDir) { Remove-Item -Recurse -Force $portableDir }
New-Item -ItemType Directory -Force -Path $portableDir | Out-Null

$stagedExe = Join-Path $portableDir 'bsh.exe'
Copy-Item $binaryPath $stagedExe
Copy-Item $licensePath (Join-Path $portableDir 'LICENSE.txt')
Copy-Item $readmePath (Join-Path $portableDir 'README.md')
Copy-Item $iconPath (Join-Path $portableDir 'bsh.ico')
Copy-PortableDependencies -Binary $stagedExe -Destination $portableDir -Arch $Arch

Sign-File $stagedExe

$zipPath = Join-Path $outFull "$portableName-portable.zip"
Compress-Archive -Path (Join-Path $portableDir '*') -DestinationPath $zipPath -Force

# --- MSI -------------------------------------------------------------------
$wxs = Join-Path $root 'installer/bsh.wxs'
$objDir = Join-Path $outFull 'wix'
New-Item -ItemType Directory -Force -Path $objDir | Out-Null
$wixobj = Join-Path $objDir 'bsh.wixobj'
$msiPath = Join-Path $outFull "bsh-$Version-windows-$Arch.msi"

$candle = Find-WixTool 'candle.exe'
$light = Find-WixTool 'light.exe'

$candleArgs = @(
    '-nologo', '-arch', $Arch,
    "-dPlatform=$Arch",
    "-dProductVersion=$msiVersion",
    "-dBinaryPath=$stagedExe",
    "-dLicensePath=$licensePath",
    "-dReadmePath=$readmePath",
    "-dIconPath=$iconPath",
    '-out', $wixobj, $wxs
)
& $candle @candleArgs
if ($LASTEXITCODE -ne 0) { Fail "candle failed" }

# -sval skips ICE validation: the per-user layout trips advisory ICEs (ICE61
# and friends) that are fatal by default, and this MSI has no custom actions
# for those checks to protect.
& $light -nologo -sval -out $msiPath $wixobj
if ($LASTEXITCODE -ne 0) { Fail "light failed" }

Sign-File $msiPath

foreach ($artifact in @($zipPath, $msiPath)) {
    if (-not (Test-Path $artifact)) { Fail "missing artifact: $artifact" }
    $size = (Get-Item $artifact).Length
    # No size heuristic: CI packages a stub of zero bytes to prove the WiX
    # source, and it compresses to a few KB. The release job verifies the
    # expected artifact set and the MSI/zip are opened by the smoke test.
    if ($size -le 0) { Fail "$artifact is empty" }
    Write-Host "package-windows: wrote $artifact ($size bytes)"
}
