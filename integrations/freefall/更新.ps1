# 仓库里的 vendor\freefall 更新后，重装到本机（Windows 版，等价于 更新.sh）。
$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
& (Join-Path $here '安装.ps1')
