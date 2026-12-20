//! Windows 的手眼：freefall-windows（Windows.Graphics.Capture 截屏、UI Automation、SendInput、
//! 低级键鼠钩子）。截图宽度上游 Windows 客户端没有对外的设置口（内部固定上限），这里的 width 不起作用。
//! 控制口：Python 决策端在 Windows 上不开 Unix socket，而是在 127.0.0.1 随机端口监听，
//! 把 {"port","token"} 写进 ~/.freefall/control-<决策端端口>.json；请求要带 token。

use std::{io::{BufRead, Write}, path::{Path, PathBuf}, time::Duration};
use freefall_client_core::{backend::{Backends, Input}, plan::PlannedEvent, privacy::TargetBinding, protocol::Mode, session::UserMonitor};

pub(crate) struct Hands { pub backends: Backends, pub monitor: UserMonitor, pub client_name: &'static str }

pub(crate) fn connect(_width: u32) -> Result<Hands, String> {
    freefall_windows::win::init()?;
    pin_capture();
    // 整屏、非后台模式（Drive）
    let mut backends = freefall_windows::win::backends(None, false)?;
    // 打字改粘贴：输入法（比如微信输入法）会把逐字发的字吞进候选框
    let inner = std::mem::replace(&mut backends.input, Box::new(NoInput));
    backends.input = Box::new(PasteInput { inner, memory: Default::default() });
    let monitor = freefall_windows::win::monitor::Monitor::start()?;
    let debug = std::env::var_os("LING_LIVE_DEBUG").is_some();
    let monitor: UserMonitor = Box::new(move || {
        let events = monitor.drain();
        if debug {
            for e in events.iter().filter(|e| e.tag != freefall_client_core::safety::EVENT_TAG) {
                eprintln!("Computer Live 监视：用户事件 {:?} 标记 {:#x}", e.kind, e.tag);
            }
        }
        events
    });
    Ok(Hands { backends, monitor, client_name: freefall_windows::CLIENT_NAME })
}

/// 截屏库 GraphicsCapture.dll 钉住不卸。上游客户端是单独进程、做完就退，碰不到这个；
/// LING 的守护进程常驻：一件事做完手线程收尾，COM 会把这个库卸掉，Windows 还没发完的截屏回调
/// 跑进已卸的代码，整个 ling.exe 崩（0xc0000005，GraphicsCapture.dll_unloaded）。
fn pin_capture() {
    use windows::{core::w, Win32::{Foundation::HMODULE, System::LibraryLoader::{GetModuleHandleExW, LoadLibraryW, GET_MODULE_HANDLE_EX_FLAG_PIN}}};
    // SAFETY: 只是按系统库名加载并钉住，不调用里面的任何东西
    unsafe {
        if LoadLibraryW(w!("GraphicsCapture.dll")).is_ok() {
            let mut module = HMODULE::default();
            let _ = GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_PIN, w!("GraphicsCapture.dll"), &mut module);
        }
    }
}

pub(crate) fn control_file(brain_port: u16) -> PathBuf {
    ling_store::tool_home().join(".freefall").join(format!("control-{brain_port}.json"))
}

pub(crate) fn stop_current(control: &Path) -> Result<(), String> {
    let info: serde_json::Value = serde_json::from_slice(&std::fs::read(control).map_err(|e| format!("读不到 FreeFall 控制口信息：{e}"))?)
        .map_err(|e| format!("FreeFall 控制口信息坏了：{e}"))?;
    let port = info["port"].as_u64().ok_or("FreeFall 控制口信息里没有端口")? as u16;
    let token = info["token"].as_str().ok_or("FreeFall 控制口信息里没有 token")?;
    let mut s = std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).map_err(|e| format!("连不上 FreeFall 控制口：{e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let req = serde_json::json!({"op": "stop", "token": token});
    s.write_all(format!("{req}\n").as_bytes()).map_err(|e| e.to_string())?;
    let mut line = String::new();
    std::io::BufReader::new(s).read_line(&mut line).map_err(|e| e.to_string())?;
    if line.contains("\"error\"") { return Err(line.trim().to_string()); }
    Ok(())
}

/// 按名字打开 App：上游这个客户端没有，交给决策端自己点
pub(crate) fn opener() -> Option<freefall_client_core::session::Opener> { None }

/// 换下原来输入部分时的占位，马上就被 PasteInput 替掉
struct NoInput;
impl Input for NoInput {
    fn name(&self) -> &'static str { "none" }
    fn post(&mut self, _: &[PlannedEvent], _: Mode, _: Option<TargetBinding>) -> Result<&'static str, String> { Err("no input".into()) }
}

/// 套在 FreeFall 的 Windows 输入外面：Drive 模式下打字改成「放进剪贴板 → Ctrl+V → 放回原来的剪贴板」，
/// 不经过输入法。点击、按键、滚动原样交给 FreeFall。剪贴板用不了、原来剪贴板里是图片之类非文字，
/// 或模型紧接着又打同一段（多半是框不让粘贴），就退回 FreeFall 原来的逐字打。
struct PasteInput { inner: Box<dyn Input>, memory: crate::typing::PasteMemory }

impl Input for PasteInput {
    fn name(&self) -> &'static str { self.inner.name() }
    fn post(&mut self, events: &[PlannedEvent], mode: Mode, target: Option<TargetBinding>) -> Result<&'static str, String> {
        if !matches!(mode, Mode::Drive) || !events.iter().any(|e| matches!(e, PlannedEvent::Unicode { .. })) {
            return self.inner.post(events, mode, target);
        }
        let mut via = "sendinput";
        let mut batch: Vec<PlannedEvent> = Vec::new();
        for e in events {
            let PlannedEvent::Unicode { text } = e else { batch.push(e.clone()); continue };
            for piece in crate::typing::pieces(text) {
                match piece {
                    crate::typing::Piece::Return => batch.extend(press("return")),
                    crate::typing::Piece::Tab => batch.extend(press("tab")),
                    crate::typing::Piece::Text(t) => {
                        if !batch.is_empty() { self.inner.post(&std::mem::take(&mut batch), mode, target.clone())?; }
                        via = self.type_text(&t, mode, target.clone())?;
                    }
                }
            }
        }
        if !batch.is_empty() { via = self.inner.post(&batch, mode, target)?; }
        Ok(via)
    }
    fn held(&self) -> Vec<String> { self.inner.held() }
    fn release_all(&mut self) -> Result<Vec<String>, String> { self.inner.release_all() }
    fn let_go(&mut self) -> Result<Vec<String>, String> { self.inner.let_go() }
}

