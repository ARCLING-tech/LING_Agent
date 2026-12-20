# 用仓库里的 vendor\freefall 在本机安装 FreeFall（Python 决策端），不用连 GitHub（Windows 版，等价于 安装.sh）。
# Python 依赖仍从 PyPI 下载；国内可设环境变量 PIP_INDEX_URL 换镜像。
# 需要 Python 3.11 及以上（py 启动器或 python 在 PATH 里）。用法：powershell -ExecutionPolicy Bypass -File 安装.ps1
$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$src = (Resolve-Path (Join-Path $here '..\..\vendor\freefall')).Path
# 工具根目录：设了 LING_HOME 用它；没设，或正好是 %USERPROFILE%\.ling，就用用户目录（跟 ling_store::tool_home 一致）
$userHome = $env:USERPROFILE
$toolRoot = if ($env:LING_HOME) { $env:LING_HOME } else { $userHome }
if ($toolRoot.TrimEnd('\') -ieq (Join-Path $userHome '.ling')) { $toolRoot = $userHome }
$venv = Join-Path $toolRoot '.local\share\ling-freefall\venv'
$py = Join-Path $venv 'Scripts\python.exe'
if (-not (Test-Path $py)) {
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $venv) | Out-Null
    if (Get-Command py -ErrorAction SilentlyContinue) { & py -3 -m venv $venv }
    elseif (Get-Command python -ErrorAction SilentlyContinue) { & python -m venv $venv }
    else { throw '找不到 Python 3：请先安装 Python 3.11 或更新版本（并勾选加入 PATH）' }
    if ($LASTEXITCODE -ne 0) { throw '创建 Python 虚拟环境失败' }
}
& $py -m pip install --disable-pip-version-check $src
if ($LASTEXITCODE -ne 0) { throw 'pip 安装 FreeFall 失败' }
& (Join-Path $venv 'Scripts\freefall.exe') --version
if ($LASTEXITCODE -ne 0) { throw 'freefall --version 执行失败' }
