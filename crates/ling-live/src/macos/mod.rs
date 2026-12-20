//! macOS 版 Computer Live 的手眼（FreeFall 客户端后端）。
//!
//! 上游 FreeFall 的 macOS 客户端是 Swift 写的 App，不在仓库里；这里用 Rust 实现 `freefall-client-core`
//! 的几个接口，会话、协议、安全和隐私规则全部复用 core：
//!
//! - [`capture`]：整个主屏的截图（Cua 的 ScreenCaptureKit 截屏 → 缩放 → JPEG）
//! - [`ax`]：App 界面树（Cua 的 AX 遍历）和不动鼠标的元素操作
//! - [`input`]：Drive 模式的 CGEvent 键鼠，事件带 `EVENT_TAG`
//! - [`monitor`]：CGEventTap 监视用户输入（让出、Esc 两下停下）
//! - [`probe`]：进程开始时间（pid 复用检查）
//! - [`perm`]：屏幕录制 / 辅助功能 / 输入监控三项权限的检查与中文提示
//! - [`keys`]：键名 → macOS 键码

pub mod ax;
pub mod capture;
pub mod input;
pub mod keys;
pub mod monitor;
pub mod perm;
pub mod probe;

use freefall_client_core::backend::Backends;

/// 告诉决策端的客户端名。不叫 freefall-macos：核心靠名字猜平台，认不出就当「决策端所在系统」，
/// LING 的 FreeFall 决策端和手在同一台 Mac 上，正好是 macOS。
pub const CLIENT_NAME: &str = concat!("ling-freefall-macos/", env!("CARGO_PKG_VERSION_MAJOR"), ".", env!("CARGO_PKG_VERSION_MINOR"));

/// 整屏 Drive 模式的全套后端
pub fn backends(frame_width: u32) -> Result<Backends, String> {
    Ok(Backends {
        capture: Box::new(capture::MacCapture::new(frame_width)),
        ax: Box::new(ax::MacAx::new()),
        input: Box::new(input::MacInput::new()?),
        probe: Box::new(probe::MacProbe),
    })
}
