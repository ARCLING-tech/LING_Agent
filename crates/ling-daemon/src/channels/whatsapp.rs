use super::*;
use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Query, State as HttpState},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use ring::hmac;
use std::collections::HashMap;
type HttpResult<T> = std::result::Result<T, StatusCode>;
async fn verify(
    HttpState(ch): HttpState<Arc<Channel>>,
    Query(q): Query<HashMap<String, String>>,
) -> HttpResult<String> {
    if q.get("hub.mode").map(String::as_str) != Some("subscribe")
        || q.get("hub.verify_token") != ch.a.extra.get(1)
    {
        return Err(StatusCode::FORBIDDEN);
    }
    q.get("hub.challenge")
        .cloned()
        .ok_or(StatusCode::BAD_REQUEST)
}
fn authentic(secret: &str, headers: &HeaderMap, body: &[u8]) -> bool {
    let Some(signature) = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("sha256="))
        .and_then(|s| hex::decode(s).ok())
    else {
        return false;
    };
    hmac::verify(
        &hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes()),
        body,
        &signature,
    )
    .is_ok()
}
async fn incoming(
    HttpState(ch): HttpState<Arc<Channel>>,
    headers: HeaderMap,
    body: Bytes,
) -> HttpResult<StatusCode> {
    if !authentic(&ch.a.extra[0], &headers, &body) {
        return Err(StatusCode::FORBIDDEN);
    }
    let v: Value = serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    if v["object"] == "whatsapp_business_account" {
        for change in v["entry"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|entry| entry["changes"].as_array().into_iter().flatten())
        {
            let data = &change["value"];
            if change["field"] != "messages" || data["metadata"]["phone_number_id"] != ch.a.id {
                continue;
            }
            for msg in data["messages"].as_array().into_iter().flatten() {
                if let Some(m) =
                    super::events::parse("whatsapp", msg).map_err(|_| StatusCode::BAD_REQUEST)?
                {
                    ch.ingest(m)
                        .await
                        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
                }
            }
        }
    }
    Ok(StatusCode::OK)
}
pub(super) async fn listen(ch: Arc<Channel>) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 47829))
        .await
        .context("WhatsApp 本地回调端口无法监听")?;
    let app = Router::new()
        .route("/whatsapp", get(verify).post(incoming))
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .with_state(ch);
    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;
    #[test]
    fn signature_covers_exact_callback_bytes() {
        let body = b"event";
        let mut headers = HeaderMap::new();
        assert!(!authentic("secret", &headers, body));
        let digest = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, b"secret"), body);
        headers.insert(
            "x-hub-signature-256",
            format!("sha256={}", hex::encode(digest.as_ref()))
                .parse()
                .unwrap(),
        );
        assert!(authentic("secret", &headers, body));
        assert!(!authentic("secret", &headers, b"changed"));
    }
}
