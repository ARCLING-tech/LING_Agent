//! 子任务页：聊天里打 /tasks 进来。
//! 第一层是列表（↑↓ 选、回车进、Esc 回聊天），第二层是某个子任务自己的页面：
//! 计划、一步步在干什么（实时）、结果；它在等回答时直接在这页打字回答，平时打字是补充交代；Ctrl+X 两下取消它。
use chrono::{Local, TimeZone, Utc};
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind};
use crossterm::style::{Color, ContentStyle, Stylize};
use serde_json::Value;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;
use crate::{markdown, rich::{self, Line}};

pub enum Action { Back, Open(String), Steer(String, String), Cancel(String) }

pub struct TasksView {
    pub list: Vec<Value>,
    selected: usize,
    pub page: Option<Page>,
    note: String,
}
pub struct Page { pub id: String, pub task: Value, steps: Vec<Value>, scroll: usize, input: String, cursor: usize, cancel_armed: bool }

fn active(state: &str) -> bool { matches!(state, "queued" | "running" | "waiting_user") }
fn id_number(t: &Value) -> i64 { t["id"].as_str().and_then(|s| s.strip_prefix('t')).and_then(|n| n.parse().ok()).unwrap_or(0) }
fn mark(state: &str) -> &'static str {
    match state { "running" => "●", "queued" => "○", "waiting_user" => "?", "done" => "✓", "cancelled" => "×", _ => "!" }
}
fn label(state: &str) -> &'static str {
    match state { "queued" => "排队", "running" => "进行中", "waiting_user" => "等你回答", "done" => "已完成", "failed" => "失败", "cancelled" => "已取消", "timeout" => "超时", "interrupted" => "被打断", _ => "未知" }
}
fn color(state: &str) -> ContentStyle {
    let s = ContentStyle::new();
    match state { "running" => s.with(Color::Green), "waiting_user" => s.with(Color::Yellow).bold(), "done" => s.with(Color::DarkGrey), "queued" => s, _ => s.with(Color::Red) }
}
fn grey() -> ContentStyle { ContentStyle::new().with(Color::DarkGrey) }
fn elapsed(secs: i64) -> String {
    let secs = secs.max(0);
    if secs < 60 { format!("{secs}秒") } else if secs < 3600 { format!("{}分{}秒", secs / 60, secs % 60) } else { format!("{}小时{}分", secs / 3600, secs % 3600 / 60) }
}
/// 「进行中 1分20秒」「已完成 18:40」
fn when(t: &Value) -> String {
    let state = t["state"].as_str().unwrap_or_default();
    let now = Utc::now().timestamp();
    if active(state) {
        let from = t["started_at"].as_i64().unwrap_or_else(|| t["created_at"].as_i64().unwrap_or(now));
        format!("{} {}", label(state), elapsed(now - from))
    } else {
        let end = t["ended_at"].as_i64().and_then(|e| Local.timestamp_opt(e, 0).single()).map(|d| d.format("%H:%M").to_string()).unwrap_or_default();
        format!("{} {end}", label(state))
    }
}
fn is_today(t: &Value) -> bool {
    let at = t["ended_at"].as_i64().or(t["created_at"].as_i64()).unwrap_or(0);
    Local.timestamp_opt(at, 0).single().is_some_and(|d| d.date_naive() == Local::now().date_naive())
}

