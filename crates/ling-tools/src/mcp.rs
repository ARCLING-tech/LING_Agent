//! 外接 MCP 服务：按数据目录下的 mcp.json 带起本机程序（stdio 上的 JSON-RPC），
//! 把它们的工具统一放在一个 `mcp` 工具后面。第一个接的是资料服务（catalog-api 自带的 MCP）。
//!
//! mcp.json 的样子：
//! {"servers":{"catalog":{
//!   "description":"资料查询",           // 写进工具说明，让模型知道这个服务管什么
//!   "command":"/path/to/program","args":["mcp"],"env":{"K":"V"},
//!   "deny_tools":["speaker_play"],              // 不给模型用的工具
//!   "deny_arguments":{"prop_name":["brand-id"]} // 参数值命中就拒绝（比如不许改空调匹配）
//! }}}
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashMap, path::PathBuf, process::Stdio, sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU64, Ordering}}, time::Duration};
use tokio::{io::{AsyncBufReadExt, AsyncWriteExt, BufReader}, process::Command, sync::{mpsc, oneshot}};

#[derive(Deserialize, Clone, Default)]
pub struct Server {
    #[serde(default)] pub description: String,
    pub command: String,
    #[serde(default)] pub args: Vec<String>,
    #[serde(default)] pub env: HashMap<String, String>,
    #[serde(default)] pub deny_tools: Vec<String>,
    #[serde(default)] pub deny_arguments: HashMap<String, Vec<String>>,
}

#[derive(Deserialize, Default)]
struct Config { #[serde(default)] servers: std::collections::BTreeMap<String, Server> }

fn config_path() -> PathBuf {
    ling_store::home().unwrap_or_default().join("mcp.json")
}

fn load() -> Config {
    std::fs::read_to_string(config_path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn server(name: &str) -> Result<Server> {
    load().servers.get(name).cloned().with_context(|| format!("没有这个 MCP 服务：{name}（可用：{}）", load().servers.keys().cloned().collect::<Vec<_>>().join("、")))
}

struct Client {
    out: mpsc::UnboundedSender<String>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
    next: AtomicU64,
    alive: Arc<AtomicBool>,
    tools: Mutex<Option<Vec<Value>>>,
}

static CLIENTS: tokio::sync::Mutex<Option<HashMap<String, Arc<Client>>>> = tokio::sync::Mutex::const_new(None);

impl Client {
    async fn start(name: &str, cfg: &Server) -> Result<Arc<Client>> {
        let program = match cfg.command.strip_prefix("~/") { Some(rest) => dirs::home_dir().unwrap_or_default().join(rest), None => PathBuf::from(&cfg.command) };
        let mut cmd = Command::new(&program);
        cmd.args(&cfg.args).envs(&cfg.env).env("PYTHONUNBUFFERED", "1")
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
        let mut child = cmd.spawn().with_context(|| format!("无法启动 MCP 服务 {name}（{}）", program.display()))?;
        let mut stdin = child.stdin.take().context("MCP 服务没有输入通道")?;
        let stdout = child.stdout.take().context("MCP 服务没有输出通道")?;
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
                        let answer = if method == "roots/list" { json!({"jsonrpc":"2.0","id":msg["id"],"result":{"roots":[]}}) }
                            else if method == "ping" { json!({"jsonrpc":"2.0","id":msg["id"],"result":{}}) }
                            else { json!({"jsonrpc":"2.0","id":msg["id"],"error":{"code":-32601,"message":"not supported"}}) };
                        let _ = reply.send(answer.to_string());
                    }
                    _ => {}
                }
            }
            a.store(false, Ordering::SeqCst);
            p.lock().unwrap().clear();
        });
        let client = Arc::new(Client { out, pending, next: AtomicU64::new(1), alive, tools: Mutex::new(None) });
        client.request("initialize", json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"ling","version":env!("CARGO_PKG_VERSION")}}), 60).await
            .with_context(|| format!("MCP 服务 {name} 握手失败"))?;
        client.out.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string()).ok();
        Ok(client)
    }

    async fn request(&self, method: &str, params: Value, seconds: u64) -> Result<Value> {
        ensure!(self.alive.load(Ordering::SeqCst), "MCP 服务已退出");
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        self.out.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string()).map_err(|_| anyhow::anyhow!("MCP 服务已退出"))?;
        let msg = match tokio::time::timeout(Duration::from_secs(seconds), rx).await {
            Ok(Ok(msg)) => msg,
            Ok(Err(_)) => bail!("MCP 服务中途退出"),
            Err(_) => { self.pending.lock().unwrap().remove(&id); bail!("MCP 服务 {seconds} 秒没有回应") }
        };
        if let Some(e) = msg.get("error") { bail!("MCP 服务出错：{}", e["message"].as_str().unwrap_or("未知错误")); }
        Ok(msg["result"].clone())
    }

    async fn tools(&self) -> Result<Vec<Value>> {
        if let Some(t) = self.tools.lock().unwrap().clone() { return Ok(t); }
        let listed = self.request("tools/list", json!({}), 60).await?;
        let t = listed["tools"].as_array().cloned().unwrap_or_default();
        *self.tools.lock().unwrap() = Some(t.clone());
        Ok(t)
    }
}

