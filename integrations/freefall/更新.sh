#!/bin/bash
# 仓库里的 vendor/freefall 更新后，重装到本机。
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
exec bash "$here/安装.sh"
