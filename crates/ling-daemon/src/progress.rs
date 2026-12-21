//! 子任务的进度汇报：子 Agent 每做完计划里的一步，按派活时选的方式决定要不要让前台告诉用户。
//!
//! 跟进（follow）：用户在等结果。每完成一步汇报一次，两次之间至少隔 GAP，隔得太近的合在一起发；
//! 很久没有新进展时最多说一次「还在做」。后台（background）：只在派活和做完时说，中途不汇报。
//! 汇报只由完成步骤触发，不按时间定时发；列计划本身不汇报。
use serde_json::Value;
use std::time::{Duration, Instant};

/// 同一个任务两次汇报至少隔这么久
pub const GAP: Duration = Duration::from_secs(25);
/// 跟进模式下这么久没有新进展，说一次「还在做」
pub const QUIET: Duration = Duration::from_secs(180);

#[derive(Debug)]
pub struct Reporter {
    pub follow: bool,
    /// 还没汇报出去的已完成步骤
    pending: Vec<String>,
    /// 上次汇报（或开始做）的时间
    since: Instant,
    last: Option<Instant>,
    sent: u32,
    limit: u32,
    quiet_sent: bool,
    /// 定时器的代号：只认最新安排的那一个
    pub generation: u64,
}

/// 这一刻该做什么
#[derive(Debug, PartialEq)]
pub enum Action {
    /// 现在就汇报这些刚完成的步骤
    Report(Vec<String>),
    /// 过这么久再看一次
    Wait(Duration),
    /// 说一次「还在做」
    Quiet,
    Nothing,
}

impl Reporter {
    /// 微信 24 小时内主动消息有限，一个任务中途最多汇报 3 次；其他渠道 8 次
    pub fn new(follow: bool, origin: Option<&str>) -> Self {
        let limit = if origin == Some("wechat") { 3 } else { 8 };
        Self { follow, pending: Vec::new(), since: Instant::now(), last: None, sent: 0, limit, quiet_sent: false, generation: 0 }
    }
    pub fn switch(&mut self, follow: bool) {
        if follow && !self.follow { self.since = Instant::now(); self.quiet_sent = false; }
        self.follow = follow;
        if !follow { self.pending.clear(); }
    }
    /// 计划更新：找出这次新完成的步骤。第一次列计划不算完成
    pub fn plan(&mut self, old: &Value, new: &Value) {
        let done = |plan: &Value| plan.as_array().map(|steps| steps.iter()
            .filter(|s| s["status"] == "completed").filter_map(|s| s["step"].as_str().map(str::to_owned)).collect::<Vec<_>>()).unwrap_or_default();
        if !self.follow || old.as_array().is_none_or(|a| a.is_empty()) { return; }
        let before = done(old);
        for step in done(new) {
            if !before.contains(&step) && !self.pending.contains(&step) { self.pending.push(step); }
        }
    }
    /// 有待汇报的步骤时：隔够了就发，没隔够就等；没有待汇报的，看要不要说「还在做」
    pub fn next(&mut self, now: Instant) -> Action {
        if !self.follow { return Action::Nothing; }
        if !self.pending.is_empty() {
            if self.sent >= self.limit { self.pending.clear(); return Action::Nothing; }
            if let Some(last) = self.last && now.duration_since(last) < GAP { return Action::Wait(GAP - now.duration_since(last)); }
            self.sent += 1;
            self.last = Some(now);
            self.since = now;
            return Action::Report(std::mem::take(&mut self.pending));
        }
        if self.quiet_sent || self.sent >= self.limit { return Action::Nothing; }
        let idle = now.duration_since(self.since);
        if idle >= QUIET { self.quiet_sent = true; self.since = now; return Action::Quiet; }
        Action::Wait(QUIET - idle)
    }
}

/// 计划里接下来要做的那一步
pub fn upcoming(plan: &Value) -> Option<String> {
    let steps = plan.as_array()?;
    steps.iter().find(|s| s["status"] == "in_progress").or_else(|| steps.iter().find(|s| s["status"] == "pending"))
        .and_then(|s| s["step"].as_str()).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn plan(done: usize) -> Value {
        json!(["打开网页", "下载文件", "整理内容"].iter().enumerate()
            .map(|(i, s)| json!({"step": s, "status": if i < done { "completed" } else if i == done { "in_progress" } else { "pending" }})).collect::<Vec<_>>())
    }

    #[test]
    fn first_plan_is_silent_and_steps_report_with_gap() {
        let mut r = Reporter::new(true, Some("telegram"));
        let t0 = r.since;
        r.plan(&json!([]), &plan(0));
        assert_eq!(r.next(t0), Action::Wait(QUIET));
        r.plan(&plan(0), &plan(1));
        assert_eq!(r.next(t0), Action::Report(vec!["打开网页".into()]));
        // 10 秒后又完成一步：要等满 25 秒，期间完成的合在一起
        r.plan(&plan(1), &plan(2));
        assert_eq!(r.next(t0 + Duration::from_secs(10)), Action::Wait(Duration::from_secs(15)));
        assert_eq!(r.next(t0 + GAP), Action::Report(vec!["下载文件".into()]));
        assert_eq!(upcoming(&plan(2)).as_deref(), Some("整理内容"));
    }

    #[test]
    fn quiet_once_and_background_never_reports() {
        let mut r = Reporter::new(true, None);
        let t0 = r.since;
        assert_eq!(r.next(t0 + QUIET), Action::Quiet);
        assert_eq!(r.next(t0 + QUIET * 3), Action::Nothing);
        let mut b = Reporter::new(false, None);
        b.plan(&plan(0), &plan(2));
        assert_eq!(b.next(t0 + QUIET), Action::Nothing);
        // 中途改成跟进：之后完成的步骤会汇报
        b.switch(true);
        b.plan(&plan(2), &plan(3));
        assert_eq!(b.next(Instant::now()), Action::Report(vec!["整理内容".into()]));
    }

    #[test]
    fn wechat_reports_at_most_three_times() {
        let mut r = Reporter::new(true, Some("wechat"));
        let mut now = Instant::now();
        let steps: Vec<Value> = (0..6).map(|n| json!((0..6).map(|i| json!({"step": format!("第{i}步"), "status": if i < n { "completed" } else { "pending" }})).collect::<Vec<_>>())).collect();
        let mut sent = 0;
        for n in 1..6 {
            r.plan(&steps[n - 1], &steps[n]);
            now += GAP;
            if matches!(r.next(now), Action::Report(_)) { sent += 1; }
        }
        assert_eq!(sent, 3);
        assert_eq!(r.next(now + QUIET), Action::Nothing);
    }
}
