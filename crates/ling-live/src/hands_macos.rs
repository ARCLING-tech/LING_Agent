//! macOS 的手眼：LING 自己用 Rust 写的 FreeFall 客户端后端（src/macos/），底层复用 Cua 的 platform-macos
//! （ScreenCaptureKit 截屏、AX 界面树）加 CGEvent 键鼠。控制口跟 Linux 一样是 Unix socket。

use std::{path::{Path, PathBuf}, time::Duration};
use freefall_client_core::{backend::Backends, session::UserMonitor};

#[path = "macos/mod.rs"] mod macos;

pub(crate) struct Hands { pub backends: Backends, pub monitor: UserMonitor, pub client_name: &'static str }

pub(crate) fn connect(width: u32) -> Result<Hands, String> {
    // 先查三项权限，缺的话用中文说清楚去哪开
    macos::perm::ensure()?;
    let backends = macos::backends(width)?;
    // Drive 模式必须有办法让用户喊停：监视起不来就不开工
    let mut monitor = macos::monitor::Monitor::start()?;
    Ok(Hands { backends, monitor: Box::new(move || monitor.drain()), client_name: macos::CLIENT_NAME })
}

/// FreeFall 决策端的控制口（~/.freefall/control-端口.sock）
pub(crate) fn control_file(brain_port: u16) -> PathBuf {
    ling_store::tool_home().join(".freefall").join(format!("control-{brain_port}.sock"))
}

pub(crate) fn stop_current(control: &Path) -> Result<(), String> {
    use std::io::{BufRead, Write};
    let mut s = std::os::unix::net::UnixStream::connect(control).map_err(|e| format!("连不上 FreeFall 控制口：{e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(5))).ok();
    s.write_all(b"{\"op\":\"stop\"}\n").map_err(|e| e.to_string())?;
    let mut line = String::new();
    std::io::BufReader::new(s).read_line(&mut line).map_err(|e| e.to_string())?;
    if line.contains("\"error\"") { return Err(line.trim().to_string()); }
    Ok(())
}

/// `open "Name"`：决策端认为 macOS 客户端能按名字打开 App 或文件夹（上游 Swift App 能），这里用系统的 open 命令做
pub(crate) fn opener() -> Option<freefall_client_core::session::Opener> {
    Some(Box::new(|name: &str| {
        let name = name.trim();
        let run = |args: &[&str]| std::process::Command::new("/usr/bin/open").args(args)
            .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().map(|s| s.success()).unwrap_or(false);
        let path = name.strip_prefix("~/").map(|rest| ling_store::tool_home().join(rest)).unwrap_or_else(|| PathBuf::from(name));
        let ok = run(&["-a", name]) || (path.exists() && run(&[&path.to_string_lossy()]));
        if !ok { return Err(format!("app_not_found: {name}")); }
        // 给 App 一点时间到前台，下一张截图才看得到它
        std::thread::sleep(Duration::from_millis(1200));
        Ok(serde_json::json!({ "via": "open" }))
    }))
}
