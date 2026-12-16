# Love 安装脚本：从 GitHub Releases 下载 love.exe / love-shim.exe 并安装到用户目录
# 用法：powershell -ExecutionPolicy ByPass -c "irm https://github.com/__REPO__/releases/latest/download/install.ps1 | iex"
# 可选：设置环境变量 LOVE_INSTALL_MIRROR（如 https://gh-proxy.com）加速下载

$ErrorActionPreference = 'Stop'

# Windows PowerShell 5.1 默认可能未启用 TLS 1.2
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$repo = '__REPO__'
$base = "https://github.com/$repo/releases/latest/download"
if ($env:LOVE_INSTALL_MIRROR) {
    $base = $env:LOVE_INSTALL_MIRROR.TrimEnd('/') + '/' + $base
}

$installDir = Join-Path $env:USERPROFILE '.love\bin'
New-Item -ItemType Directory -Force -Path $installDir | Out-Null

foreach ($name in @('love.exe', 'love-shim.exe')) {
    $url = "$base/$name"
    $dest = Join-Path $installDir $name
    Write-Host "下载 $name ..."
    Invoke-WebRequest -Uri $url -OutFile $dest -UseBasicParsing
}

# 将安装目录加入用户 PATH（若尚未包含）
$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
$parts = @()
if ($userPath) { $parts = @($userPath -split ';' | Where-Object { $_ }) }
$normalized = $installDir.TrimEnd('\')
if (-not ($parts | Where-Object { $_.TrimEnd('\') -ieq $normalized })) {
    $newPath = (@($parts) + $installDir) -join ';'
    [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
    Write-Host "已将 $installDir 加入用户 PATH（重新打开终端后生效）"
}

Write-Host "Love 已安装到 $installDir"
