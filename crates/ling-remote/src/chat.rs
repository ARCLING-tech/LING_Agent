//! 远程网页「消息」页：在网页里直接给 LING 发文字。和电脑页使用同一个设备登录（cookie）。
//! LING 后台这边像终端一样连本机守护进程（daemon.json 里的端口和令牌），消息来源记成 app，
//! LING 看到的标签是「[LING 网页｜用户本人]」；页面只显示从 App 发的消息、LING 对它们的回复，
//! 以及 LING 用 send_reply 渠道 app 主动发来的（记录类型 app_message）。
use super::{Json, Reply, S, remembered};
use axum::{
    body::Bytes,
    extract::{Path as UrlPath, Query, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
};
use std::collections::HashMap;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::OnceLock, time::Duration};
use tokio_tungstenite::tungstenite::Message;

pub(crate) const SOURCE: &str = "app";
/// 消息正文里附件那一行的开头（后面是本机路径的 JSON 数组），LING 拿路径用，页面把它显示成附件
const ATTACHED: &str = "\n网页附件（本机路径）：";
/// App 的文件在统一文件夹里：in/ = Input（用户传的，和别的渠道一起平铺，网址用 in/文件名），
/// out/ = Output/App（LING 发的，网址用 out/编号/文件名）
fn side_dir(side: &str) -> Option<PathBuf> {
    let root = ling_store::files_root(HOME.get()?);
    match side {
        "in" => Some(root.join(ling_store::INPUT)),
        "out" => Some(root.join(ling_store::OUTPUT).join("App")),
        _ => None,
    }
}
/// 本机路径 → in/文件名（不是 Input 里平铺的文件就是 None）
fn rel_of(path: &str) -> Option<String> {
    let base = side_dir("in")?;
    let rest = std::path::Path::new(path).strip_prefix(&base).ok()?.to_str()?;
    (!rest.contains('/')).then(|| format!("in/{rest}"))
}
fn is_image(name: &str) -> bool {
    matches!(name.rsplit('.').next().map(str::to_ascii_lowercase).as_deref(), Some("jpg" | "jpeg" | "png" | "gif" | "webp" | "heic"))
}
/// 网址里的路径只能是 in/文件名 或 out/编号/文件名，不能跳出去
fn safe(rel: &str) -> Option<PathBuf> {
    let parts: Vec<_> = rel.split('/').collect();
    let shape = matches!((parts[0], parts.len()), ("in", 2) | ("out", 3));
    (shape && parts.iter().all(|p| !p.is_empty() && *p != "." && *p != ".." && !p.contains('\\')))
        .then(|| side_dir(parts[0]))
        .flatten()
        .map(|d| parts[1..].iter().fold(d, |d, p| d.join(p)))
}
fn encode_segment(segment: &str) -> String {
    segment.bytes().map(|b| {
        if b.is_ascii_alphanumeric() || b"-_.".contains(&b) {
            (b as char).to_string()
        } else {
            format!("%{b:02X}")
        }
    }).collect()
}
pub(super) fn attachment(rel: &str) -> Value {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    let path = rel.split('/').map(encode_segment).collect::<Vec<_>>().join("/");
    json!({"name":name,"url":format!("/remote/chat/file/{path}"),"image":is_image(name)})
}
static HOME: OnceLock<PathBuf> = OnceLock::new();

pub(super) fn set_home(home: &std::path::Path) {
    let _ = HOME.set(home.to_owned());
}

pub(super) async fn page() -> impl IntoResponse {
    (
        [("cache-control", "no-store")],
        Html(include_str!("../../../integrations/remote/chat.html")),
    )
}

const OFFLINE: (StatusCode, &str) = (StatusCode::SERVICE_UNAVAILABLE, "连不上 LING，请稍后再试");

/// 连本机守护进程发一个请求，等它的回答（中间推过来的事件跳过）
async fn ask(method: &str, params: Value) -> Reply<Value> {
    let home = HOME.get().ok_or(OFFLINE)?;
    let info: Value = std::fs::read(home.join("daemon.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or(OFFLINE)?;
    let run = async {
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{}", info["port"])).await.ok()?;
        let hello = json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"token":info["token"],"client":"ling-app"}});
        ws.send(Message::Text(hello.to_string().into())).await.ok()?;
        ws.send(Message::Text(json!({"jsonrpc":"2.0","id":2,"method":method,"params":params}).to_string().into())).await.ok()?;
        while let Some(Ok(m)) = ws.next().await {
            let Ok(text) = m.to_text() else { continue };
            let Ok(v) = serde_json::from_str::<Value>(text) else { continue };
            if v["id"] == 1 && v.get("error").is_some() {
                return None;
            }
            if v["id"] == 2 {
                let _ = ws.close(None).await;
                return Some(v);
            }
        }
        None
    };
    let v = tokio::time::timeout(Duration::from_secs(10), run).await.ok().flatten().ok_or(OFFLINE)?;
    if v.get("error").is_some() {
        return Err((StatusCode::BAD_REQUEST, "LING 没收下这条消息，请重试"));
    }
    Ok(v["result"].clone())
}

