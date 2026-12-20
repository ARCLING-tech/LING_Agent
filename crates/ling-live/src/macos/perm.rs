//! macOS 的三项隐私权限：屏幕录制（看屏幕）、辅助功能（发键鼠事件、读界面树）、输入监控（发现用户动了鼠标键盘并让出）。
//! 缺哪项就用中文说清楚去「系统设置 → 隐私与安全性」给哪个程序开什么。

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGPreflightListenEventAccess() -> bool;
    fn CGRequestListenEventAccess() -> bool;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    /// 辅助功能
    Accessibility,
    /// 屏幕录制
    ScreenRecording,
    /// 输入监控
    InputMonitoring,
}

impl Need {
    fn line(self) -> &'static str {
        match self {
            Need::Accessibility => "「辅助功能」（让 LING 能点鼠标、敲键盘、读界面）",
            Need::ScreenRecording => "「屏幕录制」（让 LING 能看到屏幕；macOS 叫「屏幕与系统音频录制」）",
            Need::InputMonitoring => "「输入监控」（你一动鼠标或键盘LING 就让出，Esc 按两下全部停下）",
        }
    }
}

/// 三项权限现在的状态
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status {
    pub accessibility: bool,
    pub screen_recording: bool,
    pub input_monitoring: bool,
}

pub fn status() -> Status {
    Status {
        accessibility: platform_macos::permissions::status::accessibility_granted(),
        // SAFETY: 只读系统状态的 C 函数
        screen_recording: unsafe { CGPreflightScreenCaptureAccess() },
        input_monitoring: unsafe { CGPreflightListenEventAccess() },
    }
}

/// 缺的项，按「先辅助功能、再屏幕录制、再输入监控」排（系统一次只弹一个框，也按这个顺序请求）
pub fn missing(s: Status) -> Vec<Need> {
    let mut v = Vec::new();
    if !s.accessibility { v.push(Need::Accessibility); }
    if !s.screen_recording { v.push(Need::ScreenRecording); }
    if !s.input_monitoring { v.push(Need::InputMonitoring); }
    v
}

/// 缺权限时给用户看的中文说明
pub fn message(missing: &[Need]) -> String {
    let list: Vec<String> = missing.iter().map(|n| format!("  · {}", n.line())).collect();
    format!(
        "macOS 还没给 Computer Live 开权限，缺：\n{}\n请打开「系统设置 → 隐私与安全性」，在上面每一项里为【运行 ling 的程序】打开开关：\
         在终端里跑 ling 就是那个终端 App（Terminal、iTerm、Ghostty、VS Code 等），作为后台服务跑就是 ling 本身；列表里没有就点「+」添加。\
         开完后要把那个程序完全退出再重新打开（屏幕录制尤其如此），然后再试。",
        list.join("\n")
    )
}

/// 开工前检查：缺就请求第一项（弹系统授权框，让这个程序出现在设置列表里），然后返回中文错误
pub fn ensure() -> Result<(), String> {
    let gaps = missing(status());
    let Some(first) = gaps.first().copied() else { return Ok(()) };
    match first {
        Need::Accessibility => { platform_macos::permissions::status::request_accessibility(); }
        Need::ScreenRecording => { platform_macos::permissions::status::request_screen_recording(); }
        // SAFETY: 弹授权框的 C 函数
        Need::InputMonitoring => { unsafe { CGRequestListenEventAccess() }; }
    }
    Err(message(&gaps))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_follows_the_request_order() {
        let none = Status { accessibility: false, screen_recording: false, input_monitoring: false };
        assert_eq!(missing(none), vec![Need::Accessibility, Need::ScreenRecording, Need::InputMonitoring]);
        let all = Status { accessibility: true, screen_recording: true, input_monitoring: true };
        assert!(missing(all).is_empty());
        let only_screen = Status { screen_recording: false, ..all };
        assert_eq!(missing(only_screen), vec![Need::ScreenRecording]);
    }

    #[test]
    fn message_names_the_settings_path_and_each_missing_item() {
        let text = message(&[Need::ScreenRecording, Need::InputMonitoring]);
        assert!(text.contains("系统设置 → 隐私与安全性"));
        assert!(text.contains("屏幕录制") && text.contains("输入监控"));
        assert!(!text.contains("「辅助功能」"), "没缺的不列");
        assert!(text.contains("完全退出再重新打开"));
    }
}
