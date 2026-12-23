param(
    [string]$Version = "0.0.0",
    [string]$Executable = "target/release/musicat.exe",
    [string]$Output = "dist",
    [string]$Setup = "Musicat-Setup",
    [string]$Arch = "x64compatible",
    # The commit the executable was built from. Left out, it is the checkout's HEAD.
    [string]$Commit = ""
)

$ErrorActionPreference = "Stop"
$root = Resolve-Path (Join-Path $PSScriptRoot "../..")
$source = Resolve-Path (Join-Path $root $Executable)
$outputPath = Join-Path $root $Output

& (Join-Path $PSScriptRoot "check-executable.ps1") -Executable $source.Path

New-Item -ItemType Directory -Force $outputPath | Out-Null

$iscc = @(
    (Join-Path ${env:ProgramFiles(x86)} "Inno Setup 6/ISCC.exe")
    (Join-Path $env:LOCALAPPDATA "Programs/Inno Setup 6/ISCC.exe")
) | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $iscc) {
    throw "Inno Setup 6 is not installed"
}

# The licences are staged by the script every other package uses, which is a bash script.
$bash = @(
    (Join-Path $env:ProgramFiles "Git/bin/bash.exe")
    (Join-Path $env:LOCALAPPDATA "Programs/Git/bin/bash.exe")
) | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $bash) {
    throw "Git for Windows is not installed, its bash stages the licences"
}
Push-Location $root
try {
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue target/licenses
    & $bash scripts/install-licenses.sh target/licenses
    if ($LASTEXITCODE -ne 0) {
        throw "install-licenses.sh failed with exit code $LASTEXITCODE"
    }
} finally {
    Pop-Location
}

$env:MUSICAT_VERSION = $Version.TrimStart("v")
$env:MUSICAT_LICENSES = (Resolve-Path (Join-Path $root "target/licenses")).Path
$env:MUSICAT_EXE = $source.Path
$env:MUSICAT_DIST = (Resolve-Path $outputPath).Path
# CI sets these per target; a local build gets the x64 installer.
if (-not $env:MUSICAT_SETUP) { $env:MUSICAT_SETUP = $Setup }
if (-not $env:MUSICAT_ARCH) { $env:MUSICAT_ARCH = $Arch }

# A local build names its commit in musicat-build.json, so Settings shows which build is
# installed even though every build carries the same version. CI writes its own metadata.
if (-not $env:MUSICAT_BUILD_METADATA) {
    if (-not $Commit) {
        $Commit = (git -C $root rev-parse HEAD).Trim()
        if ($LASTEXITCODE -ne 0) { throw "cannot read the commit of $root" }
        if (git -C $root status --porcelain) {
            Write-Warning "the checkout has uncommitted changes; the installer names $Commit anyway"
        }
    }
    $metadata = Join-Path $env:MUSICAT_DIST "musicat-build.json"
    [ordered]@{ version = $env:MUSICAT_VERSION; channel = "stable"; commit = $Commit } |
        ConvertTo-Json -Compress |
        Set-Content -Path $metadata -Encoding utf8NoBOM -NoNewline
    $env:MUSICAT_BUILD_METADATA = $metadata
}

& $iscc (Join-Path $PSScriptRoot "musicat.iss")
if ($LASTEXITCODE -ne 0) {
    throw "Inno Setup failed with exit code $LASTEXITCODE"
}