/// 从聊天记录里挑出 App 发的消息和紧跟着的 LING 回复（下一条别处来的消息之前）
fn pick(records: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    let mut ours = false;
    for r in records {
        let text = r["data"]["text"].as_str().unwrap_or_default();
        match r["kind"].as_str() {
            Some("user") => {
                ours = r["data"]["source"] == SOURCE;
                if let Some(reply) = r["data"]["app_reply"].as_str() {
                    out.push(json!({"who":"ling","text":reply,"seq":r["seq"],"time":r["time"]}));
                }
                if ours {
                    let (body, files) = match text.split_once(ATTACHED) {
                        Some((body, list)) => (body, serde_json::from_str::<Vec<String>>(list).unwrap_or_default()),
                        None => (text, Vec::new()),
                    };
                    let files: Vec<Value> = files.iter()
                        .filter_map(|p| rel_of(p).map(|rel| attachment(&rel)))
                        .collect();
                    out.push(json!({"who":"me","text":body,"files":files,"seq":r["seq"],"time":r["time"]}));
                }
            }
            // LING 用 send_reply 主动发到网页 的
            Some("app_message") => {
                let files: Vec<Value> = r["data"]["file"].as_str().map(attachment).into_iter().collect();
                out.push(json!({"who":"ling","text":text,"files":files,"seq":r["seq"],"time":r["time"]}));
            }
            Some("assistant") if ours && !text.trim().is_empty() => {
                out.push(json!({"who":"ling","text":text,"seq":r["seq"],"time":r["time"]}));
            }
            _ => {}
        }
    }
    out
}

/// 最近的 App 对话：往前翻最多 10 页（每页 100 条记录），够 60 条就停
pub(super) async fn history(State(d): S, h: HeaderMap) -> Reply<Json<Value>> {
    if !remembered(&d, &h) {
        return Err((StatusCode::UNAUTHORIZED, "本设备没有登录"));
    }
    let mut records: Vec<Value> = Vec::new();
    let mut before = Value::Null;
    for _ in 0..10 {
        let page = ask("history", json!({"before":before,"limit":100})).await?;
        let Some(rows) = page.as_array().filter(|r| !r.is_empty()) else { break };
        before = rows[0]["seq"].clone();
        let full = rows.len() == 100;
        let mut rows = rows.clone();
        rows.extend(records);
        records = rows;
        if !full || pick(&records).len() >= 60 {
            break;
        }
    }
    let mut items = pick(&records);
    let skip = items.len().saturating_sub(60);
    items.drain(..skip);
    Ok(Json(json!({"items":items})))
}

pub(super) async fn send(State(d): S, h: HeaderMap, Json(v): Json<Value>) -> Reply<Json<Value>> {
    if !remembered(&d, &h) {
        return Err((StatusCode::UNAUTHORIZED, "本设备没有登录"));
    }
    let mut text = v["text"].as_str().unwrap_or("").trim().to_owned();
    let files: Vec<PathBuf> = v["files"].as_array().into_iter().flatten().take(9)
        .filter_map(|f| f.as_str().filter(|f| f.starts_with("in/")).and_then(safe))
        .filter(|p| p.is_file())
        .collect();
    if (text.is_empty() && files.is_empty()) || text.chars().count() > 4000 {
        return Err((StatusCode::BAD_REQUEST, "消息为空或太长"));
    }
    // 图片交给 LING 看（data URL）；所有附件的本机路径也写进正文，LING 要转发、处理时用
    let mut images = Vec::new();
    for f in &files {
        if let Ok(bytes) = std::fs::read(f) && bytes.len() <= 20_000_000 {
            let mime = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") { "image/png" }
                else if bytes.starts_with(b"\xff\xd8\xff") { "image/jpeg" }
                else if bytes.starts_with(b"GIF8") { "image/gif" }
                else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") { "image/webp" }
                else { continue };
            use base64::Engine;
            images.push(format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes)));
        }
    }
    if !files.is_empty() {
        if text.is_empty() {
            text = if images.len() == files.len() { "我从网页发来了图片。".into() } else { "我从网页发来了文件。".into() };
        }
        let paths: Vec<String> = files.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        text.push_str(ATTACHED);
        text.push_str(&serde_json::to_string(&paths).unwrap_or_default());
    }
    let id = v["id"].as_str().filter(|s| !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    let mut params = json!({"text":text,"source":SOURCE,"images":images});
    if let Some(id) = id {
        params["client_id"] = json!(format!("app-{id}"));
    }
    let r = ask("send_message", params).await?;
    Ok(Json(json!({"seq":r["seq"]})))
}

