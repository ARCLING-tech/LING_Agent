//! 用户输入监视：CGEventTap（只听不拦）。用户动了鼠标/键盘就通知会话（让出），Esc 连按两下全部停下。
//! Computer Live 自己发的事件带 `EVENT_TAG`（CGEvent 的 eventSourceUserData 字段），这里认出来忽略。
//! 需要「输入监控」权限；拿不到就返回中文错误（Drive 模式没有办法让用户喊停，不许开工）。
//!
//! 监视跑在自己的线程和 CFRunLoop 上，经 channel 把事件交给会话，跟 Linux/Windows 的监视同一语义。

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, channel},
    },
    time::{Duration, Instant},
};

use core_foundation::runloop::{CFRunLoop, kCFRunLoopCommonModes, kCFRunLoopDefaultMode};
use core_graphics::event::{CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventType};
use freefall_client_core::safety::{EVENT_TAG, UserEvent, UserEventKind};

use super::keys::ESCAPE_CODE;

/// CGEventField：kCGEventSourceUserData
pub const FIELD_USER_DATA: u32 = 42;
/// CGEventField：kCGEventSourceUnixProcessID（发事件的进程）
const FIELD_SOURCE_PID: u32 = 41;
/// CGEventField：kCGKeyboardEventAutorepeat
const FIELD_AUTOREPEAT: u32 = 8;
/// CGEventField：kCGKeyboardEventKeycode
const FIELD_KEYCODE: u32 = 9;

/// 一个系统事件 → 会话要的用户事件。纯函数。
/// 修饰键变化（FlagsChanged）和键盘自动重复不报：会话的让出只看真按下的键，长按 Esc 也不会误判成连按两下。
pub fn classify(ty: CGEventType, keycode: i64, autorepeat: bool, tag: i64, t: f64) -> Option<UserEvent> {
    let kind = match ty {
        CGEventType::KeyDown if autorepeat => return None,
        CGEventType::KeyDown => UserEventKind::KeyDown { escape: keycode == ESCAPE_CODE as i64 },
        CGEventType::KeyUp => UserEventKind::KeyUp,
        CGEventType::LeftMouseDown | CGEventType::RightMouseDown | CGEventType::OtherMouseDown => UserEventKind::MouseDown,
        CGEventType::LeftMouseUp | CGEventType::RightMouseUp | CGEventType::OtherMouseUp => UserEventKind::MouseUp,
        CGEventType::MouseMoved
        | CGEventType::LeftMouseDragged
        | CGEventType::RightMouseDragged
        | CGEventType::OtherMouseDragged => UserEventKind::MouseMove,
        CGEventType::ScrollWheel => UserEventKind::Scroll,
        _ => return None,
    };
    Some(UserEvent { kind, tag: if tag == EVENT_TAG { EVENT_TAG } else { 0 }, t })
}

/// Esc 连按两下的同一时刻：核心仲裁里的「全部停下」。监视线程死掉时也这样报，免得用户以为还能喊停。
fn stop_events(t: f64) -> [UserEvent; 2] {
    let esc = UserEvent { kind: UserEventKind::KeyDown { escape: true }, tag: 0, t };
    [esc, esc]
}

pub struct Monitor {
    rx: Receiver<UserEvent>,
    alive: Arc<AtomicBool>,
    thread_done: Arc<AtomicBool>,
    reported_death: bool,
    start: Instant,
}

impl Monitor {
    /// 开监视。建不起 tap（没有「输入监控」权限）就返回中文原因。
    pub fn start() -> Result<Monitor, String> {
        let (tx, rx) = channel::<UserEvent>();
        let (ready_tx, ready_rx) = channel::<Result<(), String>>();
        let alive = Arc::new(AtomicBool::new(true));
        let thread_done = Arc::new(AtomicBool::new(false));
        let start = Instant::now();
        let (alive2, done2) = (alive.clone(), thread_done.clone());
        std::thread::Builder::new()
            .name("ling-mac-input-monitor".into())
            .spawn(move || {
                run_tap(tx, ready_tx, alive2, start);
                done2.store(true, Ordering::SeqCst);
            })
            .map_err(|e| format!("开不了输入监视线程：{e}"))?;
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Monitor { rx, alive, thread_done, reported_death: false, start }),
            Ok(Err(why)) => Err(why),
            Err(_) => Err("输入监视没有按时就绪".into()),
        }
    }

    /// 自上次以来用户的所有输入
    pub fn drain(&mut self) -> Vec<UserEvent> {
        let mut out: Vec<UserEvent> = self.rx.try_iter().collect();
        if self.thread_done.load(Ordering::SeqCst) && !self.reported_death {
            self.reported_death = true;
            out.extend(stop_events(self.start.elapsed().as_secs_f64()));
        }
        out
    }
}

impl Drop for Monitor {
    fn drop(&mut self) { self.alive.store(false, Ordering::SeqCst); }
}

pub const MONITOR_DENIED: &str = "macOS 不让 Computer Live 监视键鼠（Drive 模式必须有办法让你随时喊停）。\
请打开「系统设置 → 隐私与安全性 → 输入监控」，为运行 ling 的程序（终端 App 或 ling 本身）打开开关，完全退出再重开后再试。";

