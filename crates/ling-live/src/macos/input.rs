//! Drive 模式的键鼠：CGEvent 发到 HID 事件流（真实移动鼠标、发给前台窗口）。
//!
//! - 每个事件的 eventSourceUserData 都写 `EVENT_TAG`，监视（monitor.rs）据此认出是 Computer Live 自己发的。
//! - 坐标是全局点（左上角为原点，主屏原点就是 (0,0)），和 CGEvent 的坐标系一致，不用再换算。
//! - 修饰键（cmd/shift/option/control）按下时发 flagsChanged，并让之后的键鼠事件带上这些位；
//!   `hold` 住的键和鼠标键记在 `Held` 里，Esc 两下/被用户接管/出错/收工时全部松开。
//! - 用户此刻按着修饰键时拒绝开始（和 Linux 同一规则）：否则 cmd+c 会变成 cmd+shift+c。
//! - Background 模式（不抢鼠标）在 macOS 上这一版没做，明确报错让决策端换 Drive。

use std::time::{Duration, Instant};

use core_graphics::{
    event::{CGEvent, CGEventTapLocation, CGEventType, CGMouseButton, EventField, ScrollEventUnit},
    event_source::{CGEventSource, CGEventSourceStateID},
    geometry::CGPoint,
};
use freefall_client_core::{
    backend::Input,
    lines::Button,
    plan::{Held, PlannedEvent},
    privacy::TargetBinding,
    protocol::Mode,
    safety::EVENT_TAG,
};

use super::{keys, monitor::FIELD_USER_DATA};

const FLAGS_CHANGED: CGEventType = CGEventType::FlagsChanged;

/// 点击计数：同一个键，500 毫秒内、5 点以内再按下，算连击（双击、三击）
#[derive(Debug, Default)]
pub struct ClickTracker {
    last: Option<(Button, f64, f64, Instant)>,
    count: i64,
}

impl ClickTracker {
    const WINDOW: Duration = Duration::from_millis(500);
    const SLOP: f64 = 5.0;

    pub fn press(&mut self, button: Button, x: f64, y: f64, now: Instant) -> i64 {
        let again = self.last.is_some_and(|(b, lx, ly, t)| {
            b == button && now.saturating_duration_since(t) <= Self::WINDOW && (x - lx).abs() <= Self::SLOP && (y - ly).abs() <= Self::SLOP
        });
        self.count = if again { self.count + 1 } else { 1 };
        self.last = Some((button, x, y, now));
        self.count
    }
}

fn mouse_types(b: Button) -> (CGEventType, CGEventType, CGEventType, CGMouseButton) {
    match b {
        Button::Left => (CGEventType::LeftMouseDown, CGEventType::LeftMouseUp, CGEventType::LeftMouseDragged, CGMouseButton::Left),
        Button::Right => (CGEventType::RightMouseDown, CGEventType::RightMouseUp, CGEventType::RightMouseDragged, CGMouseButton::Right),
        Button::Middle => (CGEventType::OtherMouseDown, CGEventType::OtherMouseUp, CGEventType::OtherMouseDragged, CGMouseButton::Center),
    }
}

/// 移动事件的类型：有按着的键就是拖动（按下的那个键的 Dragged），没有就是普通移动
pub fn move_type(held: Option<Button>) -> (CGEventType, CGMouseButton) {
    match held {
        Some(b) => {
            let (_, _, drag, cg) = mouse_types(b);
            (drag, cg)
        }
        None => (CGEventType::MouseMoved, CGMouseButton::Left),
    }
}

/// 给每个事件打上 Computer Live 的标记
fn tag(ev: &CGEvent, flags: u64) {
    ev.set_integer_value_field(FIELD_USER_DATA, EVENT_TAG);
    ev.set_flags(core_graphics::event::CGEventFlags::from_bits_retain(flags));
}

unsafe extern "C" {
    /// 0 = 综合会话状态，1 = 硬件（HID）状态
    fn CGEventSourceFlagsState(state_id: i32) -> u64;
}

/// 用户按着、而 Computer Live 自己没按的修饰键位。`mine` 是 Computer Live 按着的位。
pub fn user_modifiers(system_flags: u64, mine: u64) -> u64 {
    system_flags & keys::USER_MODIFIER_MASK & !mine
}

const MOVE_SETTLE: Duration = Duration::from_millis(6);
const BUTTON_SETTLE: Duration = Duration::from_millis(12);

pub struct MacInput {
    source: CGEventSource,
    held: Held,
    /// Computer Live 按着的修饰键位
    mods: u64,
    point: Option<CGPoint>,
    clicks: ClickTracker,
    /// 最近一次按下对应的点击计数，松开时用同一个
    down_count: i64,
}

