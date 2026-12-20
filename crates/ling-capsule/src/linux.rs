//! Linux 的胶囊：界面是 linux.py（GTK3），换成系统的 python3 跑（发布包自带的 Python 没有 GTK 绑定）。
//! 进程直接换成 python3（exec），stdin / stdout 原样接着用，后台那边不用管是谁在画。

use std::{os::unix::process::CommandExt, path::Path, process::Command};

const SCRIPT: &str = include_str!("linux.py");

pub fn run(state: &Path) -> anyhow::Result<()> {
    let python = ["/usr/bin/python3", "/usr/local/bin/python3"].into_iter().find(|p| Path::new(p).is_file()).unwrap_or("python3");
    let err = Command::new(python).arg("-c").arg(SCRIPT).arg(state)
        .env_remove("PYTHONPATH").env_remove("PYTHONHOME").env("PYTHONNOUSERSITE", "1")
        // Wayland 桌面也走 XWayland：GTK3 在纯 Wayland 下不能自己摆位置、置顶
        .env("GDK_BACKEND", "x11")
        .exec();
    anyhow::bail!("胶囊要用系统的 python3 和 python3-gi（GTK），没能运行：{err}")
}
