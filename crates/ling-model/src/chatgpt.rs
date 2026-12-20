//! 用用户自己的 ChatGPT 账号登录（照 Codex 官方 login/ 的设备码登录和续期），调 Codex 后端。
//! 登录信息存在数据目录 chatgpt_auth.json（只给本人读写）；同一进程只有一份，续期时加锁，免得刷新令牌互相顶掉。
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::{Arc, OnceLock}, time::{Duration, Instant, SystemTime, UNIX_EPOCH}};
use tokio::sync::Mutex;

const ISSUER: &str = "https://auth.openai.com";
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const BASE: &str = "https://chatgpt.com/backend-api/codex";
/// 照 Codex：上次续期超过 8 天就续一次；访问令牌 5 分钟内过期也续
const REFRESH_DAYS: i64 = 8;

#[derive(Clone, Serialize, Deserialize)]
struct Tokens { id_token: String, access_token: String, refresh_token: String, account_id: String, last_refresh: i64 }

pub struct ChatGpt {
    path: PathBuf,
    pub(crate) http: reqwest::Client,
    /// 长连接也走同一个代理（空 = 直连）
    pub(crate) proxy: String,
    state: Mutex<Option<(Tokens, Option<SystemTime>)>>,
    /// 额度用完、登录失效等出错后，这个时间之前暂停使用网页通道
    down_until: std::sync::Mutex<Option<Instant>>,
    log: Option<Box<dyn Fn(&str) + Send + Sync>>,
    /// 走 Fast（service_tier priority）的模型
    pub(crate) fast: Vec<String>,
}

static GLOBAL: OnceLock<Arc<ChatGpt>> = OnceLock::new();

/// 守护进程启动时调一次：path 是登录信息文件，proxy 空 = 直连
pub fn init(path: PathBuf, proxy: &str, fast: Vec<String>, log: Option<Box<dyn Fn(&str) + Send + Sync>>) -> anyhow::Result<()> {
    let mut g = ChatGpt::new(path, proxy, log)?; g.fast = fast;
    let _ = GLOBAL.set(Arc::new(g));
    Ok(())
}
pub(crate) fn global() -> Option<Arc<ChatGpt>> { GLOBAL.get().cloned() }

fn now() -> i64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0) }

/// 取 JWT 中间那段的 JSON（不验签，只读里面的字段）
fn claims(jwt: &str) -> Value {
    jwt.split('.').nth(1)
        .and_then(|p| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(p.trim_end_matches('=')).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null)
}
fn account_id(id_token: &str) -> String {
    claims(id_token)["https://api.openai.com/auth"]["chatgpt_account_id"].as_str().unwrap_or_default().to_string()
}

pub(crate) fn http_client(proxy: &str) -> anyhow::Result<reqwest::Client> {
    let mut b = reqwest::Client::builder().connect_timeout(Duration::from_secs(20)).user_agent(concat!("ling/", env!("CARGO_PKG_VERSION")));
    if !proxy.trim().is_empty() { b = b.proxy(reqwest::Proxy::all(proxy.trim())?); }
    Ok(b.build()?)
}

impl ChatGpt {
    pub fn new(path: PathBuf, proxy: &str, log: Option<Box<dyn Fn(&str) + Send + Sync>>) -> anyhow::Result<Self> {
        Ok(Self { path, http: http_client(proxy)?, proxy: proxy.trim().to_owned(), state: Mutex::new(None), down_until: Default::default(), log, fast: Vec::new() })
    }
    pub(crate) fn log(&self, text: &str) { if let Some(log) = &self.log { log(text); } }
    pub(crate) fn is_down(&self) -> bool { self.down_until.lock().unwrap().is_some_and(|t| Instant::now() < t) }
    pub(crate) fn mark_down(&self, minutes: u64, why: &str) {
        *self.down_until.lock().unwrap() = Some(Instant::now() + Duration::from_secs(minutes * 60));
        self.log(&format!("GPT 暂停 {minutes} 分钟：{why}"));
    }
    pub fn logged_in(&self) -> bool { self.path.is_file() }

