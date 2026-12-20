//! 网页操作：LING 后台带起微软的 Playwright MCP（Node 程序），通过 MCP（stdio 上的 JSON-RPC）调用它。
//! 读网页结构（无障碍快照），按快照里的编号点击、填写、选下拉项，不靠截图估坐标。
//! 浏览器用固定的 LING 资料目录（登录状态一直保留），开在桌面上看得见。同一时间只给一个任务用。
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{collections::HashMap, path::PathBuf, process::Stdio, sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU64, Ordering}}, time::Duration};
use tokio::{io::{AsyncBufReadExt, AsyncWriteExt, BufReader}, process::Command, sync::{mpsc, oneshot}};

/// 交给子任务的动作（Playwright MCP 的工具名去掉 browser_ 前缀）
const ACTIONS: &[&str] = &[
    "navigate", "navigate_back", "snapshot", "find", "click", "type", "fill_form", "select_option",
    "press_key", "hover", "drag", "wait_for", "take_screenshot", "tabs", "file_upload", "handle_dialog",
    "evaluate", "resize", "console_messages", "close", "pdf_save",
];

struct Client {
    out: mpsc::UnboundedSender<String>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
    next: AtomicU64,
    alive: Arc<AtomicBool>,
}

static CLIENT: tokio::sync::Mutex<Option<Arc<Client>>> = tokio::sync::Mutex::const_new(None);
static OWNER: Mutex<Option<String>> = Mutex::new(None);
static CATALOG: Mutex<Option<Vec<Value>>> = Mutex::new(None);
/// 人机验证（图形验证码、滑块等）的规矩：验证码由本人来认，不由模型认。
/// 任务打开了带人机验证的页面（CAPTCHA_PAGES）之后，只要看了画面（截图），就上锁（LOCKED）：
/// 锁着时不能往页面里填字、按键、拖动、跑脚本，直到 ask_user 把本人的回答交回来（answered）。
/// 同一网址重新打开后验证不见了，就不再算人机验证页面。
static CAPTCHA_PAGES: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
static LOCKED: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub fn captcha_ask() -> String { ling_store::profile::render("这个任务看过人机验证的画面了。验证码要 {{owner.call}} 来认，你不能自己认了去填：把验证码或二维码截图存成文件，用 ask_user 提问并带上 image_path（图形验证码就问「图上的验证码是什么」；滑块、点选、「我不是机器人」就请 {{owner.call}} 手动接管电脑，过完说一声）。拿到 {{owner.call}} 的回答后才能继续填写和操作。") }

/// 这个任务的页面上有人机验证
pub fn on_captcha_page(owner: &str) -> bool { CAPTCHA_PAGES.lock().unwrap().iter().any(|(o, _)| o == owner) }
/// 这个任务看过人机验证的画面、还没拿到本人的回答
pub fn captcha_locked(owner: &str) -> bool { LOCKED.lock().unwrap().iter().any(|o| o == owner) }
/// 看了画面：页面上有人机验证就上锁
pub fn saw_screen(owner: &str) {
    if on_captcha_page(owner) { let mut l = LOCKED.lock().unwrap(); if !l.iter().any(|o| o == owner) { l.push(owner.into()); } }
}
/// 本人回答了这个任务的提问：解锁
pub fn answered(owner: &str) { LOCKED.lock().unwrap().retain(|o| o != owner); }

fn page_url(text: &str) -> Option<String> {
    text.lines().find_map(|l| l.trim().strip_prefix("- Page URL:")).map(|u| u.trim().to_owned())
}

/// 页面上有图形验证码、滑块之类的人机验证（短信、邮箱验证码那一行不算：要用时另有停下的规矩）
fn has_captcha(text: &str) -> bool {
    text.to_lowercase().lines().any(|l| {
        ["验证码", "人机验证", "安全验证", "滑块", "我不是机器人", "captcha", "i'm not a robot", "verify you are human"].iter().any(|k| l.contains(k))
            && !["短信", "手机", "邮箱", "获取", "发送", "sms", "email"].iter().any(|k| l.contains(k))
    })
}

fn base() -> PathBuf {
    if let Ok(dir) = std::env::var("LING_BROWSER_DIR") { return dir.into(); }
    ling_store::home().unwrap_or_default().join("browser")
}

/// 下载和截图文件放这里：统一文件夹的 Downloads/Browser；测试时跟着 LING_BROWSER_DIR
pub fn files_dir() -> PathBuf {
    if std::env::var_os("LING_BROWSER_DIR").is_some() { return base().join("files"); }
    match ling_store::home() {
        Ok(home) => ling_store::files_root(&home).join(ling_store::DOWNLOADS).join("Browser"),
        Err(_) => base().join("files"),
    }
}

