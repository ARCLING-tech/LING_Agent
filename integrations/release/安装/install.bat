@echo off
rem LING installer for Windows. The PowerShell part after the PSSTART marker is read from this file and run.
chcp 65001 >nul
set "LING_BAT=%~f0"
powershell -NoProfile -ExecutionPolicy Bypass -Command "$s=[IO.File]::ReadAllText($env:LING_BAT,[Text.Encoding]::UTF8); $i=$s.IndexOf('#'+'PSSTART'); Invoke-Expression $s.Substring($i)"
exit /b
#PSSTART
$ErrorActionPreference = 'Stop'
$src = Split-Path -Parent $env:LING_BAT
$dest = Join-Path $env:LOCALAPPDATA 'ling'
function Done($ok, $text) { Write-Host ''; Write-Host $text; Write-Host ''; Read-Host '按回车关闭' | Out-Null; if (-not $ok) { exit 1 } }
try {
    Write-Host '正在安装 LING……'
    foreach ($need in 'ling.exe','models','python') { if (-not (Test-Path -LiteralPath (Join-Path $src $need))) { throw "缺少 $need，请把下载的压缩包完整解压后再试" } }
    # 装过旧版本的话先让它停下
    $old = Join-Path $dest 'ling.exe'
    if (Test-Path -LiteralPath $old) { try { & $old stop *> $null; Start-Sleep -Seconds 2 } catch {} }
    $new = "$dest.new"
    if (Test-Path -LiteralPath $new) { Remove-Item -LiteralPath $new -Recurse -Force }
    New-Item -ItemType Directory -Path $new | Out-Null
    foreach ($item in 'ling.exe','models','python','使用说明.md') {
        $p = Join-Path $src $item
        if (Test-Path -LiteralPath $p) { Copy-Item -LiteralPath $p -Destination $new -Recurse -Force }
    }
    # 去掉「从网上下载」的标记
    Get-ChildItem -LiteralPath $new -Recurse -File | Unblock-File
    if (Test-Path -LiteralPath $dest) {
        try { Remove-Item -LiteralPath $dest -Recurse -Force } catch { throw '旧版本的文件正在被使用，请关掉所有 LING 窗口后再试' }
    }
    Rename-Item -LiteralPath $new -NewName 'ling'
    # 把安装文件夹加进用户 PATH，新开的终端就能直接打 ling
    $path = [Environment]::GetEnvironmentVariable('Path', 'User')
    $parts = @($path -split ';' | Where-Object { $_ })
    if (-not ($parts | Where-Object { $_.TrimEnd('\') -eq $dest })) {
        [Environment]::SetEnvironmentVariable('Path', (($parts + $dest) -join ';'), 'User')
    }
    Done $true "安装好了。`n打开一个新的终端窗口（PowerShell 或命令提示符），输入 ling 回车开始。第一次运行会进入引导页。`n解压出来的这个文件夹现在可以删掉了。"
} catch {
    Done $false "安装没有完成：$($_.Exception.Message)"
}
