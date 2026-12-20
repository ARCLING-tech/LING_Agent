//! 键名（决策端的 `press` 语法，macOS 写法）→ macOS 虚拟键码。纯函数，可单测。
//!
//! 对照上游 Swift 客户端的 `Keys.swift`：美式 ANSI 键位。字符键不跟当前输入法布局走
//! （AZERTY 等布局上 cmd+a 会按到别的键，Computer Live 先不处理，打字用 Unicode 路线不受影响）。

/// CGEventFlags 的原始位
pub const FLAG_SHIFT: u64 = 0x0002_0000;
pub const FLAG_CONTROL: u64 = 0x0004_0000;
pub const FLAG_OPTION: u64 = 0x0008_0000;
pub const FLAG_COMMAND: u64 = 0x0010_0000;
pub const FLAG_FN: u64 = 0x0080_0000;
/// 判断「用户按着修饰键」时看的位（不含 fn：方向键本身会带 fn 位）
pub const USER_MODIFIER_MASK: u64 = FLAG_SHIFT | FLAG_CONTROL | FLAG_OPTION | FLAG_COMMAND;

pub const ESCAPE_CODE: u16 = 53;

/// 一次按键：键码，加这个键本身要带的修饰位（比如 "+" 要带 shift）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stroke {
    pub code: u16,
    pub flags: u64,
    /// 修饰键本身：按下/松开要发 flagsChanged
    pub modifier: bool,
}

fn alias(k: &str) -> &str {
    match k {
        "command" | "meta" | "super" | "win" => "cmd",
        "alt" | "opt" => "option",
        "ctrl" | "ctl" => "control",
        "enter" | "ret" => "return",
        "esc" => "escape",
        "backspace" | "bksp" => "delete",
        "del" => "forwarddelete",
        "pgup" | "page_up" => "pageup",
        "pgdn" | "page_down" => "pagedown",
        "arrowleft" => "left",
        "arrowright" => "right",
        "arrowup" => "up",
        "arrowdown" => "down",
        "spacebar" => "space",
        "minus" => "-",
        "equal" | "equals" => "=",
        "comma" => ",",
        "period" => ".",
        "slash" => "/",
        "backslash" => "\\",
        "semicolon" => ";",
        "quote" => "'",
        "backtick" | "grave" => "`",
        "plus" => "+",
        other => other,
    }
}

fn named(k: &str) -> Option<(u16, u64)> {
    Some(match k {
        "return" => (36, 0),
        "tab" => (48, 0),
        "space" => (49, 0),
        "delete" => (51, 0),
        "escape" => (53, 0),
        "forwarddelete" => (117, 0),
        "home" => (115, 0),
        "end" => (119, 0),
        "pageup" => (116, 0),
        "pagedown" => (121, 0),
        "left" => (123, 0),
        "right" => (124, 0),
        "down" => (125, 0),
        "up" => (126, 0),
        "help" => (114, 0),
        "capslock" => (57, 0),
        "f1" => (122, 0),
        "f2" => (120, 0),
        "f3" => (99, 0),
        "f4" => (118, 0),
        "f5" => (96, 0),
        "f6" => (97, 0),
        "f7" => (98, 0),
        "f8" => (100, 0),
        "f9" => (101, 0),
        "f10" => (109, 0),
        "f11" => (103, 0),
        "f12" => (111, 0),
        "volumeup" => (72, 0),
        "volumedown" => (73, 0),
        "mute" => (74, 0),
        _ => return None,
    })
}

fn modifier(k: &str) -> Option<(u16, u64)> {
    Some(match k {
        "cmd" => (55, FLAG_COMMAND),
        "shift" => (56, FLAG_SHIFT),
        "option" => (58, FLAG_OPTION),
        "control" => (59, FLAG_CONTROL),
        "fn" => (63, FLAG_FN),
        "rightcmd" => (54, FLAG_COMMAND),
        "rightshift" => (60, FLAG_SHIFT),
        "rightoption" => (61, FLAG_OPTION),
        "rightcontrol" => (62, FLAG_CONTROL),
        _ => return None,
    })
}

fn ansi(c: char) -> Option<(u16, u64)> {
    Some(match c {
        'a' => (0, 0),
        's' => (1, 0),
        'd' => (2, 0),
        'f' => (3, 0),
        'h' => (4, 0),
        'g' => (5, 0),
        'z' => (6, 0),
        'x' => (7, 0),
        'c' => (8, 0),
        'v' => (9, 0),
        'b' => (11, 0),
        'q' => (12, 0),
        'w' => (13, 0),
        'e' => (14, 0),
        'r' => (15, 0),
        'y' => (16, 0),
        't' => (17, 0),
        'o' => (31, 0),
        'u' => (32, 0),
        'i' => (34, 0),
        'p' => (35, 0),
        'l' => (37, 0),
        'j' => (38, 0),
        'k' => (40, 0),
        'n' => (45, 0),
        'm' => (46, 0),
        '1' => (18, 0),
        '2' => (19, 0),
        '3' => (20, 0),
        '4' => (21, 0),
        '6' => (22, 0),
        '5' => (23, 0),
        '9' => (25, 0),
        '7' => (26, 0),
        '8' => (28, 0),
        '0' => (29, 0),
        '=' => (24, 0),
        '+' => (24, FLAG_SHIFT),
        '-' => (27, 0),
        ']' => (30, 0),
        '[' => (33, 0),
        '\'' => (39, 0),
        ';' => (41, 0),
        '\\' => (42, 0),
        ',' => (43, 0),
        '/' => (44, 0),
        '.' => (47, 0),
        '`' => (50, 0),
        _ => return None,
    })
}

