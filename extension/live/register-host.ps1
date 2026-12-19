# Development only: tell Chrome where the ATV helper is (native messaging),
# for the current Windows user. The installer will do this later.
#   powershell -ExecutionPolicy Bypass -File register-host.ps1 -Atv <path to atv.exe> -ExtensionId <id>
#   powershell -ExecutionPolicy Bypass -File register-host.ps1 -Remove
param(
    [string]$Atv,
    [string]$ExtensionId,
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
if (-not (Test-Path $Atv)) { throw "atv.exe not found at $Atv" }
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
"Registered $file"
