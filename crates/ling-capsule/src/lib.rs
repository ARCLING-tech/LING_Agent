//! Computer Live 的顶部胶囊：屏幕顶部两个胶囊。
//! - 上面：输入条，Computer Live 开着就一直在。默认在听，边说边出字，一句说完自动交出去、清空；
//!   也能点进去打字，回车发送。右边三条竖线跟着音量动，圆按钮只管麦克风（■ 正在听，点了暂停；麦克风图标 = 暂停中，点了接着听）。
//! - 下面：一个位置轮流显示「正在操作电脑…」和回话。回话按字数停 3 秒 + 每字 0.15 秒（最多 12 秒），
//!   下一句话发出也收起；要用户扫码、输验证码的一直留着。
//! - 默认在顶部正中，可以左右拖，松手吸到左、中、右，记住上次的位置。Computer Live 截屏时 Mac、Windows 排除它；
//!   Linux（X11）没法排除，给模型的说明里让它别管屏幕顶部的胶囊。
//! - 三端一样：窗口开好后先写一行 {"ready":true}，后台收到才算胶囊开起来了（才收起终端）。
//! - 只在点进输入条时拿键盘，回车后还给原来的窗口，免得 Computer Live 打字打进胶囊。
//!
//! 后台写进 stdin、胶囊写到 stdout 的格式见 ling-daemon 的 capsule.rs。stdin 关了就退出。

use serde_json::Value;
use std::{path::Path, time::Duration};

pub mod terminal;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
mod linux;

/// 窗口标题：截屏时按它把胶囊排除掉（ling-live 的 CAPSULE_TITLE 同一个字）
pub const TITLE: &str = "LING Capsule";

pub fn run(state: &Path) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    { macos::run(state) }
    #[cfg(windows)]
    { windows::run(state) }
    #[cfg(target_os = "linux")]
    { linux::run(state) }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    { let _ = state; anyhow::bail!("这个系统还没有顶部胶囊") }
}

/// 后台送来的一条
#[derive(Debug, PartialEq)]
pub enum Msg {
    Status(String),
    Heard(String),
    Partial(String),
    Level(f32),
    /// None = 麦克风好了；Some = 被占用或打不开，显示在输入条里
    Mic(Option<String>),
    /// 后台把麦克风设成暂停（true）或在听（false）：「直接做」开场先暂停，按钮显示成暂停
    Muted(bool),
    Reply { text: String, hold: bool },
}

pub fn parse(line: &str) -> Option<Msg> {
    let v: Value = serde_json::from_str(line).ok()?;
    let s = |k: &str| v[k].as_str().map(str::to_owned);
    if let Some(t) = s("reply") { return Some(Msg::Reply { text: t, hold: v["hold"].as_bool().unwrap_or(false) }); }
    if let Some(t) = s("status") { return Some(Msg::Status(t)); }
    if let Some(t) = s("heard") { return Some(Msg::Heard(t)); }
    if let Some(t) = s("partial") { return Some(Msg::Partial(t)); }
    if let Some(l) = v["level"].as_f64() { return Some(Msg::Level(l.clamp(0.0, 1.0) as f32)); }
    if v.get("mic").is_some() { return Some(Msg::Mic(s("mic"))); }
    if let Some(on) = v["muted"].as_bool() { return Some(Msg::Muted(on)); }
    None
}

/// 回话停多久：3 秒 + 每字 0.15 秒，最多 12 秒
pub fn reply_time(text: &str) -> Duration {
    Duration::from_secs_f64((3.0 + 0.15 * text.chars().count() as f64).min(12.0))
}

/// 吸附的三个位置
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Spot { Left, Center, Right }
impl Spot {
    pub fn name(self) -> &'static str { match self { Spot::Left => "left", Spot::Center => "center", Spot::Right => "right" } }
    pub fn from_name(s: &str) -> Spot { match s { "left" => Spot::Left, "right" => Spot::Right, _ => Spot::Center } }
    /// 胶囊左边的 x：屏幕可用区 [min, max]、胶囊宽 w、离边 margin
    pub fn x(self, min: f64, max: f64, w: f64, margin: f64) -> f64 {
        match self { Spot::Left => min + margin, Spot::Center => min + (max - min - w) / 2.0, Spot::Right => max - margin - w }
    }
    /// 松手时离哪个位置最近
    pub fn nearest(x: f64, min: f64, max: f64, w: f64, margin: f64) -> Spot {
        [Spot::Left, Spot::Center, Spot::Right].into_iter()
            .min_by(|a, b| (a.x(min, max, w, margin) - x).abs().total_cmp(&(b.x(min, max, w, margin) - x).abs()))
            .unwrap_or(Spot::Center)
    }
}