/// App 传文件：请求体就是文件本身，文件名放网址 ?name=；照统一规则存进 Input（图片 App-日期-编号，文件 App-原名），
/// 回相对路径 in/文件名，发消息时带上
pub(super) async fn upload(State(d): S, h: HeaderMap, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Reply<Json<Value>> {
    if !remembered(&d, &h) {
        return Err((StatusCode::UNAUTHORIZED, "本设备没有登录"));
    }
    if body.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "文件是空的"));
    }
    let name: String = q.get("name").map(|n| n.as_str()).unwrap_or("file")
        .chars().filter(|c| !matches!(c, '/' | '\\' | '\0')).take(120).collect();
    let name = if name.is_empty() || name.starts_with('.') { format!("file{name}") } else { name };
    let home = HOME.get().ok_or(OFFLINE)?;
    let what = if is_image(&name) {
        ling_store::Received::Image(name.rsplit('.').next().unwrap_or("jpg"))
    } else {
        ling_store::Received::File(&name)
    };
    let path = ling_store::received_path(home, "App", None, what)
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "保存失败，请重试"))?;
    let stored = path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_owned();
    let rel = format!("in/{stored}");
    let name = stored;
    let saved = std::fs::write(&path, &body).is_ok();
    if !saved {
        return Err((StatusCode::INTERNAL_SERVER_ERROR, "保存失败，请重试"));
    }
    Ok(Json(json!({"file":rel,"name":name,"image":is_image(&name)})))
}

/// 取附件：图片直接显示，其他文件按下载给（App 会弹出分享 / 存储）
pub(super) async fn file(State(d): S, h: HeaderMap, UrlPath(rel): UrlPath<String>) -> Response {
    if !remembered(&d, &h) {
        return (StatusCode::UNAUTHORIZED, "本设备没有登录").into_response();
    }
    let Some(bytes) = safe(&rel).and_then(|p| std::fs::read(p).ok()) else {
        return (StatusCode::NOT_FOUND, "文件不在了").into_response();
    };
    let name = rel.rsplit('/').next().unwrap_or("file");
    let ext = name.rsplit('.').next().map(str::to_ascii_lowercase).unwrap_or_default();
    let mime = match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "pdf" => "application/pdf",
        "txt" | "md" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    };
    let encoded = encode_segment(name);
    let disposition = if is_image(name) { "inline".to_owned() } else { format!("attachment; filename*=UTF-8''{encoded}") };
    let mut headers = HeaderMap::new();
    headers.insert("content-type", mime.parse().unwrap());
    headers.insert("cache-control", "private, max-age=86400".parse().unwrap());
    if let Ok(v) = disposition.parse() {
        headers.insert("content-disposition", v);
    }
    (headers, bytes).into_response()
}

#[cfg(test)]
mod tests {
    #[test]
    fn picks_app_messages_and_their_replies_only() {
        use serde_json::json;
        let r = |seq: u64, kind: &str, source: &str, text: &str| json!({"seq":seq,"kind":kind,"time":"t","data":{"source":source,"text":text}});
        super::set_home(&std::env::temp_dir().join("ling-chat-test"));
        let photo = super::side_dir("in").unwrap().join("App-2026.12.14-01.jpg").to_string_lossy().into_owned();
        let records = vec![
            r(1, "assistant", "", "早先的回复"),
            r(2, "user", "app", "你好"),
            r(3, "assistant", "", "在呢"),
            r(4, "user", "wechat", "微信来的"),
            r(5, "assistant", "", "回微信"),
            r(6, "user", "app", "再问一句"),
            r(8, "app_message", "", "主动发到网页"),
            json!({"seq":9,"kind":"user","time":"t","data":{"source":"app","text":format!("看这个\n网页附件（本机路径）：{}", json!([photo]))}}),
            json!({"seq":10,"kind":"app_message","time":"t","data":{"text":"","file":"out/cd/report.pdf"}}),
            json!({"seq":11,"kind":"user","time":"t","data":{"source":"dot","text":"任务结果","app_reply":"Dot 已完成"}}),
            r(12, "user", "grok", "任务进度"),
            json!({"seq":13,"kind":"user","time":"t","data":{"source":"grok","text":"任务结果","app_reply":"Grok 已完成"}}),
        ];
        let got = super::pick(&records);
        let texts: Vec<_> = got.iter().map(|v| v["text"].as_str().unwrap()).collect();
        assert_eq!(texts, ["你好", "在呢", "再问一句", "主动发到网页", "看这个", "", "Dot 已完成", "Grok 已完成"]);
        assert_eq!(got[4]["files"][0]["url"], "/remote/chat/file/in/App-2026.12.14-01.jpg");
        assert_eq!(got[4]["files"][0]["image"], true);
        assert_eq!(got[5]["files"][0]["name"], "report.pdf");
        assert_eq!(got[5]["files"][0]["image"], false);
        assert_eq!(got[1]["who"], "ling");
        assert!(super::safe("in/App-学生名单.xlsx").is_some());
        assert!(super::safe("in/x/旧格式.jpg").is_none() && super::safe("in/..").is_none());
        assert!(super::safe("out/cd/report.pdf").is_some() && super::safe("out/report.pdf").is_none());
    }
}