    /// 拿可用的访问令牌和账号号；文件被 `ling chatgpt login` 换过就重新读；快过期就续期
    pub(crate) async fn auth(&self) -> Result<(String, String), String> {
        let mut state = self.state.lock().await;
        let mtime = std::fs::metadata(&self.path).ok().and_then(|m| m.modified().ok());
        if mtime.is_none() { *state = None; return Err("还没登录 ChatGPT（ling chatgpt login）".into()); }
        if state.as_ref().is_none_or(|(_, m)| *m != mtime) {
            let text = std::fs::read_to_string(&self.path).map_err(|e| format!("读不了 ChatGPT 登录信息：{e}"))?;
            let tokens: Tokens = serde_json::from_str(&text).map_err(|_| "ChatGPT 登录信息格式不对，请重新登录".to_string())?;
            *state = Some((tokens, mtime));
        }
        let (tokens, _) = state.as_ref().expect("上面刚放进去");
        let exp = claims(&tokens.access_token)["exp"].as_i64().unwrap_or(0);
        if exp - now() < 300 || now() - tokens.last_refresh > REFRESH_DAYS * 86400 {
            let fresh = self.refresh(tokens).await?;
            let mtime = self.save(&fresh).map_err(|e| format!("存 ChatGPT 登录信息失败：{e}"))?;
            *state = Some((fresh, mtime));
        }
        let (tokens, _) = state.as_ref().expect("上面刚放进去");
        Ok((tokens.access_token.clone(), tokens.account_id.clone()))
    }
    /// 服务说令牌不认（401）时，强制下次重新续期
    pub(crate) async fn expire(&self) {
        if let Some((tokens, _)) = self.state.lock().await.as_mut() { tokens.last_refresh = 0; }
    }
    async fn refresh(&self, old: &Tokens) -> Result<Tokens, String> {
        let response = self.http.post(format!("{ISSUER}/oauth/token"))
            .json(&json!({"client_id":CLIENT_ID,"grant_type":"refresh_token","refresh_token":old.refresh_token}))
            .timeout(Duration::from_secs(30)).send().await.map_err(|_| "续期 ChatGPT 登录时连不上".to_string())?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            let code = body["error"]["code"].as_str().or_else(|| body["error"].as_str()).unwrap_or_default();
            return Err(format!("ChatGPT 登录续期失败（HTTP {}，{code}），可能要重新登录", status.as_u16()));
        }
        let mut fresh = old.clone();
        if let Some(t) = body["id_token"].as_str() { fresh.id_token = t.into(); let id = account_id(t); if !id.is_empty() { fresh.account_id = id; } }
        if let Some(t) = body["access_token"].as_str() { fresh.access_token = t.into(); }
        if let Some(t) = body["refresh_token"].as_str() { fresh.refresh_token = t.into(); }
        fresh.last_refresh = now();
        self.log("ChatGPT 登录已续期");
        Ok(fresh)
    }
    fn save(&self, tokens: &Tokens) -> anyhow::Result<Option<SystemTime>> {
        save_tokens(&self.path, tokens)?;
        Ok(std::fs::metadata(&self.path).ok().and_then(|m| m.modified().ok()))
    }
}

fn save_tokens(path: &std::path::Path, tokens: &Tokens) -> anyhow::Result<()> {
    use std::io::Write;
    let dir = path.parent().ok_or_else(|| anyhow::anyhow!("登录文件缺少目录"))?;
    std::fs::create_dir_all(dir)?;
    let mut f = tempfile::NamedTempFile::new_in(dir)?;
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; f.as_file().set_permissions(std::fs::Permissions::from_mode(0o600))?; }
    f.write_all(serde_json::to_string_pretty(tokens)?.as_bytes())?;
    f.as_file().sync_all()?;
    f.persist(path)?;
    Ok(())
}