fn program() -> Result<(PathBuf, PathBuf)> {
    let cli = std::env::var("LING_PLAYWRIGHT_MCP").map(PathBuf::from)
        .unwrap_or_else(|_| ling_store::shared_tool("browser").join("node_modules/@playwright/mcp/cli.js"));
    ensure!(cli.exists(), "网页工具没装：缺 {}（npm install @playwright/mcp 到 ling-browser 工具目录）", cli.display());
    let node = std::env::var("LING_NODE").map(PathBuf::from).ok()
        .or_else(|| [ling_store::shared_tool("browser").join("node/bin/node"), ling_store::shared_tool("dot").join("node-runtime/bin/node")].into_iter().find(|p| p.exists()))
        .unwrap_or_else(|| "node".into());
    Ok((node, cli))
}

impl Client {
    async fn start() -> Result<Arc<Client>> {
        let (node, cli) = program()?;
        let dir = base();
        std::fs::create_dir_all(dir.join("profile"))?;
        std::fs::create_dir_all(files_dir())?;
        // 不用系统密钥环存 Chrome 自己的数据：自动登录的桌面密钥环是锁着的，会弹「解锁登录密钥环」抢走键盘
        let config = dir.join("config.json");
        std::fs::write(&config, json!({"browser":{"launchOptions":{"args":["--password-store=basic","--force-renderer-accessibility"]}}}).to_string())?;
        let mut cmd = Command::new(&node);
        cmd.arg(&cli)
            .args(["--browser", "chrome", "--caps", "pdf", "--codegen", "none", "--image-responses", "allow", "--viewport-size", "1280,800", "--timeout-navigation", "60000"])
            .arg("--config").arg(&config)
            .arg("--user-data-dir").arg(dir.join("profile"))
            .arg("--output-dir").arg(files_dir())
            .current_dir(files_dir())
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
            .kill_on_drop(true);
        // 浏览器开在当前登录的桌面上
        for (key, value) in super::desktop::session_env() { match value { Some(v) => { cmd.env(key, v); } None => { cmd.env_remove(key); } } }
        if let Some(bin) = node.parent() { cmd.env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default())); }
        let mut child = cmd.spawn().with_context(|| format!("无法启动网页工具 {}", node.display()))?;
        let mut stdin = child.stdin.take().context("网页工具没有输入通道")?;
        let stdout = child.stdout.take().context("网页工具没有输出通道")?;
        let (out, mut rx) = mpsc::unbounded_channel::<String>();
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>> = Arc::default();
        let alive = Arc::new(AtomicBool::new(true));
        tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() || stdin.write_all(b"\n").await.is_err() || stdin.flush().await.is_err() { break; }
            }
        });
        let (p, a, reply) = (pending.clone(), alive.clone(), out.clone());
        tokio::spawn(async move {
            let _child = child;
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
                match (msg.get("id").and_then(Value::as_u64), msg.get("method")) {
                    (Some(id), None) => { if let Some(tx) = p.lock().unwrap().remove(&id) { let _ = tx.send(msg); } }
                    (Some(_), Some(method)) => {
                        // 服务端反过来问的：roots 给空，其他说不支持
                        let answer = if method == "roots/list" { json!({"jsonrpc":"2.0","id":msg["id"],"result":{"roots":[]}}) }
                            else { json!({"jsonrpc":"2.0","id":msg["id"],"error":{"code":-32601,"message":"not supported"}}) };
                        let _ = reply.send(answer.to_string());
                    }
                    _ => {}
                }
            }
            a.store(false, Ordering::SeqCst);
            p.lock().unwrap().clear();
        });
        let client = Arc::new(Client { out, pending, next: AtomicU64::new(1), alive });
        client.request("initialize", json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"ling","version":env!("CARGO_PKG_VERSION")}}), 60).await
            .context("网页工具握手失败")?;
        client.out.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string()).ok();
        Ok(client)
    }

    async fn request(&self, method: &str, params: Value, seconds: u64) -> Result<Value> {
        ensure!(self.alive.load(Ordering::SeqCst), "网页工具已退出");
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        self.out.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string()).map_err(|_| anyhow::anyhow!("网页工具已退出"))?;
        let msg = match tokio::time::timeout(Duration::from_secs(seconds), rx).await {
            Ok(Ok(msg)) => msg,
            Ok(Err(_)) => bail!("网页工具中途退出"),
            Err(_) => { self.pending.lock().unwrap().remove(&id); bail!("网页工具 {seconds} 秒没有回应") }
        };
        if let Some(e) = msg.get("error") { bail!("网页工具出错：{}", e["message"].as_str().unwrap_or("未知错误")); }
        Ok(msg["result"].clone())
    }
}

