//! Windows 的胶囊：两个置顶、不抢焦点的弹出窗口（上面输入条，下面状态 / 回话），圆角用窗口区域裁。
//! 平时输入条里的字是自己画的；点进去才露出系统的 EDIT 框接键盘，回车或 Esc 后收起、把前台还给原来的窗口。
//! SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)：截屏、录屏都看不到它（Win10 2004 起）。

use crate::{Msg, Spot, TITLE, bars, emit, load_spot, parse, reply_time, save_spot, size::*};
use serde_json::json;
use std::{cell::RefCell, path::{Path, PathBuf}, ptr::null_mut, sync::mpsc, time::Instant};
use windows_sys::Win32::{
    Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::*,
    System::LibraryLoader::GetModuleHandleW,
    UI::{HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

/// 尺寸（96 DPI 下的像素，按屏幕缩放放大）

const DARK: COLORREF = rgb(28, 28, 30);
const WHITE: COLORREF = rgb(255, 255, 255);
const GREY: COLORREF = rgb(128, 128, 133);
const HINT: COLORREF = rgb(150, 150, 156);

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF { r as u32 | (g as u32) << 8 | (b as u32) << 16 }
fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() }

enum Line { Msg(Msg), Quit }

struct Ui {
    state: PathBuf,
    spot: Spot,
    lines: mpsc::Receiver<Line>,
    scale: f64,
    input: HWND,
    status: HWND,
    edit: HWND,
    font: HFONT,
    small: HFONT,
    icons: HFONT,
    dark: HBRUSH,
    partial: String,
    working: String,
    reply: Option<(String, Option<Instant>)>,
    level: f32,
    muted: bool,
    mic_busy: Option<String>,
    /// 点进输入条前的前台窗口，打完字还给它
    previous: HWND,
    drag: Option<(i32, i32)>,
    x: i32,
    shown: Option<(String, i32, i32)>,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
    static EDIT_PROC: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
}
fn with<R>(f: impl FnOnce(&mut Ui) -> R) -> Option<R> { UI.with(|u| u.try_borrow_mut().ok().and_then(|mut u| u.as_mut().map(f))) }

pub fn run(state: &Path) -> anyhow::Result<()> {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(null_mut());
        let class = wide("LingCapsule");
        let wc = WNDCLASSW { style: CS_HREDRAW | CS_VREDRAW, lpfnWndProc: Some(proc), hInstance: instance, hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            lpszClassName: class.as_ptr(), ..std::mem::zeroed() };
        anyhow::ensure!(RegisterClassW(&wc) != 0, "胶囊窗口类注册不了");
        let title = wide(TITLE);
        let ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let input = CreateWindowExW(ex, class.as_ptr(), title.as_ptr(), WS_POPUP, 0, 0, 10, 10, null_mut(), null_mut(), instance, null_mut());
        let status = CreateWindowExW(ex, class.as_ptr(), title.as_ptr(), WS_POPUP, 0, 0, 10, 10, null_mut(), null_mut(), instance, null_mut());
        anyhow::ensure!(!input.is_null() && !status.is_null(), "胶囊窗口开不了");
        for h in [input, status] { SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE); }
        let edit_class = wide("EDIT");
        let edit = CreateWindowExW(0, edit_class.as_ptr(), null_mut(), WS_CHILD | ES_AUTOHSCROLL as u32, 0, 0, 10, 10, input, null_mut(), instance, null_mut());
        EDIT_PROC.with(|p| p.set(SetWindowLongPtrW(edit, GWLP_WNDPROC, edit_proc as *const () as isize)));
        let scale = GetDpiForSystem() as f64 / 96.0;
        let face = wide("Microsoft YaHei UI");
        let icon_face = wide("Segoe MDL2 Assets");
        let font_of = |px: f64, face: &[u16], weight: i32| CreateFontW(-(px * scale) as i32, 0, 0, 0, weight, 0, 0, 0, DEFAULT_CHARSET as u32, 0, 0, CLEARTYPE_QUALITY as u32, 0, face.as_ptr());
        let font = font_of(FONT, &face, 400);
        let small = font_of(SMALL, &face, 600);
        let icons = font_of(ICON, &icon_face, 400);
        SendMessageW(edit, WM_SETFONT, font as usize, 1);

        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                if let Some(m) = parse(&line) && tx.send(Line::Msg(m)).is_err() { return; }
            }
            let _ = tx.send(Line::Quit);
        });
        let ui = Ui { state: state.to_path_buf(), spot: load_spot(state), lines, scale, input, status, edit, font, small, icons,
            dark: CreateSolidBrush(DARK), partial: String::new(), working: String::new(), reply: None, level: 0.0, muted: false,
            mic_busy: None, previous: null_mut(), drag: None, x: 0, shown: None };
        UI.with(|u| *u.borrow_mut() = Some(ui));
        with(|ui| { ui.place_input(); ShowWindow(ui.input, SW_SHOWNOACTIVATE); });
        emit(json!({"ready":true}));
        SetTimer(input, 1, 30, None);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

