#!/usr/bin/env bash
# 给 Linux 发布包准备桌面库：ling 里的电脑操作部分直接链接 libX11、libXi、libXtst、libxkbcommon，
# 没有桌面的服务器上通常没装这些库，ling 会启动不了。这里把它们连同依赖一起放进包里的 lib 文件夹，
# ling 编译时写好了先在自己旁边的 lib 里找，所以不装桌面也能启动；电脑操作仍要有桌面才能用。
# 库取自 Ubuntu 22.04 官方仓库（glibc 2.35，与 LING 的最低要求一致），版本和 SHA256 固定在下面。
# 只在打包时联网，下载的包存在 dist/cache/ubuntu-22.04。要用 uv（同准备FreeFall.sh），借它临时运行 patchelf。
# 用法：bash integrations/release/准备Linux桌面库.sh 输出文件夹（会建 输出文件夹/lib）
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
out="${1:?要写输出文件夹}"
mirror="${LING_UBUNTU_MIRROR:-http://archive.ubuntu.com/ubuntu}"
cache="$root/dist/cache/ubuntu-22.04"; mkdir -p "$cache"
# 软件包 文件 SHA256（Ubuntu 22.04 main，amd64）。仓库撤掉旧版本时会下载失败，到时换成新版本的文件名和 SHA256。
debs="
libx11-6 pool/main/libx/libx11/libx11-6_1.7.5-1ubuntu0.4_amd64.deb 6fcad3c4020a87caad67cc4141a82372ed474c050e6eeb9d434594590760430e
libxi6 pool/main/libx/libxi/libxi6_1.8-1ubuntu0.2_amd64.deb 201fc6c6d8fa44d024ba5114731baa76f10753e97f0414012364db8b337a59fb
libxtst6 pool/main/libx/libxtst/libxtst6_1.2.3-1ubuntu0.22.04.1_amd64.deb 1cda20d06d364fbe534755cfbe60e387fcecac537e7ab5b8c7a9e83bffd911f8
libxkbcommon0 pool/main/libx/libxkbcommon/libxkbcommon0_1.4.0-1_amd64.deb a0470edb237d52b71ad41f755c043164abed01423585ed5ea19525b3baaf84f7
libxcb1 pool/main/libx/libxcb/libxcb1_1.14-3ubuntu3_amd64.deb 9258f04136434e7a0ccd76041505421934284209693373cfa9c24acb3a641ec5
libxau6 pool/main/libx/libxau/libxau6_1.0.9-1build5_amd64.deb 551fa4101394af894f5f401285eeca9756da94bb31ecb08ed36a549ec580cd10
libxdmcp6 pool/main/libx/libxdmcp/libxdmcp6_1.1.3-0ubuntu5_amd64.deb 6f6c869dcfc072fa77d24b72ba127bdf15d606bdffbeba4314fb39f4f324363d
libxext6 pool/main/libx/libxext/libxext6_1.3.4-1build1_amd64.deb 875ec849749511dff61c8cc5a775f6f93427b9c3f392fdcec6925f14428e89cd
libbsd0 pool/main/libb/libbsd/libbsd0_0.11.5-1_amd64.deb 09367acdf59f28ffb71ba7bc36c516cff03b2765930cf9be7bb7ea7273e4c312
libmd0 pool/main/libm/libmd/libmd0_1.0.4-1build1_amd64.deb bcdad5e400aeb660f0337a1c5c1a77e3effa91d0803e64ce2d000e9006f67cdb
"
sha() { if command -v shasum >/dev/null; then shasum -a 256 "$1" | cut -d' ' -f1; else sha256sum "$1" | cut -d' ' -f1; fi; }
rm -rf "$out/lib"; mkdir -p "$out/lib/版权"
work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
echo "$debs" | while read -r pkg path want; do
  [ -n "$pkg" ] || continue
  deb="$cache/$(basename "$path")"
  if [ ! -f "$deb" ]; then
    curl -fL --retry 3 -o "$deb.part" "$mirror/$path" || { echo "下载失败：$path（仓库可能已换新版本）" >&2; exit 1; }
    mv "$deb.part" "$deb"
  fi
  [ "$(sha "$deb")" = "$want" ] || { echo "校验不对：$deb" >&2; rm -f "$deb"; exit 1; }
  d="$work/$pkg"; mkdir -p "$d"
  (cd "$d" && ar x "$deb" && tar xf data.tar.*)
  # 只要共享库本身（含 soname 链接），不要文档以外的其他文件
  find "$d" \( -type f -o -type l \) -name '*.so.*' -path '*/lib/x86_64-linux-gnu/*' -exec cp -P {} "$out/lib/" \;
  cp "$d/usr/share/doc/$pkg/copyright" "$out/lib/版权/$pkg.txt"
done
ls "$out/lib" | grep -q '^libX11\.so\.6$' || { echo "没拿到 libX11.so.6" >&2; exit 1; }
# ling 的 RUNPATH 只管它直接用的库；这些库自己再依赖的（libX11 → libxcb 等）要靠各自的 RUNPATH 在旁边找
find "$out/lib" -type f -name '*.so.*' -exec uvx --quiet patchelf --set-rpath '$ORIGIN' {} \;
echo "桌面库已放好：$out/lib（$(ls "$out/lib" | grep -c '\.so\.') 个文件）"
