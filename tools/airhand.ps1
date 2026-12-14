param([string]$Manifest, [string]$OutputPath)

$ErrorActionPreference = "Stop"
$tree = Split-Path -Parent (Resolve-Path -LiteralPath $Manifest).Path
if (-not (Test-Path -LiteralPath "$tree/client/src-tauri/Cargo.toml")) {
    throw "Missing Airhand manifest in $tree"
}

# Junctions work without Developer Mode or administrator privileges.
$link = Join-Path $PWD ".anvix/airhand"
$current = Get-Item -LiteralPath $link -Force -ErrorAction SilentlyContinue
if ($current) {
    if ($current.LinkType -ne "Junction") {
        throw "Refusing to replace a non-junction at $link"
    }
    if ($current.Target -notcontains $tree) {
        [System.IO.Directory]::Delete($link)
        $current = $null
    }
}
if (-not $current) {
    New-Item -ItemType Junction -Path $link -Target $tree | Out-Null
}
[System.IO.File]::WriteAllText($OutputPath, $tree)