/// 浏览器登录（照 Codex 的 codex login）：本机 1455 端口等回调，open 负责在屏幕上打开登录网址；等用户登录完（最多 15 分钟）把令牌存进 path
pub async fn browser_login(proxy: &str, path: &std::path::Path, open: impl FnOnce(&str)) -> anyhow::Result<()> {
    use sha2::Digest;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
    let mut seed = [0u8; 64]; getrandom::fill(&mut seed).map_err(|e| anyhow::anyhow!("取随机数失败：{e}"))?;
    let verifier = b64(&seed);
    let challenge = b64(&sha2::Sha256::digest(verifier.as_bytes()));
    let state = b64(&seed[..32].iter().rev().copied().collect::<Vec<_>>());
    let redirect = "http://localhost:1455/auth/callback";
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 1455)).await.map_err(|_| anyhow::anyhow!("本机 1455 端口被占用（可能有别的登录没结束）"))?;
    let query = [("response_type","code"),("client_id",CLIENT_ID),("redirect_uri",redirect),("scope","openid profile email offline_access"),
        ("code_challenge",&challenge),("code_challenge_method","S256"),("id_token_add_organizations","true"),("codex_cli_simplified_flow","true"),("state",&state),("originator",ling_store::names::ORIGINATOR)];
    let url = format!("{ISSUER}/oauth/authorize?{}", query.iter().map(|(k, v)| format!("{k}={}", urlencode(v))).collect::<Vec<_>>().join("&"));
    open(&url);
    let code = tokio::time::timeout(Duration::from_secs(15 * 60), async {
        loop {
            let (mut socket, _) = listener.accept().await?;
            let mut buf = vec![0u8; 8192]; let n = socket.read(&mut buf).await?;
            let head = String::from_utf8_lossy(&buf[..n]).to_string();
            let target = head.split_whitespace().nth(1).unwrap_or_default().to_string();
            let Some(q) = target.strip_prefix("/auth/callback?") else {
                let _ = socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await; continue;
            };
            let param = |k: &str| q.split('&').find_map(|kv| kv.strip_prefix(&format!("{k}="))).map(urldecode);
            let (body, result) = match (param("code"), param("state")) {
                (Some(code), Some(s)) if s == state => ("登录好了，可以关掉这个页面。LING 接下来用 GPT。", Ok(code)),
                _ => ("登录没成功，请回去重新来一次。", Err(anyhow::anyhow!("登录回调不对：{}", param("error_description").or_else(|| param("error")).unwrap_or_default()))),
            };
            let page = format!("<!doctype html><meta charset=utf-8><title>LING</title><p style=\"font:20px sans-serif;margin:3em\">{body}</p>");
            let _ = socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}", page.len()).as_bytes()).await;
            return result;
        }
    }).await.map_err(|_| anyhow::anyhow!("15 分钟内没登录，作废了，请重新来"))??;
    let http = http_client(proxy)?;
    let form = format!("grant_type=authorization_code&code={}&redirect_uri={}&client_id={}&code_verifier={}", urlencode(&code), urlencode(redirect), urlencode(CLIENT_ID), urlencode(&verifier));
    let response = http.post(format!("{ISSUER}/oauth/token")).header("Content-Type", "application/x-www-form-urlencoded").body(form).send().await?;
    anyhow::ensure!(response.status().is_success(), "换取登录令牌失败（HTTP {}）", response.status().as_u16());
    let v: Value = response.json().await?;
    let field = |k: &str| v[k].as_str().unwrap_or_default().to_string();
    let tokens = Tokens { account_id: account_id(&field("id_token")), id_token: field("id_token"), access_token: field("access_token"), refresh_token: field("refresh_token"), last_refresh: now() };
    anyhow::ensure!(!tokens.access_token.is_empty() && !tokens.refresh_token.is_empty(), "登录结果里没有令牌");
    save_tokens(path, &tokens)
}
fn urldecode(s: &str) -> String {
    let b = s.as_bytes(); let mut out = Vec::new(); let mut i = 0;
    while i < b.len() {
        match b[i] { b'%' if i + 2 < b.len() => { if let Ok(x) = u8::from_str_radix(&s[i + 1..i + 3], 16) { out.push(x); i += 3; continue; } out.push(b'%'); }
            b'+' => out.push(b' '), c => out.push(c) }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 登录了哪个账号（邮箱）、套餐，给 `ling chatgpt status` 看
pub fn describe(path: &std::path::Path) -> anyhow::Result<String> {
    let tokens: Tokens = serde_json::from_str(&std::fs::read_to_string(path)?)?;
    let c = claims(&tokens.id_token);
    let plan = c["https://api.openai.com/auth"]["chatgpt_plan_type"].as_str().unwrap_or("未知");
    Ok(format!("已登录：{}（套餐 {plan}），上次续期 {}", c["email"].as_str().unwrap_or("未知账号"),
        chrono_like(tokens.last_refresh)))
}
fn chrono_like(ts: i64) -> String { let ago = (now() - ts).max(0); if ago < 3600 { format!("{} 分钟前", ago / 60) } else if ago < 86400 { format!("{} 小时前", ago / 3600) } else { format!("{} 天前", ago / 86400) } }

fn urlencode(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_account_from_id_token() {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"email":"a@b.c","https://api.openai.com/auth":{"chatgpt_account_id":"acc-1","chatgpt_plan_type":"pro"}}"#);
        let jwt = format!("h.{payload}.s");
        assert_eq!(account_id(&jwt), "acc-1");
        assert_eq!(urlencode("a b/c"), "a%20b%2Fc");
        assert_eq!(urldecode("a%20b%2Fc+d"), "a b/c d");
    }
}
