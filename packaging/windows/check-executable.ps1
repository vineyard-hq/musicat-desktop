param(
    # The musicat.exe about to be packaged: absolute, or relative to the checkout's root.
    [Parameter(Mandatory)]
    [string]$Executable
)

$ErrorActionPreference = "Stop"
$root = (Resolve-Path (Join-Path $PSScriptRoot "../..")).Path
$path = if ([IO.Path]::IsPathRooted($Executable)) { $Executable } else { Join-Path $root $Executable }
if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
    throw "cannot find the executable $Executable"
}
$configPath = Join-Path $root "crates/identity/src/config.rs"
if (-not (Test-Path -LiteralPath $configPath -PathType Leaf)) {
    throw "cannot find crates/identity/src/config.rs in $root"
}

# Every build signs in to the official Musicat account and API, which crates/identity/src/config.rs
# holds as constants: no sign-in environment is needed to build. Read them from there and refuse an
# executable that does not carry all three, so an older binary or one from another checkout is not
# packaged. Overrides (MUSICAT_CLIENT_ID, MUSICAT_API_URL) are read at run time only.
$config = Get-Content -Raw -LiteralPath $configPath
$official = foreach ($name in "ISSUER", "CLIENT_ID", "API") {
    if ($config -notmatch "pub const $name`: &str = `"([^`"]+)`";") {
        throw "cannot read $name from crates/identity/src/config.rs"
    }
    $Matches[1]
}
$binary = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes((Resolve-Path -LiteralPath $path).Path))
foreach ($value in $official) {
    if (-not $binary.Contains($value)) {
        throw "$Executable does not carry $value from crates/identity/src/config.rs: rebuild it from this checkout"
    }
}
# The sign-in this replaced compiled a Supabase project and key into the build; one that still
# does was built from older code or with the old environment set. A secret key must never ship.
if ($binary -match 'https://[a-z0-9]+\.supabase\.co') {
    throw "$Executable has a Supabase project compiled in: rebuild it from this checkout with MUSICAT_SUPABASE_URL and MUSICAT_SUPABASE_KEY unset"
}
if ($binary -match 'sb_secret_[A-Za-z0-9_-]{8,}') {
    throw "$Executable has a secret key compiled in: rebuild it without one"
}
