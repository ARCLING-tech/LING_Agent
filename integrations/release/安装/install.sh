#!/bin/bash
# LING 安装（Mac、Linux 共用；打包时改名为「点击该文件直接安装」.command / .sh）
# 把程序、听写模型、Python 复制到 ~/.local/share/ling，在 ~/.local/bin 放 ling 命令。聊天记录和设置不在这里，重装不受影响。
set -euo pipefail
src="$(cd "$(dirname "$0")" && pwd)"
dest="$HOME/.local/share/ling"
bin="$HOME/.local/bin"
mark="# 由 LING 安装添加"
fail() { echo; echo "安装没有完成：$1"; echo; read -r -p "按回车关闭" _ || true; exit 1; }
echo "正在安装 LING……"
for need in ling models python; do [ -e "$src/$need" ] || fail "缺少 $need，请把下载的压缩包完整解压后再试"; done
# 装过旧版本的话先让它停下
[ -x "$dest/ling" ] && "$dest/ling" stop >/dev/null 2>&1 && sleep 2 || true
mkdir -p "$(dirname "$dest")" "$bin"
rm -rf "$dest.new"
mkdir "$dest.new"
cp -R "$src/ling" "$src/models" "$src/python" "$dest.new/" || fail "复制文件失败"
# Linux 包带的桌面库（ling 先在自己旁边的 lib 里找）
if [ -d "$src/lib" ]; then cp -R "$src/lib" "$dest.new/" || fail "复制文件失败"; fi
[ -f "$src/使用说明.md" ] && cp "$src/使用说明.md" "$dest.new/"
chmod +x "$dest.new/ling"
# Mac：去掉「从网上下载」的标记，免得系统再拦
[ "$(uname -s)" = Darwin ] && xattr -dr com.apple.quarantine "$dest.new" 2>/dev/null || true
rm -rf "$dest"
mv "$dest.new" "$dest"
ln -sfn "$dest/ling" "$bin/ling"
# 让新开的终端能直接打 ling
case "$(basename "${SHELL:-}")" in
  zsh) rc="$HOME/.zshrc" ;;
  bash) if [ "$(uname -s)" = Darwin ]; then rc="$HOME/.bash_profile"; else rc="$HOME/.bashrc"; fi ;;
  *) rc="$HOME/.profile" ;;
esac
if ! grep -qs '\.local/bin' "$rc"; then
  printf '\nexport PATH="$HOME/.local/bin:$PATH" %s\n' "$mark" >> "$rc"
fi
echo
echo "安装好了。"
echo "打开一个新的终端窗口，输入 ling 回车开始。第一次运行会进入引导页。"
echo "解压出来的这个文件夹现在可以删掉了。"
echo
read -r -p "按回车关闭" _ || true