async fn client(name: &str, cfg: &Server) -> Result<Arc<Client>> {
    let mut slot = CLIENTS.lock().await;
    let map = slot.get_or_insert_with(HashMap::new);
    if let Some(c) = map.get(name).filter(|c| c.alive.load(Ordering::SeqCst)) { return Ok(c.clone()); }
    let c = Client::start(name, cfg).await?;
    map.insert(name.into(), c.clone());
    Ok(c)
}

/// 参数里有没有被禁止的值（只看顶层参数；字符串比较不分大小写）
fn denied(cfg: &Server, arguments: &Value) -> Option<String> {
    for (key, values) in &cfg.deny_arguments {
        let Some(v) = arguments.get(key) else { continue };
        let given = match v { Value::String(s) => s.clone(), other => other.to_string() };
        if values.iter().any(|d| d.eq_ignore_ascii_case(given.trim())) { return Some(format!("{key}={given}")); }
    }
    None
}

pub async fn execute(args: &Value) -> Result<Value> {
    let name = super::string(args, "server")?;
    let cfg = server(name)?;
    let tool = super::string(args, "tool")?;
    let c = client(name, &cfg).await?;
    if tool == "list_tools" {
        let tools: Vec<Value> = c.tools().await?.into_iter()
            .filter(|t| !cfg.deny_tools.iter().any(|d| t["name"] == d.as_str()))
            .map(|t| json!({"name":t["name"],"description":t["description"],"params":t["inputSchema"]["properties"],"required":t["inputSchema"]["required"]}))
            .collect();
        return Ok(Value::String(super::truncate(&Value::Array(tools).to_string())));
    }
    ensure!(!cfg.deny_tools.iter().any(|d| d == tool), "MCP 服务 {name} 的工具 {tool} 不开放给 LING");
    let arguments = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
    ensure!(arguments.is_object(), "arguments 必须是对象");
    if let Some(hit) = denied(&cfg, &arguments) { bail!("不允许的操作（{hit}）：这项设置 LING 不能改，需要 {} 自己在 App 里改",ling_store::profile::call()); }
    let result = c.request("tools/call", json!({"name":tool,"arguments":arguments}), 90).await?;
    let mut text = Vec::new();
    for part in result["content"].as_array().into_iter().flatten() {
        match part["type"].as_str() {
            Some("text") => text.push(part["text"].as_str().unwrap_or_default().to_owned()),
            Some(other) => text.push(format!("[{other} 内容略]")),
            None => {}
        }
    }
    if text.is_empty() && !result["structuredContent"].is_null() { text.push(result["structuredContent"].to_string()); }
    let text = super::truncate(&text.join("\n"));
    if result["isError"] == true { bail!("{text}"); }
    Ok(Value::String(text))
}

/// 配了 MCP 服务才有这个工具；说明里列出每个服务管什么
pub fn definition() -> Option<Value> {
    let config = load();
    if config.servers.is_empty() { return None; }
    let list = config.servers.iter().map(|(n, s)| format!("- {n}：{}", s.description)).collect::<Vec<_>>().join("\n");
    let names: Vec<&String> = config.servers.keys().collect();
    Some(super::spec("mcp",
        &format!("调用外接 MCP 服务的工具。不知道某个服务有哪些工具、参数怎么填时，先 tool=list_tools 看一次（同一次对话里记住，不用每次都查）。\n可用服务：\n{list}"),
        json!({"server":{"type":"string","enum":names},"tool":{"type":"string","description":"工具名；list_tools 列出这个服务的全部工具和参数"},"arguments":{"type":"object","description":"工具参数"}}),
        &["server","tool"]))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deny_arguments_match() {
        let cfg = Server { deny_arguments: HashMap::from([("prop_name".into(), vec!["brand-id".into(), "ac-type".into()])]), ..Default::default() };
        assert!(denied(&cfg, &json!({"prop_name":"Brand-ID","value":"1"})).is_some());
        assert!(denied(&cfg, &json!({"prop_name":"target-temperature","value":"26"})).is_none());
        assert!(denied(&cfg, &json!({})).is_none());
    }
    #[test]
    fn config_parses() {
        let c: Config = serde_json::from_str(r#"{"servers":{"catalog":{"description":"资料服务","command":"x","args":["mcp"],"deny_tools":["speaker_play"]}}}"#).unwrap();
        assert_eq!(c.servers["catalog"].args, vec!["mcp"]);
    }
}