fn run_tap(tx: std::sync::mpsc::Sender<UserEvent>, ready: std::sync::mpsc::Sender<Result<(), String>>, alive: Arc<AtomicBool>, start: Instant) {
    let disabled = Arc::new(AtomicBool::new(false));
    let disabled_cb = disabled.clone();
    let types = vec![
        CGEventType::KeyDown,
        CGEventType::KeyUp,
        CGEventType::LeftMouseDown,
        CGEventType::RightMouseDown,
        CGEventType::OtherMouseDown,
        CGEventType::LeftMouseUp,
        CGEventType::RightMouseUp,
        CGEventType::OtherMouseUp,
        CGEventType::MouseMoved,
        CGEventType::LeftMouseDragged,
        CGEventType::RightMouseDragged,
        CGEventType::OtherMouseDragged,
        CGEventType::ScrollWheel,
    ];
    let own_pid = std::process::id() as i64;
    let debug = std::env::var_os("LING_LIVE_DEBUG").is_some();
    let tap = CGEventTap::new(
        CGEventTapLocation::Session,
        CGEventTapPlacement::HeadInsertEventTap,
        CGEventTapOptions::ListenOnly,
        types,
        move |_proxy, ty, ev| {
            if matches!(ty, CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput) {
                disabled_cb.store(true, Ordering::SeqCst);
                return None;
            }
            let mut tag = ev.get_integer_value_field(FIELD_USER_DATA);
            // 标记有时到不了监听这一层：本进程自己发的也算自己的（不然自己按的回车会被当成用户插手）
            let pid = ev.get_integer_value_field(FIELD_SOURCE_PID);
            if pid == own_pid { tag = EVENT_TAG; }
            if debug && tag != EVENT_TAG { eprintln!("Computer Live 监视：用户事件 {ty:?} 键码 {} 来源进程 {pid}", ev.get_integer_value_field(FIELD_KEYCODE)); }
            let code = ev.get_integer_value_field(FIELD_KEYCODE);
            let repeat = ev.get_integer_value_field(FIELD_AUTOREPEAT) != 0;
            if let Some(u) = classify(ty, code, repeat, tag, start.elapsed().as_secs_f64()) {
                let _ = tx.send(u);
            }
            None
        },
    );
    let tap = match tap {
        Ok(t) => t,
        Err(()) => {
            let _ = ready.send(Err(MONITOR_DENIED.into()));
            return;
        }
    };
    let Ok(source) = tap.mach_port.create_runloop_source(0) else {
        let _ = ready.send(Err("建不了输入监视的运行循环源".into()));
        return;
    };
    let rl = CFRunLoop::get_current();
    // SAFETY: kCFRunLoopCommonModes 是系统常量
    rl.add_source(&source, unsafe { kCFRunLoopCommonModes });
    tap.enable();
    let _ = ready.send(Ok(()));
    while alive.load(Ordering::SeqCst) {
        // SAFETY: kCFRunLoopDefaultMode 是系统常量；每 0.5 秒醒一次看是否该收工
        let _ = CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, Duration::from_millis(500), false);
        // 系统嫌回调慢或被用户输入打断时会关掉 tap，再打开
        if disabled.swap(false, Ordering::SeqCst) {
            tap.enable();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(ty: CGEventType, code: i64, repeat: bool, tag: i64) -> Option<(UserEventKind, i64)> {
        classify(ty, code, repeat, tag, 1.0).map(|u| (u.kind, u.tag))
    }

    #[test]
    fn keys_mouse_and_scroll_map_to_user_events() {
        assert_eq!(kind(CGEventType::KeyDown, 53, false, 0), Some((UserEventKind::KeyDown { escape: true }, 0)));
        assert_eq!(kind(CGEventType::KeyDown, 0, false, 0), Some((UserEventKind::KeyDown { escape: false }, 0)));
        assert_eq!(kind(CGEventType::KeyUp, 53, false, 0), Some((UserEventKind::KeyUp, 0)));
        assert_eq!(kind(CGEventType::RightMouseDown, 0, false, 0).unwrap().0, UserEventKind::MouseDown);
        assert_eq!(kind(CGEventType::OtherMouseUp, 0, false, 0).unwrap().0, UserEventKind::MouseUp);
        assert_eq!(kind(CGEventType::LeftMouseDragged, 0, false, 0).unwrap().0, UserEventKind::MouseMove);
        assert_eq!(kind(CGEventType::MouseMoved, 0, false, 0).unwrap().0, UserEventKind::MouseMove);
        assert_eq!(kind(CGEventType::ScrollWheel, 0, false, 0).unwrap().0, UserEventKind::Scroll);
    }

    #[test]
    fn autorepeat_and_modifier_changes_are_not_reported() {
        // 长按 Esc 的自动重复不能算成「连按两下」
        assert_eq!(kind(CGEventType::KeyDown, 53, true, 0), None);
        assert_eq!(kind(CGEventType::FlagsChanged, 55, false, 0), None);
        assert_eq!(kind(CGEventType::Null, 0, false, 0), None);
    }

    #[test]
    fn our_own_tag_is_kept_and_any_other_value_is_the_users() {
        assert_eq!(kind(CGEventType::MouseMoved, 0, false, EVENT_TAG).unwrap().1, EVENT_TAG);
        assert_eq!(kind(CGEventType::MouseMoved, 0, false, 12345).unwrap().1, 0);
    }

    #[test]
    fn a_dead_monitor_thread_reports_a_stop_once() {
        let (_tx, rx) = channel();
        let mut m = Monitor {
            rx,
            alive: Arc::new(AtomicBool::new(true)),
            thread_done: Arc::new(AtomicBool::new(true)),
            reported_death: false,
            start: Instant::now(),
        };
        let first = m.drain();
        assert_eq!(first.len(), 2);
        assert!(first.iter().all(|e| e.kind == UserEventKind::KeyDown { escape: true }));
        assert!(m.drain().is_empty());
    }
}
