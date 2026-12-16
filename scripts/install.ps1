# x-disk one-click installer for Windows (PowerShell 5.1+).
# Usage:
#   powershell -c "irm https://raw.githubusercontent.com/all3n/x-disk/main/scripts/install.ps1 | iex"
# Optional env vars (set before invoking):
#   X_DISK_VERSION     Pin a specific release tag (e.g. v0.1.0); defaults to latest release
#   X_DISK_REPO        GitHub repo slug (default: all3n/x-disk)
#   X_DISK_HOME        Install root (default: %LOCALAPPDATA%\x-disk)
#   X_DISK_BIN_DIR     Wrapper install directory (default: %LOCALAPPDATA%\x-disk\bin)
#   X_DISK_DOWNLOAD_BASE  Override release download base URL
# To upgrade: run the same command again (it installs the newest release in place).

$ErrorActionPreference = 'Stop'
try { [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12 } catch {}

$Repo = if ($env:X_DISK_REPO) { $env:X_DISK_REPO } else { 'all3n/x-disk' }
$DownloadBase = if ($env:X_DISK_DOWNLOAD_BASE) { $env:X_DISK_DOWNLOAD_BASE } else { "https://github.com/$Repo/releases/download" }
$Home_ = if ($env:X_DISK_HOME) { $env:X_DISK_HOME } else { Join-Path $env:LOCALAPPDATA 'x-disk' }
$BinDir = if ($env:X_DISK_BIN_DIR) { $env:X_DISK_BIN_DIR } else { Join-Path $Home_ 'bin' }
# Release assets are built for x86_64 only; Windows on ARM runs them through emulation.
$Target = 'windows-x86_64'

function Log([string]$Message) { Write-Host "[x-disk-install] $Message" }
function Die([string]$Message) { Write-Host "[x-disk-install] error: $Message" -ForegroundColor Red; exit 1 }

# The one-liner pipes this script into Invoke-Expression, so no helper library: plain functions only.
function FetchLatestTag {
    $Api = "https://api.github.com/repos/$Repo/releases/latest"
    try {
        $Json = Invoke-RestMethod -Uri $Api -Headers @{ Accept = 'application/vnd.github+json' } -TimeoutSec 20
    } catch { Die "failed to query latest release from $Api : $($_.Exception.Message)" }
    $Tag = $Json.tag_name
    if (-not $Tag) { Die "could not parse tag_name from $Api" }
    return $Tag
}

function Download([string]$Url, [string]$Dest, [int]$TimeoutSec) {
    try {
        Invoke-WebRequest -Uri $Url -OutFile $Dest -UseBasicParsing -TimeoutSec $TimeoutSec
    } catch { Die "failed to download $Url : $($_.Exception.Message)" }
}

$Tag = if ($env:X_DISK_VERSION) { $env:X_DISK_VERSION } else { FetchLatestTag }
$Asset = "x-disk-$Tag-$Target.tar.gz"
$BaseUrl = "$DownloadBase/$Tag"
$TmpDir = Join-Path ([IO.Path]::GetTempPath()) ("x-disk-install-" + [IO.Path]::GetRandomFileName())
New-Item -ItemType Directory -Path $TmpDir | Out-Null

try {
    $Archive = Join-Path $TmpDir $Asset
    $Sums = Join-Path $TmpDir 'SHA256SUMS.txt'
    Log "downloading $Asset ($Tag)..."
    Download "$BaseUrl/$Asset" $Archive 600
    Download "$BaseUrl/SHA256SUMS.txt" $Sums 60

    $Expected = $null
    foreach ($Line in Get-Content $Sums) {
        $Parts = $Line.Trim() -split '\s+', 2
        if ($Parts.Count -eq 2) {
            $Name = $Parts[1].TrimStart('*') -replace '^\.\/', ''
            if ($Name -eq $Asset) { $Expected = $Parts[0].ToLowerInvariant(); break }
        }
    }
    if (-not $Expected) { Die "checksum entry for $Asset not found in SHA256SUMS.txt" }

    $Actual = (Get-FileHash -Algorithm SHA256 $Archive).Hash.ToLowerInvariant()
    if ($Actual -ne $Expected) { Die "SHA-256 mismatch for ${Asset}: expected $Expected, got $Actual" }

    Log "verifying and extracting..."
    $Stage = Join-Path $TmpDir 'extract'
    New-Item -ItemType Directory -Path $Stage | Out-Null
    # Windows 10+ ships bsdtar, which understands .tar.gz.
    tar -xzf $Archive -C $Stage
    if ($LASTEXITCODE -ne 0) { Die "failed to extract $Asset" }

    $Package = Join-Path $Stage "x-disk-$Tag-$Target"
    if (-not (Test-Path (Join-Path $Package 'x-disk.exe'))) {
        $Found = Get-ChildItem $Stage -Recurse -Filter 'x-disk.exe' | Select-Object -First 1
        if (-not $Found) { Die "x-disk.exe missing in archive $Asset" }
        $Package = $Found.DirectoryName
    }

    # Versioned releases directory, like install.sh on macOS/Linux; `current` is a junction
    # into the newest one so the wrapper never needs to know the tag.
    $Releases = Join-Path $Home_ 'releases'
    $ReleaseDir = Join-Path $Releases $Tag
    New-Item -ItemType Directory -Path $Releases -Force | Out-Null
    if (Test-Path $ReleaseDir) { Remove-Item $ReleaseDir -Recurse -Force }
    Move-Item $Package $ReleaseDir
    Set-Content -Path (Join-Path $Home_ 'version') -Value $Tag -NoNewline

    $Current = Join-Path $Home_ 'current'
    if (Test-Path $Current) { (Get-Item $Current).Delete() }
    New-Item -ItemType Junction -Path $Current -Target $ReleaseDir | Out-Null

    # Wrapper that forwards to the current release and points the server at the bundled
    # web console, mirroring the shell wrapper install.sh writes.
    New-Item -ItemType Directory -Path $BinDir -Force | Out-Null
    $Wrapper = Join-Path $BinDir 'x-disk.cmd'
    $RealBin = Join-Path $Current 'x-disk.exe'
    @"
@echo off
setlocal
if not defined X_DISK_WEB_DIR if exist "$Current\web\index.html" set "X_DISK_WEB_DIR=$Current\web"
"$RealBin" %*
endlocal
"@ | Set-Content -Path $Wrapper -Encoding ASCII

    # Put the wrapper on the user PATH, once.
    $UserPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if (($UserPath -split ';') -notcontains $BinDir) {
        [Environment]::SetEnvironmentVariable('Path', (($UserPath.TrimEnd(';') + ';' + $BinDir).Trim(';')), 'User')
        Log "added $BinDir to your user PATH (new terminals pick it up)"
    }

    Log "installed x-disk $Tag ($Target)"
    Log "wrapper: $Wrapper"
    Log "home:    $Current"
    Log "try: x-disk --version"
} finally {
    Remove-Item $TmpDir -Recurse -Force -ErrorAction SilentlyContinue
}