impl MacInput {
    pub fn new() -> Result<MacInput, String> {
        let source = CGEventSource::new(CGEventSourceStateID::Private).map_err(|()| "建不了 CGEventSource".to_string())?;
        Ok(MacInput { source, held: Held::default(), mods: 0, point: None, clicks: ClickTracker::default(), down_count: 1 })
    }

    fn first_held_button(&self) -> Option<Button> {
        self.held.names().iter().find_map(|n| freefall_client_core::plan::mouse_button(n))
    }

    fn pointer(&self) -> CGPoint {
        self.point.unwrap_or_else(|| {
            CGEvent::new(self.source.clone()).map(|e| e.location()).unwrap_or(CGPoint::new(0.0, 0.0))
        })
    }

    fn post_one(&mut self, e: &PlannedEvent) -> Result<(), String> {
        let create = |what: &str| format!("bad_command: could not create {what} event");
        match e {
            PlannedEvent::MouseMove { x, y } => {
                let p = CGPoint::new(*x, *y);
                let (ty, button) = move_type(self.first_held_button());
                let ev = CGEvent::new_mouse_event(self.source.clone(), ty, p, button).map_err(|()| create("mouse move"))?;
                tag(&ev, self.mods);
                ev.post(CGEventTapLocation::HID);
                self.point = Some(p);
                std::thread::sleep(MOVE_SETTLE);
            }
            PlannedEvent::MouseDown { button } => {
                let p = self.pointer();
                let (down, _, _, cg) = mouse_types(*button);
                let ev = CGEvent::new_mouse_event(self.source.clone(), down, p, cg).map_err(|()| create("mouse down"))?;
                self.down_count = self.clicks.press(*button, p.x, p.y, Instant::now());
                ev.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, self.down_count);
                tag(&ev, self.mods);
                ev.post(CGEventTapLocation::HID);
                std::thread::sleep(BUTTON_SETTLE);
            }
            PlannedEvent::MouseUp { button } => {
                let p = self.pointer();
                let (_, up, _, cg) = mouse_types(*button);
                let ev = CGEvent::new_mouse_event(self.source.clone(), up, p, cg).map_err(|()| create("mouse up"))?;
                ev.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, self.down_count);
                tag(&ev, self.mods);
                ev.post(CGEventTapLocation::HID);
                std::thread::sleep(BUTTON_SETTLE);
            }
            PlannedEvent::Scroll { dx, dy } => {
                let ev = CGEvent::new_scroll_event(self.source.clone(), ScrollEventUnit::LINE, 2, keys::clamp_lines(*dy), keys::clamp_lines(*dx), 0)
                    .map_err(|()| create("scroll"))?;
                tag(&ev, self.mods);
                ev.post(CGEventTapLocation::HID);
            }
            PlannedEvent::KeyDown { key } => self.key(key, true)?,
            PlannedEvent::KeyUp { key } => self.key(key, false)?,
            PlannedEvent::Unicode { text } => {
                for chunk in keys::utf16_chunks(text, 20) {
                    for down in [true, false] {
                        let ev = CGEvent::new_keyboard_event(self.source.clone(), 0, down).map_err(|()| create("text"))?;
                        ev.set_string_from_utf16_unchecked(&chunk);
                        tag(&ev, self.mods);
                        ev.post(CGEventTapLocation::HID);
                    }
                    std::thread::sleep(Duration::from_millis(4));
                }
            }
            PlannedEvent::Sleep { ms } => std::thread::sleep(Duration::from_millis(*ms)),
        }
        Ok(())
    }

    fn key(&mut self, name: &str, down: bool) -> Result<(), String> {
        let s = keys::resolve(name)?;
        let ev = CGEvent::new_keyboard_event(self.source.clone(), s.code, down).map_err(|()| "bad_command: could not create key event".to_string())?;
        if s.modifier {
            // 修饰键：更新 Computer Live 按着的位，发 flagsChanged
            if down { self.mods |= s.flags } else { self.mods &= !s.flags }
            ev.set_type(FLAGS_CHANGED);
            tag(&ev, self.mods);
        } else {
            tag(&ev, self.mods | s.flags);
        }
        ev.post(CGEventTapLocation::HID);
        std::thread::sleep(Duration::from_millis(2));
        Ok(())
    }

    fn post_all(&mut self, events: &[PlannedEvent]) -> Vec<String> {
        let mut errors = Vec::new();
        for e in events {
            match self.post_one(e) {
                Ok(()) => self.held.apply(e),
                Err(why) => errors.push(why),
            }
        }
        errors
    }

    /// 松开 `events` 里的东西，清空记录；返回松开的名字
    fn let_go_with(&mut self, events: Vec<PlannedEvent>) -> Result<Vec<String>, String> {
        let names = self.held.names();
        let errors = self.post_all(&events);
        self.held.clear();
        self.mods = 0;
        if errors.is_empty() { Ok(names) } else { Err(errors.join("; ")) }
    }
}

