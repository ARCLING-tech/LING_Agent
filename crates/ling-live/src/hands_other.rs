//! 其余系统（不是 Linux / Windows / macOS）的手眼占位：没有实现。

use std::path::{Path, PathBuf};
use freefall_client_core::{backend::Backends, session::UserMonitor};

pub(crate) struct Hands { pub backends: Backends, pub monitor: UserMonitor, pub client_name: &'static str }

pub(crate) fn connect(_width: u32) -> Result<Hands, String> {
    Err("这个系统的 Computer Live 还没接好（目前支持 Linux、Windows、macOS）".into())
}

pub(crate) fn control_file(brain_port: u16) -> PathBuf {
    ling_store::tool_home().join(".freefall").join(format!("control-{brain_port}.sock"))
}

pub(crate) fn stop_current(_control: &Path) -> Result<(), String> { Err("这个系统的 Computer Live 还没接好（目前支持 Linux、Windows、macOS）".into()) }

/// 按名字打开 App：上游这个客户端没有，交给决策端自己点
pub(crate) fn opener() -> Option<freefall_client_core::session::Opener> { None }
