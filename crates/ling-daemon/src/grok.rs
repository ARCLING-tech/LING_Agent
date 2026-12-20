//! LING 通过专用例程把文字交给 Grok 联络员。HTTP 接收回执与 Bot 回信分开记录。
pub(crate) mod inbox;
pub(crate) mod push;
use anyhow::{Context, Result, ensure};
use reqwest::{Client, Url, redirect::Policy};
use ling_store::{Store, private_write};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

#[derive(Serialize, Deserialize)]
struct Webhook {
    url: String,
    key: String,
}

pub fn configure(home: &Path, url: String, key: String) -> Result<()> {
    let url = Url::parse(url.trim()).map_err(|_| anyhow::anyhow!("Webhook 地址格式无效"))?;
    ensure!(url.scheme() == "https" && url.host_str() == Some("api2.cursor.sh")
        && url.path().starts_with("/automations/webhook/") && !url.path().ends_with('/')
        && url.username().is_empty() && url.password().is_none() && url.query().is_none()
        && url.fragment().is_none() && url.port_or_known_default() == Some(443),
        "请使用 Grok 例程提供的官方 HTTPS POST 地址");
    let key = key.trim().strip_prefix("Bearer ").unwrap_or(key.trim());
    ensure!(!key.is_empty() && key.bytes().all(|c| c.is_ascii_graphic()), "Webhook 密钥格式无效");
    private_write(&home.join("grok-webhook.json"), &serde_json::to_vec(&Webhook {
        url: url.to_string(), key: key.to_owned()
    })?)
}

pub(super) async fn send(store: Store, args: Value) -> Result<Value> {
    let cfg: Webhook = serde_json::from_slice(&std::fs::read(store.home().join("grok-webhook.json"))
        .context("尚未配置 LING 联络员的 Webhook")?).context("Grok 配置无效")?;
    let text = args["text"].as_str().map(str::trim).filter(|s| !s.is_empty() && s.chars().count() <= 4000)
        .context("请填写 1 至 4000 字的消息")?;
    let id = uuid::Uuid::new_v4().to_string();
    let payload = json!({"message_id":id,"conversation_id":id,"from":"LING","text":text,
        "task_id":id,"delivery_instruction":"任务回传统一使用「LING 主动收件」的 send_to_ling。每次调用带本任务原 task_id、一个新的 message_id（UUID）、phase 和自然语言 text。有进度用 progress，全部完成或无法继续时用 final 并附完整结果。重试同一条沿用其 message_id。只在连接器签收后算已交付，光在聊天里回复无法到达 LING。正文直接写内容。 "});
    let client = Client::builder().timeout(Duration::from_secs(25)).redirect(Policy::none()).build()?;
    store.append("grok_outgoing",json!({"id":id,"text":text,"source":args["source"],"input":args["input"],"wait_for_reply":true}))?;
    let result = client.post(cfg.url).bearer_auth(cfg.key).json(&payload).send().await;
    let status = result.as_ref().ok().map(|r|r.status().as_u16());
    store.append("grok_dispatch",json!({"id":id,"http_status":status}))?;
    match status {
        Some(200) => Ok(json!({"id":id,"state":"例程已接收"})),
        Some(code) => anyhow::bail!("Grok 例程返回 HTTP {code}，未确认接收"),
        None => anyhow::bail!("无法确认 Grok 是否已接收，消息编号 {id}，请勿重复发送"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::post};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn webhook_acceptance_is_not_an_answer() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), "")?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/routine", listener.local_addr()?);
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let app = Router::new().route("/routine", post(move |headers: axum::http::HeaderMap, body: String| async move {
            assert_eq!(headers["authorization"], "Bearer test");
            tx.send(serde_json::from_str::<Value>(&body).unwrap()).await.unwrap();
            "accepted"
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        private_write(&dir.path().join("grok-webhook.json"), &serde_json::to_vec(&Webhook{url,key:"test".into()})?)?;
        let result = send(store.clone(), json!({"text":"测试文字","source":"telegram","input":21})).await?;
        let sent = rx.recv().await.unwrap();
        assert_eq!(sent["text"], "测试文字");
        assert_eq!(result["id"], sent["conversation_id"]);
        let rows = store.records()?;
        assert_eq!(rows[0].data["input"], 21);
        assert_eq!(rows[1].data["http_status"], 200);
        assert!(result.get("answer").is_none());
        server.abort();
        Ok(())
    }
}
