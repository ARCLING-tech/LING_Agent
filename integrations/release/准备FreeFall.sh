#!/usr/bin/env bash
# 给发布包准备 Computer Live 要的 FreeFall：一份独立的 Python（python-build-standalone，可随意挪位置）+ 装好的 FreeFall 和全部依赖。
# 只在打包时联网；用户拿到的包里什么都齐了，LING 运行时不下载任何东西。
# 用法：bash integrations/release/准备FreeFall.sh mac|windows|linux 输出文件夹（会建 输出文件夹/python）
# linux 默认按本机架构（在 Mac 上准备时按 x86_64，LING_LINUX_ARCH=aarch64 可换）。
# 需要 uv（打包机上装一次：brew install uv）。下载的 Python 存在 dist/cache，按官方 SHA256SUMS 核对。
# Python 依赖默认走官方 PyPI，国内连不上可用 LING_PIP_INDEX 换镜像（如清华）。
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
target="${1:?要写 mac、windows 或 linux}"; out="${2:?要写输出文件夹}"
command -v uv >/dev/null || { echo "打包要用 uv：brew install uv" >&2; exit 1; }
release=20261215; version=3.12.16
case "$target" in
  mac) case "$(uname -m)" in arm64) triple=aarch64-apple-darwin ;; *) triple=x86_64-apple-darwin ;; esac ;;
  windows) triple=x86_64-pc-windows-msvc ;;
  linux)
    if [ "$(uname -s)" = Linux ]; then arch="${LING_LINUX_ARCH:-$(uname -m)}"; else arch="${LING_LINUX_ARCH:-x86_64}"; fi
    case "$arch" in aarch64|arm64) arch=aarch64 ;; x86_64|amd64) arch=x86_64 ;; *) echo "不支持的 Linux 架构 $arch" >&2; exit 1 ;; esac
    triple="$arch-unknown-linux-gnu" ;;
  *) echo "未知平台 $target" >&2; exit 1 ;;
esac
file="cpython-$version+$release-$triple-install_only_stripped.tar.gz"
base="https://github.com/astral-sh/python-build-standalone/releases/download/$release"
cache="$root/dist/cache"; mkdir -p "$cache"
if [ ! -f "$cache/$file" ]; then
  curl -fL --retry 3 -o "$cache/$file.part" "$base/${file/+/%2B}"
  mv "$cache/$file.part" "$cache/$file"
fi
[ -f "$cache/SHA256SUMS-$release" ] || curl -fsSL --retry 3 -o "$cache/SHA256SUMS-$release" "$base/SHA256SUMS"
want="$(grep " $file\$" "$cache/SHA256SUMS-$release" | cut -d' ' -f1)"
if command -v shasum >/dev/null; then got="$(shasum -a 256 "$cache/$file" | cut -d' ' -f1)"; else got="$(sha256sum "$cache/$file" | cut -d' ' -f1)"; fi
[ -n "$want" ] && [ "$want" = "$got" ] || { echo "Python 安装包校验不对：$file" >&2; rm -f "$cache/$file"; exit 1; }

rm -rf "$out/python"; mkdir -p "$out"
tar xzf "$cache/$file" -C "$out"
index="${LING_PIP_INDEX:-https://pypi.org/simple}"
work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
# FreeFall 先打成 wheel（纯 Python），再连同依赖一起装进那份 Python
uv build --wheel --out-dir "$work" "$root/vendor/freefall" >/dev/null 2>&1
wheel="$(ls "$work"/freefall-*.whl)"
if [ "$target" = mac ] || { [ "$target" = linux ] && [ "$(uname -s)" = Linux ] && [ "$(uname -m)" = "$arch" ]; }; then
  uv pip install --python "$out/python/bin/python3" --index-url "$index" --compile-bytecode "$wheel"
  "$out/python/bin/python3" -m freefall --version
elif [ "$target" = linux ]; then
  # 不在同架构的 Linux 上：按 manylinux 平台挑 wheel，直接放进 site-packages
  uv pip install --target "$out/python/lib/python3.12/site-packages" --python-platform "$arch-manylinux_2_28" --python-version 3.12 --index-url "$index" "$wheel"
  [ -d "$out/python/lib/python3.12/site-packages/freefall" ] || { echo "FreeFall 没装进 Linux 的 Python" >&2; exit 1; }
else
  # 在 Mac 上给 Windows 装：按 Windows 平台挑 wheel，直接放进 Lib/site-packages
  uv pip install --target "$out/python/Lib/site-packages" --python-platform x86_64-pc-windows-msvc --python-version 3.12 --index-url "$index" "$wheel"
  # pywin32 的 dll 由它自带的 pywin32.pth 在启动时加进搜索路径，不用跑安装后脚本
  [ -d "$out/python/Lib/site-packages/freefall" ] || { echo "FreeFall 没装进 Windows 的 Python" >&2; exit 1; }
fi
# 测试、缓存这类用不上的东西去掉
find "$out/python" -type d -name __pycache__ -path "*/test*" -prune -exec rm -rf {} + 2>/dev/null || true
rm -rf "$out/python/lib/python3.12/test" "$out/python/Lib/test" "$out/python/lib/python3.12/idlelib" "$out/python/Lib/idlelib" "$out/python/lib/python3.12/tkinter" "$out/python/Lib/tkinter"
echo "FreeFall 已备好：$out/python（$(du -sh "$out/python" | cut -f1)）"