impl TasksView {
    /// 列表：在跑的、等回答的排前面，再是今天结束的（新的在上）
    pub fn new(all: &[Value]) -> Self {
        let mut v = Self { list: Vec::new(), selected: 0, page: None, note: String::new() };
        v.set_list(all);
        v
    }
    pub fn set_list(&mut self, all: &[Value]) {
        let keep = self.list.get(self.selected).and_then(|t| t["id"].as_str()).map(str::to_owned);
        let mut list: Vec<Value> = all.iter().filter(|t| active(t["state"].as_str().unwrap_or_default()) || is_today(t)).cloned().collect();
        list.sort_by_key(|t| (!active(t["state"].as_str().unwrap_or_default()), t["state"] != "waiting_user", -id_number(t)));
        self.list = list;
        self.selected = keep.and_then(|id| self.list.iter().position(|t| t["id"] == id.as_str())).unwrap_or(0).min(self.list.len().saturating_sub(1));
    }
    /// 后台推来的一个子任务变化：更新列表那行；正开着它的页面就更新页面顶部
    pub fn update(&mut self, task: &Value) {
        let mut all = self.list.clone();
        match all.iter_mut().find(|t| t["id"] == task["id"]) { Some(t) => *t = task.clone(), None => all.push(task.clone()) }
        self.set_list(&all);
        if let Some(page) = self.page.as_mut() && page.task["id"] == task["id"] {
            // 它结束了：输入框收起，「已发给」这类提示也清掉
            if !active(task["state"].as_str().unwrap_or_default()) { self.note.clear(); page.input.clear(); page.cursor = 0; }
            page.task = task.clone();
        }
    }
    pub fn open(&mut self, id: &str, data: &Value) {
        let task = data["task"].clone();
        let steps = data["steps"].as_array().cloned().unwrap_or_default();
        match self.page.as_mut() {
            Some(p) if p.id == id => { p.task = task; p.steps = steps; }
            _ => self.page = Some(Page { id: id.into(), task, steps, scroll: 0, input: String::new(), cursor: 0, cancel_armed: false }),
        }
    }
    pub fn notice(&mut self, text: &str) { self.note = text.into(); }

    pub fn input(&mut self, event: Event, height: usize) -> Option<Action> {
        if let Some(page) = self.page.as_mut() {
            let action = page.input(event, height, &mut self.note);
            if matches!(action, Some(Action::Back)) { self.page = None; self.note.clear(); return None; }
            return action;
        }
        let Event::Key(key) = event else {
            if let Event::Mouse(m) = event {
                match m.kind { MouseEventKind::ScrollUp => self.selected = self.selected.saturating_sub(1), MouseEventKind::ScrollDown => self.selected = (self.selected + 1).min(self.list.len().saturating_sub(1)), _ => {} }
            }
            return None;
        };
        if key.kind == KeyEventKind::Release { return None; }
        match key.code {
            KeyCode::Esc => return Some(Action::Back),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return Some(Action::Back),
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.selected = (self.selected + 1).min(self.list.len().saturating_sub(1)),
            KeyCode::Enter => if let Some(id) = self.list.get(self.selected).and_then(|t| t["id"].as_str()) { return Some(Action::Open(id.to_owned())); },
            _ => {}
        }
        None
    }

    pub fn frame(&mut self, width: usize, height: usize) -> (Vec<Line>, Option<(u16, u16)>) {
        let inner = width.saturating_sub(4).max(1);
        let rule = Line::from(format!("  {}", "─".repeat(inner)));
        if let Some(page) = self.page.as_mut() { return page.frame(width, height, &rule, &self.note); }
        let mut frame = vec![Line::default(), title_line("子任务", "↑↓ 选择 · 回车进入 · Esc 返回聊天", inner), rule.clone(), Line::default()];
        if self.list.is_empty() { frame.push(Line::from("  今天还没有子任务。")); }
        for (i, t) in self.list.iter().enumerate() {
            let state = t["state"].as_str().unwrap_or_default();
            let mut line = Line::from(if i == self.selected { "  › " } else { "    " });
            line.push(mark(state), color(state));
            line.push(&format!(" {} {}", t["id"].as_str().unwrap_or_default(), t["title"].as_str().unwrap_or_default()), if i == self.selected { ContentStyle::new().bold() } else { ContentStyle::new() });
            line.push("   ", ContentStyle::new());
            line.push(&when(t), color(state));
            if state != "waiting_user" && let Some(a) = t["activity"].as_str().filter(|a| !a.is_empty() && active(state)) { line.push(&format!(" · {a}"), grey()); }
            frame.push(line);
        }
        if !self.note.is_empty() { frame.push(Line::default()); frame.push(Line::from(format!("  {}", self.note))); }
        frame.resize(height, Line::default());
        frame.truncate(height);
        (frame.into_iter().map(|l| rich::clip(&l, width.saturating_sub(1))).collect(), None)
    }
}

