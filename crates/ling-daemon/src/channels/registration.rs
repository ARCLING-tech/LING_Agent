//! 飞书个人机器人设备授权，只有显式 login --qr 时才访问注册接口。
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::io::Write;
pub async fn feishu_qr(home: &Path) -> Result<()> {
    use qrcode::{QrCode, render::unicode::Dense1x2};
    let http = Client::builder().timeout(Duration::from_secs(20)).build()?;
    let endpoint = "https://accounts.feishu.cn/oauth/v1/app/registration";
    let v = json_response(http.post(endpoint).form(&[
        ("action", "begin"),
        ("archetype", "PersonalAgent"),
        ("auth_method", "client_secret"),
        ("request_user_info", "open_id"),
    ]))
    .await?;
    let code = field(&v, "device_code")?;
    let mut url = reqwest::Url::parse(field(&v, "verification_uri_complete")?)?;
    let addons = json!({"preset":false,"scopes":{"tenant":["im:message.p2p_msg:readonly","im:message:send_as_bot","im:resource"]},"events":{"items":{"tenant":["im.message.receive_v1"]}}});
    let mut zip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    zip.write_all(&serde_json::to_vec(&addons)?)?;
    url.query_pairs_mut()
        .append_pair("from", "sdk")
        .append_pair("tp", "sdk")
        .append_pair("source", "LING")
        .append_pair("createOnly", "true")
        .append_pair("name", "LING")
        .append_pair("addons", &URL_SAFE_NO_PAD.encode(zip.finish()?));
    println!("请用飞书扫码确认，也可在飞书打开以下地址：\n{url}");
    let qr = QrCode::new(url.as_str())?
        .render::<Dense1x2>()
        .quiet_zone(true)
        .build();
    for line in qr.lines() {
        println!("\x1b[30;47m{line}\x1b[0m");
    }
    let mut interval = v["interval"].as_u64().unwrap_or(5).clamp(1, 60);
    let deadline = tokio::time::Instant::now()
        + Duration::from_secs(v["expire_in"].as_u64().unwrap_or(600).min(1800));
    while tokio::time::Instant::now() < deadline {
        sleep(Duration::from_secs(interval)).await;
        // 设备授权尚未完成时，平台可能用 HTTP 400 携带 authorization_pending。
        let poll: Value = http
            .post(endpoint)
            .form(&[("action", "poll"), ("device_code", code)])
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("飞书授权网络请求失败"))?
            .json()
            .await
            .map_err(|_| anyhow::anyhow!("飞书授权响应格式无效"))?;
        if let (Ok(id), Ok(secret)) = (field(&poll, "client_id"), field(&poll, "client_secret")) {
            println!("{}", setup(home, "feishu", vec![id.into(), secret.into()])?);
            return Ok(());
        }
        match poll["error"].as_str() {
            None | Some("authorization_pending") => (),
            Some("slow_down") => interval += 5,
            _ => bail!("飞书授权已拒绝或失效，请重新运行绑定命令"),
        }
    }
    bail!("飞书授权已过期")
}
