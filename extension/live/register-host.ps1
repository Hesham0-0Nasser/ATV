# Tell Chrome where the ATV helper is (native messaging), for the current
# Windows user only. The helper is atv.exe, the ATV command-line tool: Chrome
# starts it to fetch the key of a video locked for you (spec 5.4e).
#
#   powershell -ExecutionPolicy Bypass -File register-host.ps1
#       uses the atv.exe next to this script (the extension's release zip has one)
#   powershell -ExecutionPolicy Bypass -File register-host.ps1 -Atv <path to atv.exe>
#   powershell -ExecutionPolicy Bypass -File register-host.ps1 -Remove
#
# The extension's ID is fixed by the "key" in manifest.json, so it is the same
# on every computer. Pass -ExtensionId only for a copy without that key.
param(
    [string]$Atv = (Join-Path $PSScriptRoot "atv.exe"),
    [string]$ExtensionId = "bbmpgkghpbfdikdhekpfaoemjmcnmghf",
    [string]$Folder = (Join-Path $env:LOCALAPPDATA "ATV\live-host"),
    [switch]$Remove
)
$ErrorActionPreference = "Stop"
$key = "HKCU:\Software\Google\Chrome\NativeMessagingHosts\app.atv.live"
if ($Remove) {
    Remove-Item -Path $key -ErrorAction SilentlyContinue
    Remove-Item -Path (Join-Path $Folder "app.atv.live.json") -ErrorAction SilentlyContinue
    "Removed."
    return
}
if (-not (Test-Path $Atv)) { throw "atv.exe not found at $Atv (pass -Atv <path to atv.exe>)" }
New-Item -ItemType Directory -Force $Folder | Out-Null
$manifest = [ordered]@{
    name = "app.atv.live"
    description = "ATV app helper for the ATV live browser extension"
    path = (Resolve-Path $Atv).Path
    type = "stdio"
    allowed_origins = @("chrome-extension://$ExtensionId/")
}
$file = Join-Path $Folder "app.atv.live.json"
$manifest | ConvertTo-Json | Set-Content -Encoding utf8 $file
New-Item -Path $key -Force | Out-Null
Set-ItemProperty -Path $key -Name "(default)" -Value $file
"Registered $file for extension $ExtensionId"