/// 键名 → 一次按键。不认识的键给 `bad_command` 开头的原因，决策端会据此换办法。
pub fn resolve(key: &str) -> Result<Stroke, String> {
    let raw = key.trim();
    let lower = raw.to_lowercase();
    let k = alias(&lower);
    if let Some((code, flags)) = modifier(k) {
        return Ok(Stroke { code, flags, modifier: true });
    }
    if let Some((code, flags)) = named(k) {
        return Ok(Stroke { code, flags, modifier: false });
    }
    let mut chars = k.chars();
    if let (Some(c), None) = (chars.next(), chars.next())
        && let Some((code, flags)) = ansi(c)
    {
        // 大写字母 = shift + 小写键
        let upper = raw.chars().next().is_some_and(|r| r.is_uppercase());
        return Ok(Stroke { code, flags: if upper { flags | FLAG_SHIFT } else { flags }, modifier: false });
    }
    Err(format!("bad_command: unsupported macOS key: {key}"))
}

/// 滚轮：`PlannedEvent::Scroll` 的行数已经是 CGEvent 的符号（正 = 向上/向左），原样交给系统，
/// 但单次事件的行数限制在 ±100，免得一条超大滚动把页面甩飞。
pub fn clamp_lines(lines: i64) -> i32 {
    lines.clamp(-100, 100) as i32
}

/// 把一段文字切成每份不超过 `max_units` 个 UTF-16 单元的块（Unicode 键盘事件单次有长度上限），
/// 不把一个代理对（emoji 等）切成两半。
pub fn utf16_chunks(text: &str, max_units: usize) -> Vec<Vec<u16>> {
    let mut out: Vec<Vec<u16>> = Vec::new();
    let mut cur: Vec<u16> = Vec::new();
    let mut buf = [0u16; 2];
    for c in text.chars() {
        let units = c.encode_utf16(&mut buf);
        if !cur.is_empty() && cur.len() + units.len() > max_units {
            out.push(std::mem::take(&mut cur));
        }
        cur.extend_from_slice(units);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_aliases_and_modifiers() {
        assert_eq!(resolve("Return").unwrap().code, 36);
        assert_eq!(resolve("enter").unwrap().code, 36);
        assert_eq!(resolve("delete").unwrap().code, 51, "macOS 的 delete 是退格");
        assert_eq!(resolve("forwarddelete").unwrap().code, 117);
        assert_eq!(resolve("esc").unwrap().code, ESCAPE_CODE);
        let cmd = resolve("cmd").unwrap();
        assert_eq!((cmd.code, cmd.flags, cmd.modifier), (55, FLAG_COMMAND, true));
        assert_eq!(resolve("win").unwrap(), cmd, "win / super 都当 cmd");
        assert_eq!(resolve("ctrl").unwrap().flags, FLAG_CONTROL);
        assert_eq!(resolve("rightoption").unwrap().code, 61);
        assert_eq!(resolve("f12").unwrap().code, 111);
        assert!(resolve("f13").is_err());
        assert!(resolve("hyper").unwrap_err().starts_with("bad_command"));
    }

    #[test]
    fn characters_use_the_ansi_positions() {
        assert_eq!(resolve("a").unwrap(), Stroke { code: 0, flags: 0, modifier: false });
        assert_eq!(resolve("A").unwrap().flags, FLAG_SHIFT);
        assert_eq!(resolve("+").unwrap(), Stroke { code: 24, flags: FLAG_SHIFT, modifier: false });
        assert_eq!(resolve("plus").unwrap().code, 24);
        assert_eq!(resolve("/").unwrap().code, 44);
        assert_eq!(resolve("0").unwrap().code, 29);
        assert!(resolve("é").is_err());
    }

    #[test]
    fn scroll_and_text_chunking() {
        assert_eq!(clamp_lines(5), 5);
        assert_eq!(clamp_lines(-1000), -100);
        assert_eq!(utf16_chunks("", 20), Vec::<Vec<u16>>::new());
        let chunks = utf16_chunks("abcdef", 4);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 4);
        // 😀 占两个 UTF-16 单元，不能被切开
        let chunks = utf16_chunks("abc😀d", 4);
        assert_eq!(chunks.iter().map(|c| c.len()).collect::<Vec<_>>(), vec![3, 3]);
        assert_eq!(String::from_utf16(&chunks[1]).unwrap(), "😀d");
    }

    #[test]
    fn user_modifier_mask_leaves_out_fn() {
        assert_eq!(USER_MODIFIER_MASK & FLAG_FN, 0);
        assert_ne!(USER_MODIFIER_MASK & FLAG_COMMAND, 0);
    }
}
