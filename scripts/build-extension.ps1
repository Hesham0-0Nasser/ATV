# Build the release zip of the ATV live browser extension into dist\:
#   ATV-live-extension_<version>.zip
# One folder to load unpacked in Chrome: the extension, its WebAssembly
# decoder (atv.wasm), and the helper Chrome starts for videos locked for you
# (atv.exe, the command-line tool) with register-host.ps1 next to it.
#
# Needs: Rust with the WebAssembly target (rustup target add wasm32-unknown-unknown).
# Run from anywhere:  powershell -ExecutionPolicy Bypass -File scripts\build-extension.ps1
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$manifest = Get-Content "extension\live\manifest.json" -Raw | ConvertFrom-Json
$version = $manifest.version
Write-Host "Building the ATV live extension $version"

cargo build --release -p atv-wasm --target wasm32-unknown-unknown
if ($LASTEXITCODE -ne 0) { throw "building atv.wasm failed" }
cargo build --release -p atv-cli
if ($LASTEXITCODE -ne 0) { throw "building the command-line tool failed" }

$dist = Join-Path $root "dist"
$name = "ATV-live-extension_$version"
$stage = Join-Path $dist $name
Remove-Item -Recurse -Force $stage -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $stage | Out-Null

# The extension's own files; test.html is a development harness and stays out.
$files = "manifest.json", "background.js", "keys.js", "player.html", "player.js",
    "popup.html", "popup.js", "reader.js", "shim.js", "worker.js", "register-host.ps1"
foreach ($file in $files) { Copy-Item (Join-Path "extension\live" $file) $stage }
Copy-Item "target\wasm32-unknown-unknown\release\atv_wasm.wasm" (Join-Path $stage "atv.wasm")
Copy-Item "target\release\atv.exe" $stage
Copy-Item "LICENSE" (Join-Path $stage "LICENSE.txt")
@"
ATV live $version, browser extension for Chrome on Windows (preview)

1. Keep this folder where it is. In Chrome open chrome://extensions, turn on
   Developer mode, choose "Load unpacked" and pick this folder.
2. For videos locked for you: run this once in this folder
       powershell -ExecutionPolicy Bypass -File register-host.ps1
   It tells Chrome about the helper (atv.exe, here), for your Windows user
   only. "register-host.ps1 -Remove" takes it out again. Password videos
   work without this step.

Open a live ATV video on YouTube at 720p or higher and it plays inside
YouTube's player. Your identity never enters the browser: the helper sends
back only the key of the video you are watching.

Made by Hesham Nasser (@Hesham0-0Nasser). Licence: GPL-3.0 (LICENSE.txt).
"@ | Set-Content -Encoding utf8 (Join-Path $stage "README.txt")

$zip = Join-Path $dist "$name.zip"
Remove-Item -Force $zip -ErrorAction SilentlyContinue
Compress-Archive -Path $stage -DestinationPath $zip
Write-Host "Done: $zip"
Get-FileHash -Algorithm SHA256 $zip | ForEach-Object { "{0}  {1}" -f $_.Hash.ToLower(), (Split-Path -Leaf $_.Path) }