pub fn load_spot(state: &Path) -> Spot {
    std::fs::read_to_string(state).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["spot"].as_str().map(Spot::from_name)).unwrap_or(Spot::Center)
}
pub fn save_spot(state: &Path, spot: Spot) { let _ = std::fs::write(state, serde_json::json!({"spot":spot.name()}).to_string()); }

/// 三端共用的尺寸（点 / 逻辑像素）。
/// Linux 的 linux.py 里抄了同一组数，改这里要一起改。
pub mod size {
    pub const W: f64 = 360.0;
    pub const INPUT_H: f64 = 34.0;
    pub const GAP: f64 = 6.0;
    pub const TOP: f64 = 8.0;
    pub const MARGIN: f64 = 12.0;
    pub const BUTTON: f64 = 22.0;
    /// 按钮离右边
    pub const BUTTON_RIGHT: f64 = 6.0;
    /// 输入条的字离左边
    pub const TEXT_LEFT: f64 = 14.0;
    /// 字号：输入条、下面的回话、按钮图标
    pub const FONT: f64 = 12.0;
    pub const SMALL: f64 = 11.5;
    pub const ICON: f64 = 9.0;
    /// 音量条：根数、每根宽、间距（左边到左边）、最高、最矮，离按钮多远
    pub const BARS: usize = 5;
    pub const BAR_W: f64 = 2.0;
    pub const BAR_STEP: f64 = 3.5;
    pub const BAR_MAX: f64 = 13.0;
    pub const BAR_MIN: f64 = 3.0;
    pub const BARS_GAP: f64 = 8.0;
    /// 音量条整块宽
    pub const BARS_W: f64 = BAR_W + BAR_STEP * (BARS as f64 - 1.0);
    /// 下面回话条：左右内边距合计、上下内边距合计、最矮
    pub const SLOT_PAD_X: f64 = 24.0;
    pub const SLOT_PAD_Y: f64 = 12.0;
    pub const SLOT_MIN_H: f64 = 26.0;
}

/// 五根竖线的高度（0～1）：中间最高，两边低一点，跟着音量
pub fn bars(level: f32) -> [f64; size::BARS] {
    let l = level.clamp(0.0, 1.0) as f64;
    [0.5, 0.8, 1.0, 0.75, 0.45].map(|m| 0.25 + 0.75 * l * m)
}

/// 写一行给后台
pub fn emit(value: Value) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{value}");
    let _ = out.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_lines() {
        assert_eq!(parse(r#"{"reply":"好了","hold":false}"#), Some(Msg::Reply { text: "好了".into(), hold: false }));
        assert_eq!(parse(r#"{"mic":null}"#), Some(Msg::Mic(None)));
        assert_eq!(parse(r#"{"muted":true}"#), Some(Msg::Muted(true)));
        assert_eq!(parse(r#"{"mic":"麦克风被占用"}"#), Some(Msg::Mic(Some("麦克风被占用".into()))));
        assert_eq!(parse(r#"{"level":2}"#), Some(Msg::Level(1.0)));
        assert_eq!(parse("乱码"), None);
    }
    #[test]
    fn reply_time_caps() {
        assert_eq!(reply_time("好了"), Duration::from_secs_f64(3.3));
        assert_eq!(reply_time(&"字".repeat(200)), Duration::from_secs(12));
    }
    #[test]
    fn snaps_to_nearest() {
        assert_eq!(Spot::nearest(30.0, 0.0, 1440.0, 480.0, 12.0), Spot::Left);
        assert_eq!(Spot::nearest(500.0, 0.0, 1440.0, 480.0, 12.0), Spot::Center);
        assert_eq!(Spot::nearest(900.0, 0.0, 1440.0, 480.0, 12.0), Spot::Right);
        assert_eq!(Spot::Center.x(0.0, 1440.0, 480.0, 12.0), 480.0);
    }
}
