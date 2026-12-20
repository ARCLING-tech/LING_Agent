//! 用户用手机接管运行主机桌面（远程网页「电脑」页）：LING 后台的远程桌面登记，LING 的网页、桌面工具查看。
//! 点「接管电脑」拿令牌，页面每 1.5 秒续一次，10 秒没续或点「交还电脑」就结束。
use std::{sync::Mutex, time::{Duration, Instant}};

const TTL: Duration = Duration::from_secs(10);
static HOLD: Mutex<Option<(String, Instant)>> = Mutex::new(None);

/// 接管：新的一次顶掉旧的（同一个账号，旧页面下次续约时就知道结束了）
pub fn take(token: &str) {
    *HOLD.lock().unwrap() = Some((token.into(), Instant::now() + TTL));
}

/// 续约；令牌不对或已过期返回 false
pub fn pulse(token: &str) -> bool {
    let mut g = HOLD.lock().unwrap();
    match g.as_mut() {
        Some((t, until)) if t == token && *until > Instant::now() => { *until = Instant::now() + TTL; true }
        _ => false,
    }
}

/// 这个令牌现在还算接管着
pub fn valid(token: &str) -> bool {
    HOLD.lock().unwrap().as_ref().is_some_and(|(t, until)| t == token && *until > Instant::now())
}

/// 交还；返回是不是真的交还了（令牌对得上）
pub fn leave(token: &str) -> bool {
    let mut g = HOLD.lock().unwrap();
    if g.as_ref().is_some_and(|(t, _)| t == token) { *g = None; true } else { false }
}

/// 用户正在操作电脑（过期的不算）
pub fn held() -> bool {
    let mut g = HOLD.lock().unwrap();
    if g.as_ref().is_some_and(|(_, until)| *until <= Instant::now()) { *g = None; }
    g.is_some()
}
