"""把一个目录压成 zip：中文文件名标成 UTF-8（Windows 解压不乱码），保留可执行权限和软链接。
用法：python3 压缩.py <目录> <输出.zip>
"""
import os
import stat
import sys
import zipfile


def main(src: str, dst: str) -> None:
    src = os.path.normpath(src)
    base = os.path.dirname(src)
    with zipfile.ZipFile(dst, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
        for root, dirs, files in os.walk(src):
            dirs.sort()
            rel_root = os.path.relpath(root, base)
            info = zipfile.ZipInfo(rel_root.replace(os.sep, "/") + "/", (1980, 1, 1, 0, 0, 0))
            info.create_system = 3
            info.external_attr = (stat.S_IFDIR | 0o755) << 16 | 0x10
            z.writestr(info, b"")
            for name in sorted(files):
                if name == ".DS_Store":
                    continue
                path = os.path.join(root, name)
                arc = os.path.relpath(path, base).replace(os.sep, "/")
                st = os.lstat(path)
                info = zipfile.ZipInfo(arc, (1980, 1, 1, 0, 0, 0))
                info.create_system = 3
                if stat.S_ISLNK(st.st_mode):
                    info.external_attr = (stat.S_IFLNK | 0o755) << 16
                    z.writestr(info, os.readlink(path))
                    continue
                mode = 0o755 if st.st_mode & 0o111 else 0o644
                info.external_attr = (stat.S_IFREG | mode) << 16
                info.compress_type = zipfile.ZIP_DEFLATED
                with open(path, "rb") as f, z.open(info, "w") as out:
                    while chunk := f.read(1 << 20):
                        out.write(chunk)


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2])
