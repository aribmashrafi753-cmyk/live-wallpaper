param(
    [string]$Output = "live-wallpaper-1.0.0.0-x64.msix"
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$stage = Join-Path $root "msix\stage"
$exe = Join-Path $root "target\release\live-wallpaper.exe"
$video = Join-Path $root "assets\test-loop.mp4"
$manifest = Join-Path $root "msix\AppxManifest.xml"
$logoDir = Join-Path $root "msix\Assets"
$outPath = Join-Path $root $Output

if (-not (Test-Path $exe)) {
    throw "Release binary not found at $exe. Run 'cargo build --release' first."
}

$makeappx = Get-ChildItem "C:\Program Files (x86)\Windows Kits\10\bin" -Recurse -Filter "makeappx.exe" -ErrorAction SilentlyContinue |
    Where-Object { $_.FullName -match '\\x64\\' } |
    Sort-Object FullName -Descending |
    Select-Object -First 1 -ExpandProperty FullName

if (-not $makeappx) {
    throw "makeappx.exe (x64) not found in Windows Kits 10."
}

if (Test-Path $stage) {
    Remove-Item $stage -Recurse -Force
}
New-Item -ItemType Directory -Path (Join-Path $stage "Assets") -Force | Out-Null

Copy-Item $exe (Join-Path $stage "live-wallpaper.exe") -Force
Copy-Item $video (Join-Path $stage "Assets\test-loop.mp4") -Force
Copy-Item $manifest (Join-Path $stage "AppxManifest.xml") -Force
Copy-Item (Join-Path $logoDir "*.png") (Join-Path $stage "Assets") -Force

if (Test-Path $outPath) {
    Remove-Item $outPath -Force
}

& $makeappx pack /d $stage /p $outPath /o
if ($LASTEXITCODE -ne 0) {
    throw "makeappx pack failed with exit code $LASTEXITCODE"
}

Write-Host "Created MSIX: $outPath"
