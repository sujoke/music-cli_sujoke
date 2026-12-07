# music-cli installer for Windows (PowerShell)
# Usage: irm https://raw.githubusercontent.com/sujoke/music-cli_sujoke/main/install.ps1 | iex

$ErrorActionPreference = "Stop"
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

$Owner = "sujoke"
$Repo = "music-cli_sujoke"
$BinDir = Join-Path $env:LOCALAPPDATA "music-cli"
$ExePath = Join-Path $BinDir "music.exe"
$DownloadUrl = "https://github.com/$Owner/$Repo/releases/latest/download/music.exe"

Write-Host "Installing music-cli..." -ForegroundColor Cyan
New-Item -ItemType Directory -Force -Path $BinDir | Out-Null

Write-Host "Downloading latest music.exe from GitHub Releases..." -ForegroundColor DarkGray
Invoke-WebRequest -Uri $DownloadUrl -OutFile $ExePath -UseBasicParsing

$UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
if ([string]::IsNullOrWhiteSpace($UserPath)) {
    [Environment]::SetEnvironmentVariable("Path", $BinDir, "User")
} elseif ($UserPath -notlike "*$BinDir*") {
    [Environment]::SetEnvironmentVariable("Path", "$UserPath;$BinDir", "User")
}

if ($env:Path -notlike "*$BinDir*") {
    $env:Path = "$env:Path;$BinDir"
}

Write-Host ""
Write-Host "Done! music-cli installed to: $ExePath" -ForegroundColor Green
Write-Host "Open a new terminal (or run right now) and type: music" -ForegroundColor White