impl Ui {
    fn px(&self, v: f64) -> i32 { (v * self.scale).round() as i32 }
    fn work(&self) -> RECT {
        let mut r: RECT = unsafe { std::mem::zeroed() };
        unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut r as *mut RECT as *mut _, 0) };
        r
    }
    fn editing(&self) -> bool { unsafe { IsWindowVisible(self.edit) != 0 } }

    fn place_input(&mut self) {
        let r = self.work();
        let (w, h) = (self.px(W), self.px(INPUT_H));
        self.x = self.spot.x(r.left as f64, r.right as f64, w as f64, self.px(MARGIN) as f64) as i32;
        unsafe {
            SetWindowPos(self.input, HWND_TOPMOST, self.x, r.top + self.px(TOP), w, h, SWP_NOACTIVATE);
            SetWindowRgn(self.input, CreateRoundRectRgn(0, 0, w + 1, h + 1, h, h), 1);
            let right = w - self.px(BUTTON_RIGHT + BUTTON);
            let eh = self.px(FONT + 8.0);
            MoveWindow(self.edit, self.px(TEXT_LEFT), (h - eh) / 2, right - self.px(TEXT_LEFT + BARS_W + 2.0 * BARS_GAP), eh, 1);
        }
        self.shown = None;
    }

    fn tick(&mut self) {
        loop {
            match self.lines.try_recv() {
                Ok(Line::Msg(m)) => self.apply(m),
                Ok(Line::Quit) | Err(mpsc::TryRecvError::Disconnected) => unsafe { PostQuitMessage(0); return; },
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
        if let Some((_, Some(until))) = &self.reply && Instant::now() >= *until { self.reply = None; }
        self.place_status();
        unsafe { InvalidateRect(self.input, null_mut(), 0); }
    }

    fn apply(&mut self, m: Msg) {
        match m {
            Msg::Status(t) => self.working = t,
            Msg::Heard(_) => { self.partial.clear(); self.reply = None; }
            Msg::Partial(t) => self.partial = t,
            Msg::Level(l) => self.level = l,
            Msg::Mic(busy) => self.mic_busy = busy,
            Msg::Muted(on) => { self.muted = on; if on { self.level = 0.0; } }
            Msg::Reply { text, hold } => self.reply = Some((text.clone(), (!hold).then(|| Instant::now() + reply_time(&text)))),
        }
    }

    /// 下面那个胶囊：有回话显示回话，没有就「正在操作电脑…」，都没有就收起
    fn place_status(&mut self) {
        let text = match (&self.reply, self.working.is_empty()) { (Some((t, _)), _) => t.clone(), (None, false) => self.working.clone(), (None, true) => String::new() };
        if text.is_empty() {
            if self.shown.take().is_some() { unsafe { ShowWindow(self.status, SW_HIDE); } }
            return;
        }
        if self.shown.as_ref().is_some_and(|(t, x, _)| *t == text && *x == self.x) { return; }
        unsafe {
            let dc = GetDC(self.status);
            let old = SelectObject(dc, self.small);
            let mut r = RECT { left: 0, top: 0, right: self.px(W - 30.0), bottom: 0 };
            let mut t: Vec<u16> = text.encode_utf16().collect();
            DrawTextW(dc, t.as_mut_ptr(), t.len() as i32, &mut r, DT_CALCRECT | DT_WORDBREAK | DT_CENTER);
            SelectObject(dc, old);
            ReleaseDC(self.status, dc);
            let w = r.right + self.px(SLOT_PAD_X);
            let h = (r.bottom + self.px(SLOT_PAD_Y)).max(self.px(SLOT_MIN_H));
            let work = self.work();
            let x = self.x + (self.px(W) - w) / 2;
            let y = work.top + self.px(TOP + INPUT_H + GAP);
            SetWindowPos(self.status, HWND_TOPMOST, x, y, w, h, SWP_NOACTIVATE);
            let radius = self.px(SLOT_MIN_H);
            SetWindowRgn(self.status, CreateRoundRectRgn(0, 0, w + 1, h + 1, radius, radius), 1);
            ShowWindow(self.status, SW_SHOWNOACTIVATE);
            InvalidateRect(self.status, null_mut(), 1);
        }
        self.shown = Some((text, self.x, 0));
    }

    fn button_rect(&self) -> RECT {
        let (w, h) = (self.px(W), self.px(INPUT_H));
        let b = self.px(BUTTON);
        let left = w - self.px(BUTTON_RIGHT) - b;
        RECT { left, top: (h - b) / 2, right: left + b, bottom: (h - b) / 2 + b }
    }

    unsafe fn paint_input(&self, dc: HDC) {
        unsafe {
            let (w, h) = (self.px(W), self.px(INPUT_H));
            let full = RECT { left: 0, top: 0, right: w, bottom: h };
            FillRect(dc, &full, self.dark);
            SetBkMode(dc, TRANSPARENT as i32);
            // 输入条的字：没在打字时画听到的字或提示
            if !self.editing() {
                let (text, color) = if !self.partial.is_empty() { (self.partial.as_str(), WHITE) } else {
                    (match (&self.mic_busy, self.muted) { (Some(why), _) => why.as_str(), (None, true) => "已暂停听，可以打字", (None, false) => "说话或打字" }, HINT)
                };
                let old = SelectObject(dc, self.font);
                SetTextColor(dc, color);
                let mut r = RECT { left: self.px(TEXT_LEFT), top: 0, right: self.button_rect().left - self.px(BARS_W + 2.0 * BARS_GAP), bottom: h };
                let mut t: Vec<u16> = text.encode_utf16().collect();
                DrawTextW(dc, t.as_mut_ptr(), t.len() as i32, &mut r, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX);
                SelectObject(dc, old);
            }
            // 五条竖线
            let quiet = self.muted || self.mic_busy.is_some();
            let bar = CreateSolidBrush(if quiet { GREY } else { WHITE });
            let left = self.button_rect().left - self.px(BARS_GAP + BARS_W);
            for (i, k) in bars(if quiet { 0.0 } else { self.level }).into_iter().enumerate() {
                let bh = self.px((BAR_MAX * k).max(BAR_MIN));
                let x = left + self.px(i as f64 * BAR_STEP);
                let r = RECT { left: x, top: (h - bh) / 2, right: x + self.px(BAR_W).max(1), bottom: (h - bh) / 2 + bh };
                FillRect(dc, &r, bar);
            }
            DeleteObject(bar);
            // 白色圆按钮：■ 正在听；麦克风 = 暂停中
            let b = self.button_rect();
            let white = CreateSolidBrush(WHITE);
            let old_brush = SelectObject(dc, white);
            let pen = CreatePen(PS_SOLID, 1, WHITE);
            let old_pen = SelectObject(dc, pen);
            Ellipse(dc, b.left, b.top, b.right, b.bottom);
            SelectObject(dc, old_pen);
            SelectObject(dc, old_brush);
            DeleteObject(pen);
            DeleteObject(white);
            let old = SelectObject(dc, self.icons);
            SetTextColor(dc, rgb(0, 0, 0));
            let mut glyph: Vec<u16> = vec![if self.muted { 0xE720 } else { 0xE71A }];
            let mut r = b;
            DrawTextW(dc, glyph.as_mut_ptr(), 1, &mut r, DT_SINGLELINE | DT_VCENTER | DT_CENTER);
            SelectObject(dc, old);
        }
    }

    unsafe fn paint_status(&self, dc: HDC) {
        unsafe {
            let mut full: RECT = std::mem::zeroed();
            GetClientRect(self.status, &mut full);
            FillRect(dc, &full, self.dark);
            let Some((text, ..)) = &self.shown else { return };
            SetBkMode(dc, TRANSPARENT as i32);
            SetTextColor(dc, WHITE);
            let old = SelectObject(dc, self.small);
            let mut t: Vec<u16> = text.encode_utf16().collect();
            let mut measure = RECT { left: 0, top: 0, right: full.right - self.px(SLOT_PAD_X), bottom: 0 };
            DrawTextW(dc, t.as_mut_ptr(), t.len() as i32, &mut measure, DT_CALCRECT | DT_WORDBREAK | DT_CENTER);
            let top = (full.bottom - measure.bottom) / 2;
            let mut r = RECT { left: self.px(16.0), top, right: full.right - self.px(16.0), bottom: top + measure.bottom };
            DrawTextW(dc, t.as_mut_ptr(), t.len() as i32, &mut r, DT_WORDBREAK | DT_CENTER | DT_NOPREFIX);
            SelectObject(dc, old);
        }
    }

    fn click(&mut self, x: i32, y: i32) {
        let b = self.button_rect();
        if x >= b.left && x <= b.right && y >= b.top && y <= b.bottom {
            self.muted = !self.muted;
            if self.muted { self.level = 0.0; }
            emit(json!({"mute":self.muted}));
        } else if x < b.left - self.px(44.0) {
            // 点在字上：露出输入框接键盘
            unsafe {
                self.previous = GetForegroundWindow();
                SetWindowTextW(self.edit, wide("").as_ptr());
                ShowWindow(self.edit, SW_SHOW);
                SetForegroundWindow(self.input);
                SetFocus(self.edit);
            }
        } else {
            unsafe {
                let mut p = POINT { x: 0, y: 0 };
                GetCursorPos(&mut p);
                self.drag = Some((p.x, self.x));
                SetCapture(self.input);
            }
        }
        unsafe { InvalidateRect(self.input, null_mut(), 0); }
    }

    fn drag_move(&mut self) {
        let Some((start, origin)) = self.drag else { return };
        let mut p = POINT { x: 0, y: 0 };
        let r = self.work();
        unsafe { GetCursorPos(&mut p); }
        self.x = (origin + p.x - start).clamp(r.left, r.right - self.px(W));
        unsafe { SetWindowPos(self.input, HWND_TOPMOST, self.x, r.top + self.px(TOP), 0, 0, SWP_NOACTIVATE | SWP_NOSIZE); }
        if self.shown.is_some() { self.shown = None; self.place_status(); }
    }

    fn drag_end(&mut self) {
        if self.drag.take().is_none() { return; }
        unsafe { ReleaseCapture(); }
        let r = self.work();
        self.spot = Spot::nearest(self.x as f64, r.left as f64, r.right as f64, self.px(W) as f64, self.px(MARGIN) as f64);
        save_spot(&self.state, self.spot);
        self.place_input();
        self.place_status();
    }

    /// 回车：交出去；Esc：不发。都收起输入框，前台还给原来的窗口
    fn finish_edit(&mut self, send: bool) {
        unsafe {
            if send {
                let len = GetWindowTextLengthW(self.edit);
                let mut buf = vec![0u16; len as usize + 1];
                GetWindowTextW(self.edit, buf.as_mut_ptr(), buf.len() as i32);
                let text = String::from_utf16_lossy(&buf[..len as usize]);
                let text = text.trim();
                if !text.is_empty() { emit(json!({"text":text})); self.reply = None; }
            }
            ShowWindow(self.edit, SW_HIDE);
            if !self.previous.is_null() { SetForegroundWindow(self.previous); }
            self.previous = null_mut();
            InvalidateRect(self.input, null_mut(), 0);
        }
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        let x = (lparam & 0xffff) as i16 as i32;
        let y = ((lparam >> 16) & 0xffff) as i16 as i32;
        match msg {
            WM_TIMER => { with(|ui| ui.tick()); 0 }
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let dc = BeginPaint(hwnd, &mut ps);
                with(|ui| if hwnd == ui.input { ui.paint_input(dc) } else { ui.paint_status(dc) });
                EndPaint(hwnd, &ps);
                0
            }
            WM_ERASEBKGND => 1,
            // 点胶囊不抢焦点；点进字区时自己把前台拿过来
            WM_MOUSEACTIVATE => MA_NOACTIVATE as isize,
            WM_LBUTTONDOWN => { if with(|ui| hwnd == ui.input) == Some(true) { with(|ui| ui.click(x, y)); } 0 }
            WM_MOUSEMOVE => { with(|ui| ui.drag_move()); 0 }
            WM_LBUTTONUP => { with(|ui| ui.drag_end()); 0 }
            WM_CTLCOLOREDIT => {
                let dc = wparam as HDC;
                SetTextColor(dc, WHITE);
                SetBkColor(dc, DARK);
                with(|ui| ui.dark as isize).unwrap_or(0)
            }
            WM_DESTROY => { PostQuitMessage(0); 0 }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

/// EDIT 框：回车发送，Esc 不发，失去焦点也收起
unsafe extern "system" fn edit_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_KEYDOWN if wparam == VK_RETURN as usize => { with(|ui| ui.finish_edit(true)); return 0; }
            WM_KEYDOWN if wparam == VK_ESCAPE as usize => { with(|ui| ui.finish_edit(false)); return 0; }
            // 回车、Esc 的字符消息吞掉，不然会响一声
            WM_CHAR if wparam == 13 || wparam == 27 => return 0,
            WM_KILLFOCUS => { with(|ui| if ui.editing() { ShowWindow(ui.edit, SW_HIDE); ui.previous = null_mut(); InvalidateRect(ui.input, null_mut(), 0); }); }
            _ => {}
        }
        let old: WNDPROC = std::mem::transmute(EDIT_PROC.with(|p| p.get()));
        CallWindowProcW(old, hwnd, msg, wparam, lparam)
    }
}
