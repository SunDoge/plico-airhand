param([string]$Target = "x86_64-pc-windows-msvc")

$ErrorActionPreference = "Stop"
Push-Location (Join-Path $PSScriptRoot "..\..")
try {
    mise exec -- python packaging/package.py --target $Target --out-dir dist/windows
    if ($LASTEXITCODE -ne 0) { throw "Anvix packaging failed" }
} finally {
    Pop-Location
}