async fn client() -> Result<Arc<Client>> {
    let mut slot = CLIENT.lock().await;
    if let Some(c) = slot.as_ref().filter(|c| c.alive.load(Ordering::SeqCst)) { return Ok(c.clone()); }
    let c = Client::start().await?;
    *slot = Some(c.clone());
    Ok(c)
}

fn claim(owner: &str) -> Result<()> {
    let mut slot = OWNER.lock().unwrap();
    match slot.as_deref() {
        Some(o) if o != owner => bail!("浏览器正由 {o} 使用，暂时无法使用"),
        _ => { *slot = Some(owner.into()); Ok(()) }
    }
}

/// 回合结束或任务结束时交还浏览器（浏览器本身不关，登录状态和打开的页面留着）
pub fn release(owner: &str) {
    let mut slot = OWNER.lock().unwrap();
    if slot.as_deref() == Some(owner) { *slot = None; }
}

/// 网页工具的结果：文字 + 可能的一张截图（data URL）
pub struct Reply { pub text: String, pub image: Option<String> }

pub async fn execute(owner: &str, args: &Value) -> Result<Reply> {
    let action = super::string(args, "action")?;
    let mut params = args.get("params").cloned().unwrap_or_else(|| json!({}));
    ensure!(params.is_object(), "params 必须是对象");
    // 模型常把 evaluate 的脚本写成 code / expression：包成函数
    if action == "evaluate" && params.get("function").is_none() && let Some(code) = params.get("code").or(params.get("expression")).and_then(Value::as_str).map(str::to_owned) {
        let code = code.trim();
        params["function"] = json!(if code.starts_with("()") || code.starts_with("function") || code.starts_with("async") { code.to_owned() } else { format!("() => ({code})") });
        if let Some(o) = params.as_object_mut() { o.remove("code"); o.remove("expression"); }
    }
    if action == "release" { release(owner); return Ok(Reply { text: "浏览器已交还（窗口和登录状态保留）".into(), image: None }); }
    if action == "describe" {
        let name = super::string(&params, "name")?;
        ensure!(ACTIONS.contains(&name), "未知网页动作：{name}");
        let catalog = { CATALOG.lock().unwrap().clone() };
        let tools = match catalog {
            Some(t) => t,
            None => {
                let listed = client().await?.request("tools/list", json!({}), 60).await?;
                let t = listed["tools"].as_array().cloned().unwrap_or_default();
                *CATALOG.lock().unwrap() = Some(t.clone());
                t
            }
        };
        let tool = tools.iter().find(|t| t["name"] == format!("browser_{name}")).context("当前网页工具不提供这个动作")?;
        return Ok(Reply { text: super::truncate(&json!({"description":tool["description"],"params":tool["inputSchema"]["properties"],"required":tool["inputSchema"]["required"]}).to_string()), image: None });
    }
    ensure!(ACTIONS.contains(&action), "未知网页动作：{action}");
    // 文件只能存进网页工具自己的目录；要放到别处的，先存进来，成功后程序复制过去
    let mut copy_to = None;
    if let Some(name) = params.get("filename").and_then(Value::as_str).map(str::to_owned) {
        let wanted = if let Some(rest) = name.strip_prefix("~/") { dirs::home_dir().unwrap_or_default().join(rest) } else { PathBuf::from(&name) };
        if wanted.is_absolute() && !wanted.starts_with(files_dir()) {
            let base = wanted.file_name().map(|n| n.to_string_lossy().into_owned()).context("filename 要带文件名")?;
            params["filename"] = json!(files_dir().join(&base).to_string_lossy());
            copy_to = Some((files_dir().join(base), wanted));
        }
    }
    // 只看不动的动作不用等本人交还电脑
    if !matches!(action, "snapshot" | "take_screenshot" | "console_messages") { super::wait_for_owner().await?; }
    claim(owner)?;
    if matches!(action, "evaluate" | "type" | "fill_form" | "press_key" | "drag" | "select_option" | "file_upload") && captcha_locked(owner) { bail!("{}",captcha_ask()); }
    let c = client().await?;
    let result = c.request("tools/call", json!({"name":format!("browser_{action}"),"arguments":params}), 150).await?;
    let mut text = Vec::new();
    let mut image = None;
    for part in result["content"].as_array().into_iter().flatten() {
        match part["type"].as_str() {
            Some("text") => text.push(part["text"].as_str().unwrap_or_default().to_owned()),
            Some("image") if image.is_none() => image = Some(format!("data:{};base64,{}", part["mimeType"].as_str().unwrap_or("image/png"), part["data"].as_str().unwrap_or_default())),
            _ => {}
        }
    }
    // 截图等文件给绝对路径，ask_user 可以直接用作 image_path
    let mut text = inline_snapshot(&text.join("\n")).replace("](./", &format!("]({}/", files_dir().display()));
    if image.is_some() { saw_screen(owner); }
    if result["isError"] == true { bail!("{}", super::truncate(&text)); }
    // 带页面快照的结果重新判断这页有没有人机验证
    if let Some(url) = page_url(&text).filter(|_| text.contains("```yaml")) {
        let mut seen = CAPTCHA_PAGES.lock().unwrap();
        if has_captcha(&text) {
            if !seen.iter().any(|(o, u)| o == owner && *u == url) { seen.push((owner.into(), url)); }
            text = format!("[页面有人机验证] 验证码由 {} 来认：截图存文件后用 ask_user 带 image_path 发给他，拿到回答再填。\n\n{text}",ling_store::profile::call());
        } else { seen.retain(|(o, u)| !(o == owner && *u == url)); }
    }
    if let Some((from, to)) = copy_to {
        if let Some(dir) = to.parent() { std::fs::create_dir_all(dir)?; }
        std::fs::copy(&from, &to).with_context(|| format!("文件已存到 {}，复制到 {} 失败", from.display(), to.display()))?;
        text.push_str(&format!("\n文件已复制到 {}", to.display()));
    }
    Ok(Reply { text: super::truncate(&text), image })
}