fn title_line(title: &str, keys: &str, inner: usize) -> Line {
    let mut line = Line::from("  ");
    line.push(title, ContentStyle::new().bold());
    let gap = inner.saturating_sub(UnicodeWidthStr::width(title) + UnicodeWidthStr::width(keys)).max(2);
    line.push(&" ".repeat(gap), ContentStyle::new());
    line.push(keys, grey());
    line
}

impl Page {
    fn live(&self) -> bool { active(self.task["state"].as_str().unwrap_or_default()) }
    fn input(&mut self, event: Event, height: usize, note: &mut String) -> Option<Action> {
        match event {
            Event::Paste(text) => self.insert(&text),
            Event::Mouse(m) => match m.kind { MouseEventKind::ScrollUp => self.scroll += 3, MouseEventKind::ScrollDown => self.scroll = self.scroll.saturating_sub(3), _ => {} },
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let control = key.modifiers.contains(KeyModifiers::CONTROL);
                if !(control && key.code == KeyCode::Char('x')) && self.cancel_armed { self.cancel_armed = false; note.clear(); }
                match key.code {
                    KeyCode::Esc if self.scroll > 0 => self.scroll = 0,
                    KeyCode::Esc => return Some(Action::Back),
                    KeyCode::Char('c') if control => return Some(Action::Back),
                    KeyCode::Char('x') if control && self.live() => {
                        if self.cancel_armed { self.cancel_armed = false; note.clear(); return Some(Action::Cancel(self.id.clone())); }
                        self.cancel_armed = true; *note = format!("再按一次 Ctrl+X 取消 {}", self.id);
                    }
                    KeyCode::Char('u') if control => { self.input.clear(); self.cursor = 0; }
                    KeyCode::Char(c) if !control && !key.modifiers.contains(KeyModifiers::SUPER) && self.live() => self.insert(&c.to_string()),
                    KeyCode::Enter if key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) => self.insert("\n"),
                    KeyCode::Enter => {
                        if self.input.trim().is_empty() || !self.live() { return None; }
                        let text = std::mem::take(&mut self.input); self.cursor = 0; self.scroll = 0;
                        return Some(Action::Steer(self.id.clone(), text));
                    }
                    KeyCode::Backspace => { let start = self.input[..self.cursor].grapheme_indices(true).last().map_or(0, |(i, _)| i); self.input.drain(start..self.cursor); self.cursor = start; }
                    KeyCode::Left => self.cursor = self.input[..self.cursor].grapheme_indices(true).last().map_or(0, |(i, _)| i),
                    KeyCode::Right => self.cursor += self.input[self.cursor..].graphemes(true).next().map_or(0, str::len),
                    KeyCode::Up | KeyCode::PageUp => self.scroll += if key.code == KeyCode::Up { 1 } else { height / 2 },
                    KeyCode::Down | KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(if key.code == KeyCode::Down { 1 } else { height / 2 }),
                    _ => {}
                }
            }
            _ => {}
        }
        None
    }
    fn insert(&mut self, text: &str) {
        if !self.live() { return; }
        let text: String = text.replace("\r\n", "\n").replace('\r', "\n").chars().filter(|c| !c.is_control() || *c == '\n').collect();
        self.input.insert_str(self.cursor, &text); self.cursor += text.len();
    }

    fn frame(&mut self, width: usize, height: usize, rule: &Line, note: &str) -> (Vec<Line>, Option<(u16, u16)>) {
        let inner = width.saturating_sub(4).max(1);
        let t = &self.task;
        let state = t["state"].as_str().unwrap_or_default();
        let keys = if self.live() { "Esc 返回列表 · Ctrl+X 取消" } else { "Esc 返回列表" };
        let mut head = vec![Line::default()];
        let mut title = Line::from("  ");
        title.push(mark(state), color(state));
        title.push(&format!(" {} {}", self.id, t["title"].as_str().unwrap_or_default()), ContentStyle::new().bold());
        head.push(rich::clip(&title, inner.saturating_sub(UnicodeWidthStr::width(keys) + 2) + 2));
        let pad = (inner + 2).saturating_sub(head[1].width() + UnicodeWidthStr::width(keys));
        head[1].push(&" ".repeat(pad), ContentStyle::new());
        head[1].push(keys, grey());
        let mut sub = Line::from("  ");
        sub.push(&when(t), color(state));
        head.push(sub);
        head.push(rule.clone());

        // 中间：计划 → 每一步 → 结果，可滚动
        let mut body: Vec<Line> = Vec::new();
        if let Some(plan) = t["plan"].as_array().filter(|p| !p.is_empty()) {
            body.push(Line::from("  计划"));
            for s in plan {
                let (m, style) = match s["status"].as_str() { Some("completed") => ("✓", grey()), Some("in_progress") => ("▸", ContentStyle::new().with(Color::Green)), _ => ("·", ContentStyle::new()) };
                for (i, l) in rich::wrap(&Line::from(s["step"].as_str().unwrap_or_default()), inner.saturating_sub(4).max(1)).into_iter().enumerate() {
                    let mut line = Line::from("    "); line.push(if i == 0 { m } else { " " }, style); line.push(" ", style);
                    for span in l.0 { line.push(&span.text, style); }
                    body.push(line);
                }
            }
            body.push(Line::default());
        }
        body.push(Line::from("  过程"));
        if self.steps.is_empty() { body.push(Line::styled("    还没有动作", grey())); }
        for s in &self.steps {
            let (who, style) = match s["kind"].as_str() { Some("you") => ("你：", ContentStyle::new().with(Color::Cyan)), Some("say") => ("说：", ContentStyle::new()), _ => ("", ContentStyle::new()) };
            let text = format!("{who}{}", s["text"].as_str().unwrap_or_default());
            for (i, l) in rich::wrap(&Line::from(text.as_str()), inner.saturating_sub(10).max(1)).into_iter().enumerate() {
                let mut line = Line::from("    ");
                line.push(&if i == 0 { format!("{:<6}", s["time"].as_str().unwrap_or_default()) } else { " ".repeat(6) }, grey());
                for span in l.0 { line.push(&span.text, style); }
                body.push(line);
            }
        }
        if self.live() && state == "running" && let Some(a) = t["activity"].as_str().filter(|a| !a.is_empty()) {
            let mut line = Line::from("    "); line.push(&format!("{:<6}", "现在"), grey()); line.push(a, ContentStyle::new().with(Color::Green));
            body.extend(rich::wrap(&line, inner + 2));
        }
        let result = t["result"].as_str().unwrap_or_default();
        if !result.is_empty() {
            body.push(Line::default());
            body.push(Line::styled(if state == "waiting_user" { "  它在问你" } else { "  结果" }, color(state)));
            // 结果和聊天里一样按 Markdown 画（表格、粗体）
            for l in markdown::render(result, inner.saturating_sub(2).max(1)) { body.push(l.surround("    ", "")); }
        }

        // 底部：输入框（只在它还在跑时）+ 提示
        let input_width = inner.saturating_sub(5).max(1);
        let input_lines = if self.live() { wrap_plain(&self.input, input_width) } else { Vec::new() };
        let before = wrap_plain(&self.input[..self.cursor], input_width);
        let input_rows = input_lines.len().min(4);
        let tail = if self.live() { input_rows + 3 } else { 2 };
        let body_height = height.saturating_sub(head.len() + tail);
        self.scroll = self.scroll.min(body.len().saturating_sub(body_height));
        let end = body.len().saturating_sub(self.scroll);
        let start = end.saturating_sub(body_height);
        let mut frame = head;
        frame.extend_from_slice(&body[start..end]);
        frame.resize(frame.len() + body_height - (end - start), Line::default());
        let mut cursor = None;
        if self.live() {
            frame.push(rule.clone());
            let first = before.len().saturating_sub(input_rows);
            let top = frame.len();
            if self.input.is_empty() {
                let hint = if state == "waiting_user" { "在这里回答它" } else { "打字补充交代，回车发给它" };
                let mut l = Line::from("  你 › "); l.push(hint, grey()); frame.push(l);
            } else {
                for (i, l) in input_lines.iter().skip(first).take(input_rows).enumerate() { frame.push(Line::from(format!("{}{l}", if i == 0 { "  你 › " } else { "       " }))); }
            }
            let cx = 7 + UnicodeWidthStr::width(before.last().map(String::as_str).unwrap_or(""));
            let cy = top + before.len().saturating_sub(1) - first;
            cursor = Some((cx.min(width.saturating_sub(1)) as u16, cy.min(height.saturating_sub(1)) as u16));
            frame.push(rule.clone());
        } else { frame.push(rule.clone()); }
        let foot = if !note.is_empty() { note.to_owned() } else if self.scroll > 0 { "↓ / Esc 回到最新".into() } else { "↑↓ 或滚轮翻看过程".into() };
        frame.push(Line::styled(&format!("  {foot}"), grey()));
        frame.resize(height, Line::default());
        frame.truncate(height);
        (frame.into_iter().map(|l| rich::clip(&l, width.saturating_sub(1))).collect(), cursor)
    }
}