fn press(key: &str) -> [PlannedEvent; 2] {
    [PlannedEvent::KeyDown { key: key.into() }, PlannedEvent::KeyUp { key: key.into() }]
}

impl PasteInput {
    fn type_text(&mut self, text: &str, mode: Mode, target: Option<TargetBinding>) -> Result<&'static str, String> {
        let unicode = || vec![PlannedEvent::Unicode { text: text.to_string() }];
        if !self.memory.should_paste(text) { return self.inner.post(&unicode(), mode, target); }
        let Some(saved) = clipboard::save() else { return self.inner.post(&unicode(), mode, target) };
        if clipboard::set(Some(text)).is_err() { return self.inner.post(&unicode(), mode, target); }
        let keys = [PlannedEvent::KeyDown { key: "ctrl".into() }, PlannedEvent::KeyDown { key: "v".into() },
            PlannedEvent::KeyUp { key: "v".into() }, PlannedEvent::KeyUp { key: "ctrl".into() }, PlannedEvent::Sleep { ms: 150 }];
        let result = self.inner.post(&keys, mode, target);
        // 等目标程序读完再放回去
        std::thread::sleep(Duration::from_millis(100));
        let _ = clipboard::set(saved.as_deref());
        result
    }
}

/// 剪贴板：只读写文字。粘贴的那段标成「不进剪贴板历史、不同步云剪贴板」
mod clipboard {
    use windows::{core::w, Win32::{Foundation::{GlobalFree, HANDLE, HGLOBAL}, System::{DataExchange::*, Memory::*}}};
    const CF_UNICODETEXT: u32 = 13;

    struct Open;
    impl Open {
        fn new() -> Result<Self, ()> {
            for _ in 0..10 {
                // SAFETY: 打开本线程的剪贴板，Drop 里关
                if unsafe { OpenClipboard(None) }.is_ok() { return Ok(Open); }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(())
        }
    }
    impl Drop for Open { fn drop(&mut self) { let _ = unsafe { CloseClipboard() }; } }

    /// 原来的剪贴板：Some(None) 是空的，Some(Some(字)) 是文字；有图片等非文字内容时返回 None（不碰它，改逐字打）
    pub(super) fn save() -> Option<Option<String>> {
        let _open = Open::new().ok()?;
        // SAFETY: 剪贴板已打开；读到的句柄只在打开期间用
        unsafe {
            if CountClipboardFormats() == 0 { return Some(None); }
            if IsClipboardFormatAvailable(CF_UNICODETEXT).is_err() { return None; }
            let h = GetClipboardData(CF_UNICODETEXT).ok()?;
            let g = HGLOBAL(h.0);
            let p = GlobalLock(g) as *const u16;
            if p.is_null() { return None; }
            let n = GlobalSize(g) / 2;
            let units = std::slice::from_raw_parts(p, n);
            let end = units.iter().position(|&u| u == 0).unwrap_or(n);
            let s = String::from_utf16_lossy(&units[..end]);
            let _ = GlobalUnlock(g);
            Some(Some(s))
        }
    }

    /// 写入文字（None = 清空）
    pub(super) fn set(text: Option<&str>) -> Result<(), ()> {
        let _open = Open::new()?;
        // SAFETY: 剪贴板已打开；SetClipboardData 成功后内存归系统
        unsafe {
            EmptyClipboard().map_err(|_| ())?;
            let Some(text) = text else { return Ok(()) };
            let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            let g = GlobalAlloc(GMEM_MOVEABLE, units.len() * 2).map_err(|_| ())?;
            let p = GlobalLock(g) as *mut u16;
            if p.is_null() { let _ = GlobalFree(Some(g)); return Err(()); }
            std::ptr::copy_nonoverlapping(units.as_ptr(), p, units.len());
            let _ = GlobalUnlock(g);
            if SetClipboardData(CF_UNICODETEXT, Some(HANDLE(g.0))).is_err() { let _ = GlobalFree(Some(g)); return Err(()); }
            // 不进 Win+V 历史、不同步云剪贴板
            let skip = RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing"));
            if skip != 0 && let Ok(e) = GlobalAlloc(GMEM_MOVEABLE, 1) {
                if SetClipboardData(skip, Some(HANDLE(e.0))).is_err() { let _ = GlobalFree(Some(e)); }
            }
        }
        Ok(())
    }
}
