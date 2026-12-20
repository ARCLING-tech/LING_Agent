//! 联络员的独立只投递连接器。仅监听本机，由 Funnel 转发。
use anyhow::{Result, ensure};
use axum::{Router, body::Bytes, extract::{DefaultBodyLimit, State}, http::{HeaderMap, StatusCode}, response::{IntoResponse, Response}, routing::post};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc, time::Duration};
use tokio::{net::TcpListener, sync::{mpsc, oneshot}};
use tokio_util::sync::CancellationToken;

pub(crate) struct Delivery {
    pub task: Option<(String, Phase)>,
    pub id: String,
    pub text: String,
    pub receipt: oneshot::Sender<Result<u64, &'static str>>,
}

#[derive(Clone, Copy, serde::Deserialize, serde::Serialize, PartialEq, Debug)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Phase { Progress, Final }

#[derive(Clone)]
struct Inbox { bearer: Arc<String>, tx: mpsc::Sender<Delivery> }

pub(crate) async fn start(home: &Path, stop: CancellationToken) -> Result<mpsc::Receiver<Delivery>> {
    let (tx, rx) = mpsc::channel(16);
    let key = match std::fs::read_to_string(home.join("grok-push.key")) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(rx),
        Err(e) => return Err(e.into()),
    };
    let key = key.trim();
    ensure!(key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()), "Grok 主动收件凭据格式错误");
    let listener = TcpListener::bind("127.0.0.1:47836").await?;
    let app = Router::new().route("/", post(handle)).route("/grok/mcp", post(handle))
        .layer(DefaultBodyLimit::max(32 * 1024))
        .with_state(Inbox { bearer: Arc::new(format!("Bearer {key}")), tx });
    tokio::spawn(async move { axum::serve(listener, app).with_graceful_shutdown(stop.cancelled_owned()).await });
    Ok(rx)
}

fn rpc(id: &Value, field: &str, value: Value) -> Response {
    let mut body = json!({"jsonrpc":"2.0","id":id});
    body[field] = value;
    ([(axum::http::header::CONTENT_TYPE,"application/json")], body.to_string()).into_response()
}

async fn handle(State(inbox): State<Inbox>, headers: HeaderMap, body: Bytes) -> Response {
    if headers.get("authorization").map(|v| v.as_bytes()) != Some(inbox.bearer.as_bytes()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let req: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return rpc(&Value::Null,"error",json!({"code":-32700,"message":"Invalid JSON"})),
    };
    let id = &req["id"];
    if req["jsonrpc"] != "2.0" { return StatusCode::BAD_REQUEST.into_response(); }
    let result = match req["method"].as_str().unwrap_or_default() {
        "notifications/initialized" | "notifications/cancelled" => return StatusCode::ACCEPTED.into_response(),
        "initialize" => {
            let version = match req["params"]["protocolVersion"].as_str() {
                Some(v @ ("2025-03-26" | "2025-06-18" | "2025-11-25")) => v,
                _ => "2025-11-25",
            };
            json!({"protocolVersion":version,"capabilities":{"tools":{}},"serverInfo":{"name":"ling-inbox","version":"1.0"}})
        },
        "ping" => json!({}),
        "tools/list" => json!({"tools":[{"name":"send_to_ling","description":"向 LING 投递。独立通知只填 message_id 和 text；任务更新另填原 task_id 和 phase（progress 或 final）。重试沿用同一 message_id。","inputSchema":{"type":"object","properties":{"task_id":{"type":"string","format":"uuid"},"phase":{"type":"string","enum":["progress","final"]},"message_id":{"type":"string","format":"uuid"},"text":{"type":"string","minLength":1,"maxLength":4000}},"required":["message_id","text"],"additionalProperties":false}}]}),
        "tools/call" if req["params"]["name"] == "send_to_ling" => {
            let args = &req["params"]["arguments"];
            let message_id = args["message_id"].as_str().and_then(|s| uuid::Uuid::parse_str(s).ok());
            let text = args["text"].as_str().map(str::trim).unwrap_or("");
            let Some(message_id) = message_id.filter(|_| !text.is_empty() && text.chars().count() <= 4000) else {
                return rpc(id,"error",json!({"code":-32602,"message":"需要 UUID 和 1 至 4000 字的正文"}));
            };
            let task = match (args.get("task_id"), args.get("phase")) {
                (None, None) => None,
                (Some(t), Some(p)) => match (t.as_str().and_then(|s| uuid::Uuid::parse_str(s).ok()), serde_json::from_value(p.clone())) {
                    (Some(uuid), Ok(phase)) => Some((uuid.to_string(), phase)),
                    _ => return rpc(id,"error",json!({"code":-32602,"message":"任务编号或阶段无效"})),
                },
                _ => return rpc(id,"error",json!({"code":-32602,"message":"任务编号与阶段必须一起填写"})),
            };
            let (receipt, ack) = oneshot::channel();
            if inbox.tx.try_send(Delivery { task, id: message_id.to_string(), text: text.into(), receipt }).is_err() {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            match tokio::time::timeout(Duration::from_secs(15), ack).await {
                Ok(Ok(Ok(seq))) => json!({"content":[{"type":"text","text":format!("LING 已收件，记录 {seq}")}]}),
                Ok(Ok(Err(message))) => json!({"isError":true,"content":[{"type":"text","text":message}]}),
                _ => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        },
        _ => return rpc(id,"error",json!({"code":-32601,"message":"Method or tool not found"})),
    };
    rpc(id,"result",result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn authentication_and_durable_receipt() {
        let (tx, mut rx) = mpsc::channel(1);
        let inbox = Inbox { bearer: Arc::new("Bearer test".into()), tx };
        let id = uuid::Uuid::new_v4().to_string();
        let call = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"send_to_ling","arguments":{"message_id":id,"text":"独立通知"}}});
        let body = Bytes::from(call.to_string());
        let mut headers = HeaderMap::new();
        assert_eq!(handle(State(inbox.clone()),headers.clone(),body.clone()).await.status(), StatusCode::UNAUTHORIZED);
        assert!(rx.try_recv().is_err());
        headers.insert("authorization","Bearer test".parse().unwrap());
        let response = tokio::spawn(handle(State(inbox),headers,body));
        let received = rx.recv().await.unwrap();
        assert_eq!(received.id,id);
        assert_eq!(received.text,"独立通知");
        assert!(!response.is_finished());
        received.receipt.send(Ok(42)).unwrap();
        let body = axum::body::to_bytes(response.await.unwrap().into_body(),4096).await.unwrap();
        let result: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(result["result"]["content"][0]["text"],"LING 已收件，记录 42");
    }
}
