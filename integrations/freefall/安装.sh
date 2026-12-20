#!/bin/bash
# 用仓库里的 vendor/freefall 在本机安装 FreeFall（Python 决策端），不用连 GitHub。
# Python 依赖仍从 PyPI 下载；国内可设 PIP_INDEX_URL 换镜像。
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
src="$(cd "$here/../../vendor/freefall" && pwd)"
tool_root="${LING_HOME:-$HOME}"
if [[ "$tool_root" == "$HOME/.ling" ]]; then
    tool_root="$HOME"
fi
venv="$tool_root/.local/share/ling-freefall/venv"
if [[ ! -x "$venv/bin/python" ]]; then
    python3 -m venv "$venv"
fi
"$venv/bin/python" -m pip install --disable-pip-version-check "$src"
"$venv/bin/freefall" --version
