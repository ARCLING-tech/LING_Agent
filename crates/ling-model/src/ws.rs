//! 子 Agent 的 GPT 长连接（照 Codex 的 responses websocket v2）。
//! 一个子任务开一条 WebSocket 连到 chatgpt.com/backend-api/codex/responses，整个任务一直用它：
//! 每一步只发新增的条目，带上一步的 response id（previous_response_id），图片和前面的内容都不重传。
//! 前台不用（它是一条聊天聊到底、经常断断续续）。连不上、断了或对不上就退回普通请求，不影响任务。
use serde_json::Value;
use std::sync::Arc;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use tokio_rustls::{TlsConnector, client::TlsStream, rustls};
use tokio_tungstenite::{
    WebSocketStream, client_async_with_config,
    tungstenite::{client::IntoClientRequest, http::HeaderValue, protocol::WebSocketConfig},
};

const HOST: &str = "chatgpt.com";
const URL: &str = "wss://chatgpt.com/backend-api/codex/responses";
/// Codex 用的长连接协议版本（client.rs RESPONSES_WEBSOCKETS_V2_BETA_HEADER_VALUE）
const BETA: &str = "responses_websockets=2026-02-06";

pub(crate) type Conn = WebSocketStream<TlsStream<TcpStream>>;

/// 上一次请求留下的：除 input 以外的请求内容、发过的全部条目加模型回的条目、response id。
/// 下一次请求的条目开头和它一模一样，才只发后面新增的。
pub(crate) struct Last {
    pub props: Value,
    pub items: Vec<Value>,
    pub response_id: String,
}

#[derive(Default)]
pub struct Session {
    pub(crate) conn: Option<Conn>,
    pub(crate) last: Option<Last>,
    /// 连不上过一次，这个任务就不再试，直接用普通请求
    pub(crate) disabled: bool,
    /// 统计：几次只发增量、几次整段发（写日志用）
    pub(crate) incremental: u32,
    pub(crate) full: u32,
}

/// 只发新增的条目：同样的设置、开头和上次完全一样才行，否则返回 None（整段发）
pub(crate) fn increment<'a>(last: Option<&Last>, props: &Value, input: &'a [Value]) -> Option<(String, &'a [Value])> {
    let last = last?;
    if last.response_id.is_empty() || &last.props != props || input.len() < last.items.len() {
        return None;
    }
    let (head, tail) = input.split_at(last.items.len());
    (head == last.items.as_slice()).then(|| (last.response_id.clone(), tail))
}

/// 经代理（http://host:port，CONNECT 隧道）或直连打开 TLS，再握手 WebSocket
pub(crate) async fn connect(proxy: &str, token: &str, account: &str, session: &str) -> Result<Conn, String> {
    let tcp = match proxy.trim().strip_prefix("http://").map(|p| p.trim_end_matches('/')) {
        Some(addr) if !addr.is_empty() => {
            let mut tcp = TcpStream::connect(addr).await.map_err(|e| format!("连不上代理 {addr}：{e}"))?;
            tcp.write_all(format!("CONNECT {HOST}:443 HTTP/1.1\r\nHost: {HOST}:443\r\n\r\n").as_bytes()).await.map_err(|e| e.to_string())?;
            let mut reply = Vec::new();
            let mut byte = [0u8; 1];
            while !reply.ends_with(b"\r\n\r\n") {
                if reply.len() > 8192 || tcp.read(&mut byte).await.map_err(|e| e.to_string())? == 0 {
                    return Err("代理没有正常回应".into());
                }
                reply.push(byte[0]);
            }
            let status = String::from_utf8_lossy(&reply);
            if !status.split_whitespace().nth(1).is_some_and(|code| code == "200") {
                return Err(format!("代理拒绝了隧道：{}", status.lines().next().unwrap_or_default()));
            }
            tcp
        }
        Some(_) | None if proxy.trim().is_empty() => TcpStream::connect((HOST, 443)).await.map_err(|e| format!("连不上 {HOST}：{e}"))?,
        _ => return Err(format!("长连接只支持 http:// 代理：{proxy}")),
    };
    tcp.set_nodelay(true).ok();
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    let name = rustls::pki_types::ServerName::try_from(HOST).map_err(|e| e.to_string())?;
    let stream = TlsConnector::from(Arc::new(tls)).connect(name, tcp).await.map_err(|e| format!("TLS 握手失败：{e}"))?;
    let mut request = URL.into_client_request().map_err(|e| e.to_string())?;
    let headers = request.headers_mut();
    let value = |text: &str| HeaderValue::from_str(text).map_err(|e| e.to_string());
    headers.insert("authorization", value(&format!("Bearer {token}"))?);
    headers.insert("chatgpt-account-id", value(account)?);
    headers.insert("originator", value(ling_store::names::ORIGINATOR)?);
    headers.insert("session-id", value(session)?);
    headers.insert("openai-beta", value(BETA)?);
    let mut config = WebSocketConfig::default();
    config.max_message_size = Some(256 << 20);
    config.max_frame_size = Some(64 << 20);
    let (conn, _) = client_async_with_config(request, stream, Some(config)).await.map_err(|e| format!("长连接握手失败：{e}"))?;
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn only_new_items_when_prefix_matches() {
        let props = json!({"model":"gpt-x","instructions":"i"});
        let a = json!({"role":"user","content":"做事"});
        let call = json!({"type":"function_call","call_id":"c1","name":"view_image","arguments":"{}"});
        let out = json!({"type":"function_call_output","call_id":"c1","output":"图"});
        let last = Last { props: props.clone(), items: vec![a.clone(), call.clone()], response_id: "resp_1".into() };
        let input = vec![a.clone(), call.clone(), out.clone()];
        let (id, tail) = increment(Some(&last), &props, &input).unwrap();
        assert_eq!((id.as_str(), tail), ("resp_1", &input[2..]));
        // 设置变了、开头不一样、条目变少 → 整段发
        assert!(increment(Some(&last), &json!({"model":"gpt-y","instructions":"i"}), &input).is_none());
        assert!(increment(Some(&last), &props, &[json!({"role":"user","content":"别的"}), call.clone(), out]).is_none());
        assert!(increment(Some(&last), &props, &[a]).is_none());
        assert!(increment(None, &props, &input).is_none());
    }
}