/// 结果里的「[Snapshot](./page-….yml)」换成快照文件的内容，省得再调一次 snapshot
fn inline_snapshot(text: &str) -> String {
    let Some(start) = text.find("[Snapshot](./") else { return text.to_owned() };
    let rest = &text[start + 13..];
    let Some(end) = rest.find(')') else { return text.to_owned() };
    let name = &rest[..end];
    if name.contains('/') || !name.ends_with(".yml") { return text.to_owned(); }
    match std::fs::read_to_string(files_dir().join(name)) {
        Ok(yaml) => format!("{}```yaml\n{}\n```{}", &text[..start], yaml.trim_end(), &rest[end + 1..]),
        Err(_) => text.to_owned(),
    }
}

pub fn definition() -> Value {
    super::spec("browser",
        "操作网页（Chrome，有登录状态，开在桌面上）。网页上的事优先用它，不用 computer_use 点网页。\
做法：navigate 打开网址 → 看返回的页面快照（每个元素有 [ref=e12] 这样的编号）→ click / type / select_option / fill_form 的 params.target 填编号。\
下拉框用 select_option，values 填选项文字（如 [\"江西省\"]）；一次填多个输入框用 fill_form。操作后的结果里一般带最新快照，编号以最新的为准；没带就用 snapshot。页面有人机验证时不能截图，按规矩停下汇报。\
找文字用 find；等页面出现某段文字用 wait_for；需要看画面（验证码图、图表、画布）才用 take_screenshot。网页存成 PDF 用 pdf_save。下载的文件、截图、PDF 在 LING文件/下载/网页工具。\
密码写 {{secret:名字}}，执行时自动换成真实值。参数不清楚用 describe（params.name=动作名）。用完 release（浏览器不关）。",
        json!({"action":{"type":"string","enum":ACTIONS.iter().copied().chain(["describe","release"]).collect::<Vec<_>>()},"params":{"type":"object"}}),
        &["action"])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_task_at_a_time() {
        claim("t1").unwrap();
        assert!(claim("t2").is_err());
        claim("t1").unwrap();
        release("t2");
        assert!(claim("t2").is_err());
        release("t1");
        claim("t2").unwrap();
        release("t2");
    }
    #[test]
    fn captcha_locks_after_seeing_until_answered() {
        saw_screen("tc");
        assert!(!captcha_locked("tc"), "没有验证码的页面看图不上锁");
        CAPTCHA_PAGES.lock().unwrap().push(("tc".into(), "http://a/x".into()));
        assert!(on_captcha_page("tc") && !captcha_locked("tc"), "只打开页面不上锁");
        saw_screen("tc");
        assert!(captcha_locked("tc"));
        answered("tc");
        assert!(!captcha_locked("tc"));
        CAPTCHA_PAGES.lock().unwrap().retain(|(o, _)| o != "tc");
    }
    #[test]
    fn captcha_words() {
        assert!(has_captcha("- textbox \"验证码\" [ref=e18]"));
        assert!(has_captcha("reCAPTCHA"));
        assert!(!has_captcha("- textbox \"证件号码\" [ref=e12]"));
        assert!(!has_captcha("- link \"短信验证码登录\" [ref=e3]\n- button \"获取验证码\""));
    }
}