impl Input for MacInput {
    fn name(&self) -> &'static str { "cgevent" }

    fn post(&mut self, events: &[PlannedEvent], mode: Mode, _target: Option<TargetBinding>) -> Result<&'static str, String> {
        match mode {
            Mode::Drive => {}
            Mode::Background => {
                return Err("bad_command: background mode is not available on macOS in LING yet; use drive mode".into());
            }
            Mode::DryRun | Mode::Guide => return Err("bad_command: this mode posts nothing".into()),
        }
        // SAFETY: 只读硬件修饰键状态
        let system = unsafe { CGEventSourceFlagsState(1) };
        if user_modifiers(system, self.mods) != 0 {
            return Err("bad_command: the user holds a modifier key".into());
        }
        for e in events {
            if let Err(why) = self.post_one(e) {
                let _ = self.release_all();
                return Err(why);
            }
            self.held.apply(e);
        }
        Ok("hid-events")
    }

    fn held(&self) -> Vec<String> { self.held.names() }

    fn release_all(&mut self) -> Result<Vec<String>, String> {
        let events = self.held.release_events();
        self.let_go_with(events)
    }

    fn let_go(&mut self) -> Result<Vec<String>, String> {
        let events = self.held.let_go_events();
        self.let_go_with(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clicks_in_a_row_count_up_and_far_or_slow_ones_start_over() {
        let mut c = ClickTracker::default();
        let t0 = Instant::now();
        assert_eq!(c.press(Button::Left, 100.0, 100.0, t0), 1);
        assert_eq!(c.press(Button::Left, 101.0, 99.0, t0 + Duration::from_millis(120)), 2, "双击");
        assert_eq!(c.press(Button::Left, 101.0, 99.0, t0 + Duration::from_millis(240)), 3, "三击");
        assert_eq!(c.press(Button::Left, 300.0, 100.0, t0 + Duration::from_millis(300)), 1, "挪远了");
        assert_eq!(c.press(Button::Right, 300.0, 100.0, t0 + Duration::from_millis(350)), 1, "换了键");
        assert_eq!(c.press(Button::Right, 300.0, 100.0, t0 + Duration::from_millis(1200)), 1, "太慢");
    }

    #[test]
    fn a_held_button_turns_moves_into_drags() {
        assert!(matches!(move_type(None).0, CGEventType::MouseMoved));
        assert!(matches!(move_type(Some(Button::Left)).0, CGEventType::LeftMouseDragged));
        assert!(matches!(move_type(Some(Button::Right)).0, CGEventType::RightMouseDragged));
        let (ty, button) = move_type(Some(Button::Middle));
        assert!(matches!(ty, CGEventType::OtherMouseDragged) && matches!(button, CGMouseButton::Center));
    }

    #[test]
    fn only_the_users_modifiers_count() {
        let both = keys::FLAG_COMMAND | keys::FLAG_SHIFT;
        assert_eq!(user_modifiers(0, 0), 0);
        assert_eq!(user_modifiers(keys::FLAG_COMMAND, 0), keys::FLAG_COMMAND);
        assert_eq!(user_modifiers(keys::FLAG_COMMAND, keys::FLAG_COMMAND), 0, "Computer Live 自己按着的 cmd 不算");
        assert_eq!(user_modifiers(both, keys::FLAG_COMMAND), keys::FLAG_SHIFT);
        assert_eq!(user_modifiers(keys::FLAG_FN, 0), 0, "fn 位不算（方向键自带）");
    }

    #[test]
    fn modes_other_than_drive_post_nothing() {
        // 不碰真桌面：只建事件源，不发事件
        let mut input = MacInput::new().expect("事件源");
        let ev = [PlannedEvent::Sleep { ms: 0 }];
        assert!(input.post(&ev, Mode::Background, None).unwrap_err().contains("background mode"));
        assert!(input.post(&ev, Mode::DryRun, None).unwrap_err().contains("posts nothing"));
        assert!(input.post(&ev, Mode::Guide, None).is_err());
        assert!(input.held().is_empty());
        assert_eq!(input.release_all().unwrap(), Vec::<String>::new());
        assert_eq!(input.name(), "cgevent");
    }
}
