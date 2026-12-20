//! Linux 的手眼：freefall-linux（X11/Wayland 截屏、AT-SPI、键鼠），控制口是 Unix socket。

use std::{path::{Path, PathBuf}, time::Duration};
use freefall_client_core::{backend::Backends, protocol::Mode, session::UserMonitor};

pub(crate) struct Hands { pub backends: Backends, pub monitor: UserMonitor, pub client_name: &'static str }

pub(crate) fn connect(width: u32) -> Result<Hands, String> {
    freefall_linux::pixels::set_frame_width(width);
    let real = freefall_linux::real_backends(Mode::Drive, None)?;
    let monitor = freefall_linux::require_monitor(Mode::Drive, real.monitor).map_err(|why| freefall_linux::with_cause(why, real.monitor_error))?;
    Ok(Hands { backends: real.backends, monitor: freefall_linux::user_monitor(monitor), client_name: freefall_linux::CLIENT_NAME })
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

/// 按名字打开 App：上游这个客户端没有，交给决策端自己点
pub(crate) fn opener() -> Option<freefall_client_core::session::Opener> { None }
