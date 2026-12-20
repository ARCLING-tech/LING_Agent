//! 打字改粘贴（Windows 胶水层用）：把一次要打的字拆成「粘贴的整段」和「回车 / Tab」，
//! 再判断这一段该不该粘贴。只是拆分和判断，不碰系统，哪个平台都能测。

/// 一段打字拆出来的一块
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Piece {
    /// 一整段字，走剪贴板粘贴
    Text(String),
    /// 换行（CRLF 算一个）当回车键按
    Return,
    /// Tab 当 Tab 键按
    Tab,
}

/// 跟 FreeFall 的 Windows 客户端一样：换行按回车、Tab 按 Tab 键，其余字整段粘贴
pub(crate) fn pieces(text: &str) -> Vec<Piece> {
    let mut out = Vec::new();
    let mut run = String::new();
    for ch in text.replace("\r\n", "\n").chars() {
        let key = match ch { '\n' | '\r' => Some(Piece::Return), '\t' => Some(Piece::Tab), _ => None };
        match key {
            Some(k) => {
                if !run.is_empty() { out.push(Piece::Text(std::mem::take(&mut run))); }
                out.push(k);
            }
            None => run.push(ch),
        }
    }
    if !run.is_empty() { out.push(Piece::Text(run)); }
    out
}

/// 记着上一段粘贴的字：模型紧接着又打同一段，多半是没粘进去（框不让粘贴），这回改回逐字打
#[derive(Default)]
pub(crate) struct PasteMemory { last: Option<String> }

impl PasteMemory {
    /// 这一段要不要粘贴；要粘贴就记下它
    pub(crate) fn should_paste(&mut self, text: &str) -> bool {
        if self.last.as_deref() == Some(text) { self.last = None; return false; }
        self.last = Some(text.to_string());
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_text_and_keys() {
        assert_eq!(pieces("凡人修仙传"), vec![Piece::Text("凡人修仙传".into())]);
        assert_eq!(pieces("bilibili.com\n"), vec![Piece::Text("bilibili.com".into()), Piece::Return]);
        assert_eq!(pieces("a\r\nb\tc"), vec![Piece::Text("a".into()), Piece::Return, Piece::Text("b".into()), Piece::Tab, Piece::Text("c".into())]);
        assert_eq!(pieces(""), vec![]);
    }

    #[test]
    fn same_text_twice_falls_back() {
        let mut m = PasteMemory::default();
        assert!(m.should_paste("凡人修仙传"));
        assert!(!m.should_paste("凡人修仙传"));
        assert!(m.should_paste("凡人修仙传"));
        assert!(m.should_paste("别的"));
    }
}
