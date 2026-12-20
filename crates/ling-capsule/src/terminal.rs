//! 从终端进 Computer Live 时把终端收起来，只留顶部胶囊；结束（或和后台断开）时再叫回来。
//! 聊天页自己调：收的是聊天页所在的那个终端程序。只叫回自己收起的。
//! - Mac：整个终端程序隐藏（跟 ⌘H 一样），结束时取消隐藏并切回前面。
//! - Windows：最小化终端窗口，老控制台和 Windows Terminal 都管（没在真机上试过）。
//! - Linux：X11 下最小化终端窗口；认不出来就发 xterm 的最小化序列（终端不认就当没收）。
//! - 别的系统：不收。

use std::sync::atomic::{AtomicBool, Ordering};

static HIDDEN: AtomicBool = AtomicBool::new(false);

/// 收起终端；收成了返回 true
pub fn hide() -> bool {
    if HIDDEN.load(Ordering::SeqCst) { return true; }
    let ok = sys::hide();
    HIDDEN.store(ok, Ordering::SeqCst);
    ok
}

/// 之前是自己收起的就叫回来
pub fn restore() {
    if HIDDEN.swap(false, Ordering::SeqCst) { sys::show(); }
}

#[cfg(target_os = "macos")]
mod sys {
    use objc2::rc::Retained;
    use objc2_app_kit::{NSApplicationActivationOptions, NSApplicationActivationPolicy, NSRunningApplication};
    use objc2_foundation::NSString;

    /// 聊天页所在的终端程序：顺着父进程往上找第一个有 Dock 图标的程序；找不到再按 __CFBundleIdentifier 找
    fn own_app() -> Option<Retained<NSRunningApplication>> {
        let mut pid = unsafe { libc::getppid() };
        for _ in 0..32 {
            if pid <= 1 { break; }
            if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
                && app.activationPolicy() == NSApplicationActivationPolicy::Regular { return Some(app); }
            match parent(pid) { Some(p) => pid = p, None => break }
        }
        let id = std::env::var("__CFBundleIdentifier").ok().filter(|s| !s.is_empty())?;
        NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(&id)).firstObject()
    }

    fn parent(pid: libc::pid_t) -> Option<libc::pid_t> {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let n = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
        (n == size).then_some(info.pbi_ppid as libc::pid_t)
    }

    /// hide() 实测收起了也可能返回 false，所以按「找到了、原来没隐藏」算收起
    pub fn hide() -> bool {
        let Some(app) = own_app() else { return false };
        if app.isHidden() { return false; }
        app.hide();
        true
    }

    pub fn show() {
        if let Some(app) = own_app() {
            app.unhide();
            app.activateWithOptions(NSApplicationActivationOptions::ActivateAllWindows);
        }
    }
}

#[cfg(windows)]
mod sys {
    //! 老控制台（conhost）：控制台窗口就是终端窗口，直接最小化。
    //! Windows Terminal：控制台窗口是看不见的假窗口，改找前台窗口，确认它属于我们的上级进程（WindowsTerminal.exe）再最小化；
    //! 找不到就退回去最小化假窗口（新版 Windows Terminal 会跟着最小化）。
    use std::sync::atomic::{AtomicIsize, Ordering};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HWND, INVALID_HANDLE_VALUE},
        System::{Console::GetConsoleWindow, Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS}, Threading::GetCurrentProcessId},
        UI::WindowsAndMessaging::{GA_ROOTOWNER, GetAncestor, GetForegroundWindow, GetWindowThreadProcessId, IsWindowVisible, SW_MINIMIZE, SW_RESTORE, SetForegroundWindow, ShowWindow},
    };

    static WINDOW: AtomicIsize = AtomicIsize::new(0);

    /// 自己往上的进程号（不含自己），最多 16 层
    fn ancestors() -> Vec<u32> {
        let mut parent = std::collections::HashMap::new();
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE { return Vec::new(); }
            let mut e: PROCESSENTRY32W = std::mem::zeroed();
            e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut ok = Process32FirstW(snap, &mut e) != 0;
            while ok { parent.insert(e.th32ProcessID, e.th32ParentProcessID); ok = Process32NextW(snap, &mut e) != 0; }
            CloseHandle(snap);
        }
        let mut out = Vec::new();
        let mut pid = unsafe { GetCurrentProcessId() };
        for _ in 0..16 {
            match parent.get(&pid) { Some(&p) if p != 0 && !out.contains(&p) => { out.push(p); pid = p; } _ => break }
        }
        out
    }

    fn terminal() -> HWND {
        unsafe {
            let console = GetConsoleWindow();
            if !console.is_null() && IsWindowVisible(console) != 0 { return console; }
            let front = GetForegroundWindow();
            if !front.is_null() {
                let mut pid = 0u32;
                GetWindowThreadProcessId(front, &mut pid);
                if pid != 0 && ancestors().contains(&pid) { return GetAncestor(front, GA_ROOTOWNER); }
            }
            console
        }
    }

    pub fn hide() -> bool {
        let w = terminal();
        if w.is_null() { return false; }
        unsafe { ShowWindow(w, SW_MINIMIZE) };
        WINDOW.store(w as isize, Ordering::SeqCst);
        true
    }

    pub fn show() {
        let w = WINDOW.swap(0, Ordering::SeqCst) as HWND;
        if !w.is_null() { unsafe { ShowWindow(w, SW_RESTORE); SetForegroundWindow(w); } }
    }
}