fn wrap_plain(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new(); let mut line = String::new(); let mut cols = 0;
    for g in text.graphemes(true) {
        if g == "\n" { out.push(std::mem::take(&mut line)); cols = 0; continue; }
        let w = UnicodeWidthStr::width(g);
        if cols + w > width { out.push(std::mem::take(&mut line)); cols = 0; }
        line.push_str(g); cols += w;
    }
    out.push(line); out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn task(id: &str, state: &str) -> Value {
        let now = Utc::now().timestamp();
        json!({"id":id,"title":format!("任务{id}"),"state":state,"created_at":now-90,"started_at":now-80,"ended_at":if active(state){Value::Null}else{json!(now-10)},"plan":[{"step":"打开网站","status":"completed"},{"step":"读预报","status":"in_progress"}],"activity":"正在用 browser：weather.com","result":if state=="waiting_user"{"要订几点的？"}else{""}})
    }
    #[test]
    fn list_puts_running_and_waiting_first_and_fits() {
        let mut v = TasksView::new(&[task("t1", "done"), task("t2", "running"), task("t3", "waiting_user")]);
        assert_eq!(v.list.iter().map(|t| t["id"].as_str().unwrap()).collect::<Vec<_>>(), ["t3", "t2", "t1"]);
        for (w, h) in [(120, 30), (40, 10), (5, 3)] { let (f, _) = v.frame(w, h); assert_eq!(f.len(), h); assert!(f.iter().all(|l| l.width() < w.max(2))); }
        let down = Event::Key(crossterm::event::KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        v.input(down, 30);
        let enter = Event::Key(crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(v.input(enter, 30), Some(Action::Open(id)) if id == "t2"));
    }
    #[test]
    fn page_shows_steps_answers_and_cancels_with_two_presses() {
        let mut v = TasksView::new(&[task("t3", "waiting_user")]);
        v.open("t3", &json!({"task":task("t3","waiting_user"),"steps":[{"time":"20:41","kind":"tool","text":"用 browser：weather.com"},{"time":"20:42","kind":"you","text":"要明天的"}]}));
        let (f, cursor) = v.frame(80, 24);
        let text: String = f.iter().map(|l| l.text() + "\n").collect();
        assert!(text.contains("用 browser：weather.com") && text.contains("你：要明天的") && text.contains("它在问你") && text.contains("要订几点的"));
        assert!(cursor.is_some());
        let key = |c, m| Event::Key(crossterm::event::KeyEvent::new(c, m));
        v.input(Event::Paste("下午三点".into()), 24);
        assert!(matches!(v.input(key(KeyCode::Enter, KeyModifiers::NONE), 24), Some(Action::Steer(id, t)) if id == "t3" && t == "下午三点"));
        assert!(v.input(key(KeyCode::Char('x'), KeyModifiers::CONTROL), 24).is_none());
        assert!(matches!(v.input(key(KeyCode::Char('x'), KeyModifiers::CONTROL), 24), Some(Action::Cancel(id)) if id == "t3"));
        assert!(v.input(key(KeyCode::Esc, KeyModifiers::NONE), 24).is_none());
        assert!(v.page.is_none());
        for (w, h) in [(120, 30), (30, 8), (3, 2)] { let (f, _) = v.frame(w, h); assert_eq!(f.len(), h); }
    }
}
