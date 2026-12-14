param(
    [string]$Version = "",
    [string]$Target = "x86_64-pc-windows-msvc"
)

$ErrorActionPreference = "Stop"
$repo = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
$output = Join-Path $repo "dist\windows"
$binary = Join-Path $repo "target\$Target\release\plico-airhand.exe"
$script = Join-Path $PSScriptRoot "Airhand.nsi"

if ([string]::IsNullOrWhiteSpace($Version)) {
    $manifest = Join-Path $repo "Cargo.toml"
    $metadata = cargo metadata --manifest-path $manifest --no-deps --format-version 1 | ConvertFrom-Json
    $package = $metadata.packages | Where-Object { $_.name -eq "plico-airhand" } | Select-Object -First 1
    if (-not $package) {
        throw "Couldn't read the plico-airhand version from Cargo.toml"
    }
    $Version = $package.version
}

Push-Location $repo
try {
    mise exec -- anvix build --release --cargo-native --target $Target :plico-airhand
    if ($LASTEXITCODE -ne 0) {
        throw "Airhand dependency preparation or Cargo build failed"
    }
} finally {
    Pop-Location
}

if (-not (Test-Path $binary)) {
    throw "Windows binary was not produced at $binary"
}

$makensis = Get-Command makensis.exe -ErrorAction SilentlyContinue
if (-not $makensis) {
    $makensis = Get-Command makensis -ErrorAction SilentlyContinue
}
if (-not $makensis) {
    throw "NSIS is required. Install NSIS and make makensis available in PATH."
}

New-Item -ItemType Directory -Force -Path $output | Out-Null
Push-Location $PSScriptRoot
try {
    & $makensis.Source "/DVERSION=$Version" "/DAIRHAND_EXE=$binary" "/DOUTPUT_DIR=$output" $script
    if ($LASTEXITCODE -ne 0) {
        throw "makensis failed with exit code $LASTEXITCODE"
    }
} finally {
    Pop-Location
}

Write-Host "Created $(Join-Path $output "Airhand-$Version-x64-setup.exe")"
