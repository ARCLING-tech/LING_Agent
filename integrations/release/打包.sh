#!/usr/bin/env bash
# 打发布包：ling 程序、听写模型（models 文件夹，约 230 MB）、Computer Live 要的 FreeFall（python 文件夹：自带 Python + FreeFall，约 130 MB）
# 放在同一个文件夹里，解压就能用。LING 运行时不下载任何东西，只有打包时联网。
# 用法：bash integrations/release/打包.sh [mac|windows|linux]，不写就是本机平台。包放在 dist/，三个平台都是 zip。
# 包里：点击该文件直接安装（.command / .bat / .sh）、使用说明.md、ling 程序、models、python；Linux 包另有 lib（桌面库）。
# Mac 包要签名就设 LING_SIGN_ID（Developer ID Application 证书名），再设 LING_NOTARY_PROFILE（notarytool 存好的钥匙串配置名）就顺便公证。
# 模型只下载一次，存在 dist/models；已经有模型的话用 LING_MODELS=那个 models 文件夹 跳过下载。
# Windows 包在 Mac 上用 cargo xwin 编。Linux 包在 Linux 上直接编；在 Mac 上用 cargo zigbuild 交叉编译，
# 要先准备好 Ubuntu 24.04 amd64 的 sysroot（X11、Wayland、PipeWire 等开发头文件和库，以及 libstdc++6），
# 用 LING_LINUX_SYSROOT=那个目录 告诉脚本。按 glibc 2.35 编，Ubuntu 22.04 及更新都能跑（sysroot 只用来链接，用到的 C++ 库不超过 GCC 12）。
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"; cd "$root"
target="${1:-}"
if [ -z "$target" ]; then
  case "$(uname -s)" in Darwin) target=mac ;; Linux) target=linux ;; *) echo "请指定 mac、windows 或 linux" >&2; exit 1 ;; esac
fi
# 程序里不留打包机的路径（用户名、文件夹名）
remap="--remap-path-prefix=$HOME=~ --remap-path-prefix=$root=ling"
version="$(sed -n 's/^version *= *"\(.*\)"/\1/p' Cargo.toml | head -1)"
case "$target" in
  mac)
    [ "$(uname -s)" = Darwin ] || { echo "mac 包要在 Mac 上打" >&2; exit 1; }
    case "$(uname -m)" in arm64) triple=aarch64-apple-darwin ;; *) triple=x86_64-apple-darwin ;; esac
    t="$(echo "$triple" | tr 'a-z-' 'A-Z_')"; export "CARGO_TARGET_${t}_RUSTFLAGS=$remap"
    cargo build --release -p ling-cli; exe=${CARGO_TARGET_DIR:-target}/release/ling; arch="$(uname -m)" ;;
  linux)
    # 先在 ling 旁边的 lib 里找桌面库（准备Linux桌面库.sh 放进去的），没桌面的服务器也能启动
    rpath='-C link-arg=-Wl,-rpath,$ORIGIN/lib'
    if [ "$(uname -s)" = Linux ]; then
      export RUSTFLAGS="$remap $rpath"
      cargo build --release -p ling-cli; exe=${CARGO_TARGET_DIR:-target}/release/ling; arch="$(uname -m)"
    else
      s="${LING_LINUX_SYSROOT:?在 Mac 上打 linux 包要设 LING_LINUX_SYSROOT（Ubuntu 24.04 amd64 的 sysroot）}"
      export PKG_CONFIG_SYSROOT_DIR_x86_64_unknown_linux_gnu="$s"
      export PKG_CONFIG_LIBDIR_x86_64_unknown_linux_gnu="$s/usr/lib/x86_64-linux-gnu/pkgconfig:$s/usr/share/pkgconfig"
      export BINDGEN_EXTRA_CLANG_ARGS_x86_64_unknown_linux_gnu="--sysroot=$s -I$s/usr/include -I$s/usr/include/x86_64-linux-gnu"
      export LIBCLANG_PATH="${LIBCLANG_PATH:-/opt/homebrew/opt/llvm/lib}"
      # sysroot 是 24.04 的库，里面引用了 glibc 2.38 的符号；运行时用的是用户系统自己的库，所以链接时不检查这些库内部的引用
      export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-L native=$s/usr/lib/x86_64-linux-gnu -C link-arg=-Wl,--allow-shlib-undefined $remap $rpath"
      cargo zigbuild --release -p ling-cli --target x86_64-unknown-linux-gnu.2.35
      exe=${CARGO_TARGET_DIR:-target}/x86_64-unknown-linux-gnu/release/ling; arch=x86_64
    fi ;;
  windows)
    export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS="-C target-feature=+crt-static $remap"
    cargo xwin build --release -p ling-cli --target x86_64-pc-windows-msvc; exe=${CARGO_TARGET_DIR:-target}/x86_64-pc-windows-msvc/release/ling.exe; arch=x86_64 ;;
  *) echo "未知平台 $target（可选 mac、windows、linux）" >&2; exit 1 ;;
