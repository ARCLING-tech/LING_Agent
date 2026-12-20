// sherpa-onnx 的 Linux 预编译静态库是用 GCC 编的，要连 libstdc++。
// 按文件名直接链接（verbatim，即 -l:libstdc++.so.6），交叉编译时 zig 不会把它换成自己的 libc++。macOS、Windows 用系统自带的 C++ 库，不用管。
fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") { println!("cargo:rustc-link-lib=dylib:+verbatim=libstdc++.so.6"); }
}