#[cfg(target_os = "linux")]
mod sys {
    //! X11（含 Wayland 下跑在 XWayland 里的终端）：取当前活动窗口，确认它的进程是我们的上级（gnome-terminal-server、konsole、xterm…）
    //! 再请窗口管理器最小化；叫回来时按「任务栏点了它」的方式激活。
    //! 认不出来（纯 Wayland 的终端、tmux 等）就给终端发 xterm 的「最小化窗口」序列 CSI 2 t，结束发 CSI 1 t；终端不认就当没收。
    use std::{io::Write, sync::atomic::{AtomicBool, AtomicU32, Ordering}};
    use x11rb::{connection::Connection, protocol::xproto::{AtomEnum, ClientMessageEvent, ConnectionExt, EventMask, Window}, rust_connection::RustConnection};

    static WINDOW: AtomicU32 = AtomicU32::new(0);
    static ESCAPE: AtomicBool = AtomicBool::new(false);

    /// 自己往上的进程号（不含自己），最多 16 层
    fn ancestors() -> Vec<u32> {
        let mut out = Vec::new();
        let mut pid = std::process::id();
        for _ in 0..16 {
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { break };
            // 格式：pid (名字) 状态 父进程 …；名字里可能有空格和括号，从最后一个 ')' 往后数
            let Some(ppid) = stat.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().nth(1)?.parse::<u32>().ok()) else { break };
            if ppid <= 1 || out.contains(&ppid) { break; }
            out.push(ppid);
            pid = ppid;
        }
        out
    }

    fn atom(conn: &RustConnection, name: &str) -> Option<u32> { Some(conn.intern_atom(false, name.as_bytes()).ok()?.reply().ok()?.atom) }

    fn card(conn: &RustConnection, win: Window, prop: u32, ty: impl Into<u32>) -> Option<u32> {
        conn.get_property(false, win, prop, ty, 0, 1).ok()?.reply().ok()?.value32()?.next()
    }

    fn send(conn: &RustConnection, root: Window, win: Window, ty: u32, data: [u32; 5]) -> Option<()> {
        let ev = ClientMessageEvent::new(32, win, ty, data);
        conn.send_event(false, root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, ev).ok()?;
        conn.flush().ok()
    }

    fn x11_hide() -> Option<Window> {
        std::env::var_os("DISPLAY")?;
        let (conn, screen) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots[screen].root;
        let active = card(&conn, root, atom(&conn, "_NET_ACTIVE_WINDOW")?, AtomEnum::WINDOW)?;
        if active == 0 { return None; }
        let pid = card(&conn, active, atom(&conn, "_NET_WM_PID")?, AtomEnum::CARDINAL)?;
        if !ancestors().contains(&pid) { return None; }
        // ICCCM：WM_CHANGE_STATE + IconicState(3) = 最小化
        send(&conn, root, active, atom(&conn, "WM_CHANGE_STATE")?, [3, 0, 0, 0, 0])?;
        Some(active)
    }

    fn x11_show(win: Window) -> Option<()> {
        let (conn, screen) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots[screen].root;
        // 来源 2 = 任务栏 / 分页器：窗口管理器会取消最小化并切到前面
        send(&conn, root, win, atom(&conn, "_NET_ACTIVE_WINDOW")?, [2, 0, 0, 0, 0])
    }

    fn escape(seq: &[u8]) -> bool {
        let mut out = std::io::stdout().lock();
        out.write_all(seq).is_ok() && out.flush().is_ok()
    }

    pub fn hide() -> bool {
        if let Some(w) = x11_hide() { WINDOW.store(w, Ordering::SeqCst); return true; }
        let ok = escape(b"\x1b[2t");
        ESCAPE.store(ok, Ordering::SeqCst);
        ok
    }

    pub fn show() {
        let w = WINDOW.swap(0, Ordering::SeqCst);
        if w != 0 { let _ = x11_show(w); }
        if ESCAPE.swap(false, Ordering::SeqCst) { escape(b"\x1b[1t"); }
    }
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
mod sys {
    pub fn hide() -> bool { false }
    pub fn show() {}
}