esac
models="${LING_MODELS:-$root/dist/models}"
[ -n "${LING_MODELS:-}" ] || bash integrations/voice/下载模型.sh "$models"
for need in sense-voice/model.int8.onnx sense-voice/tokens.txt silero_vad.onnx; do
  [ -e "$models/$need" ] || { echo "模型不全，缺 $models/$need" >&2; exit 1; }
done
name="ling-$version-$target-$arch"; out="dist/$name"
rm -rf "$out"; mkdir -p "$out"
cp "$exe" "$out/"
# -L：模型目录里是链接也拷真文件
mkdir -p "$out/models"; cp -RL "$models/sense-voice" "$models/silero_vad.onnx" "$out/models/"
cp integrations/release/使用说明.md "$out/"
case "$target" in
  mac) cp integrations/release/安装/install.sh "$out/点击该文件直接安装.command"; chmod +x "$out/点击该文件直接安装.command" ;;
  linux) cp integrations/release/安装/install.sh "$out/点击该文件直接安装.sh"; chmod +x "$out/点击该文件直接安装.sh" ;;
  windows) cp integrations/release/安装/install.bat "$out/点击该文件直接安装.bat" ;;
esac
chmod +x "$out/$(basename "$exe")"
# Computer Live 用的 FreeFall
case "$target" in
  mac|windows|linux) bash integrations/release/准备FreeFall.sh "$target" "$out" ;;
esac
[ "$target" != linux ] || bash integrations/release/准备Linux桌面库.sh "$out"
# FreeFall 的命令行入口脚本（python/bin、site-packages/bin 里）第一行写死了打包机上的路径，LING 用 python -m freefall 不用它们，删掉
find "$out/python" -type f -path '*/bin/*' | while IFS= read -r f; do
  if head -c 2 "$f" | grep -q '#!' && head -n 1 "$f" | grep -qF -e "$root" -e "$HOME"; then rm -f "$f"; fi
done
find "$out/python" -type d -empty -name bin -path '*site-packages*' -delete
# 本机装 FreeFall 时编出的 .pyc 里记着打包机的路径，删掉（Python 运行时会自己再生成）
{ grep -rlF --include='*.pyc' -e "$root" -e "$HOME" "$out/python" || true; } | while IFS= read -r f; do rm -f "$f"; done
find "$out" -name .DS_Store -delete
# Mac：先签 python 里的库，再签可执行文件，最后签 ling；都带安全运行时和时间戳（公证要求）
if [ "$target" = mac ] && [ -n "${LING_SIGN_ID:-}" ]; then
  sign() { codesign --force --timestamp --options runtime --sign "$LING_SIGN_ID" "$@"; }
  libs=(); exes=()
  while IFS= read -r -d '' f; do
    [ -L "$f" ] && continue
    kind="$(file -b "$f")"
    case "$kind" in *Mach-O*executable*) exes+=("$f") ;; *Mach-O*) libs+=("$f") ;; esac
  done < <(find "$out/python" -type f -print0)
  [ ${#libs[@]} -eq 0 ] || printf '%s\0' ${libs[@]+"${libs[@]}"} | xargs -0 -n 50 bash -c 'codesign --force --timestamp --options runtime --sign "$0" "$@"' "$LING_SIGN_ID"
  for f in ${exes[@]+"${exes[@]}"}; do sign --entitlements integrations/release/mac-python.entitlements "$f"; done
  sign --entitlements integrations/release/mac-ling.entitlements "$out/ling"
  codesign --verify --strict "$out/ling"
  echo "已签名：ling、python 里 ${#exes[@]} 个程序和 ${#libs[@]} 个库"
fi
cd dist
rm -f "$name.zip"
# 用自己的压缩脚本：中文文件名标成 UTF-8，Windows 解压不乱码；保留链接和可执行权限
python3 -I "$root/integrations/release/压缩.py" "$name" "$name.zip"
echo "已打好：dist/$name.zip"
if [ "$target" = mac ] && [ -n "${LING_SIGN_ID:-}" ] && [ -n "${LING_NOTARY_PROFILE:-}" ]; then
  echo "正在提交苹果公证（要几分钟）……"
  xcrun notarytool submit "$name.zip" --keychain-profile "$LING_NOTARY_PROFILE" --wait | tee "$name.notary.txt"
  grep -q 'status: Accepted' "$name.notary.txt" || { echo "公证没通过，看上面的 id，用 xcrun notarytool log <id> --keychain-profile $LING_NOTARY_PROFILE 查原因" >&2; exit 1; }
  rm -f "$name.notary.txt"
  echo "公证通过"
fi
