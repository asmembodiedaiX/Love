# Love installer: downloads love.exe / love-shim.exe from GitHub Releases into %USERPROFILE%\.local\bin
# Usage: powershell -ExecutionPolicy ByPass -c "irm https://github.com/__REPO__/releases/latest/download/install.ps1 | iex"
# Optional: set LOVE_INSTALL_MIRROR (e.g. https://gh-proxy.com) to speed up downloads

$ErrorActionPreference = 'Stop'

# Windows PowerShell 5.1 may not enable TLS 1.2 by default
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$repo = '__REPO__'
$base = "https://github.com/$repo/releases/latest/download"
if ($env:LOVE_INSTALL_MIRROR) {
    $base = $env:LOVE_INSTALL_MIRROR.TrimEnd('/') + '/' + $base
}

$installDir = Join-Path $env:USERPROFILE '.local\bin'
New-Item -ItemType Directory -Force -Path $installDir | Out-Null

foreach ($name in @('love.exe', 'love-shim.exe')) {
    $url = "$base/$name"
    $dest = Join-Path $installDir $name
    Write-Host "Downloading $name ..."
    Invoke-WebRequest -Uri $url -OutFile $dest -UseBasicParsing
}

# Append install dir to user PATH if missing
$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
$parts = @()
if ($userPath) { $parts = @($userPath -split ';' | Where-Object { $_ }) }
$normalized = $installDir.TrimEnd('\')
if (-not ($parts | Where-Object { $_.TrimEnd('\') -ieq $normalized })) {
    $newPath = (@($parts) + $installDir) -join ';'
    [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
    Write-Host "Added $installDir to user PATH (reopen terminal to take effect)"
}

Write-Host "Love installed to $installDir"
