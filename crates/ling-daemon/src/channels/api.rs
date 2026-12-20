use super::*;
use aes::{
    Aes256,
    cipher::{BlockCipherDecrypt, KeyInit},
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use md5::Md5;
use reqwest::{Url, multipart};

const FS: &str = "https://open.feishu.cn/open-apis";
const DD: &str = "https://api.dingtalk.com";
pub(super) const GRAPH: &str = "https://graph.facebook.com/v23.0";
fn segment(s: &str) -> Result<&str> {
    ensure!(
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
            && s != "."
            && s != "..",
        "平台资源编号无效"
    );
    Ok(s)
}
fn media_url(s: &str, domains: &[&str]) -> Result<Url> {
    let s = if s.starts_with("//") {
        format!("https:{s}")
    } else {
        s.into()
    };
    let u = Url::parse(&s)?;
    let host = u.host_str().context("附件地址无效")?;
    ensure!(
        matches!(u.scheme(), "https" | "http")
            && domains
                .iter()
                .any(|d| host == *d || host.ends_with(&format!(".{d}"))),
        "非平台附件地址"
    );
    let mut u = u;
    u.set_scheme("https")
        .map_err(|_| anyhow::anyhow!("无效链接"))?;
    Ok(u)
}
impl Channel {
    pub(super) fn qq_base(&self) -> &str {
        if self.a.extra[0] == "sandbox" {
            "https://sandbox.api.sgroup.qq.com"
        } else {
            "https://api.sgroup.qq.com"
        }
    }
    pub(super) async fn token(&self) -> Result<String> {
        let mut cache = self.token_cache.lock().await;
        if let Some((end, t)) = &*cache
            && *end > std::time::Instant::now()
        {
            return Ok(t.clone());
        }
        let (url, body, key) = match self.name {
            "feishu" => (
                "https://open.feishu.cn/open-apis/auth/v3/tenant_access_token/internal",
                json!({"app_id":self.a.id,"app_secret":self.a.secret}),
                "tenant_access_token",
            ),
            "dingtalk" => (
                "https://api.dingtalk.com/v1.0/oauth2/accessToken",
                json!({"appKey":self.a.id,"appSecret":self.a.secret}),
                "accessToken",
            ),
            "qq" => (
                "https://bots.qq.com/app/getAppAccessToken",
                json!({"appId":self.a.id,"clientSecret":self.a.secret}),
                "access_token",
            ),
            "whatsapp" => return Ok(self.a.secret.clone()),
            _ => bail!("此渠道使用长连接鉴权"),
        };
        let v = json_response(self.http.post(url).json(&body)).await?;
        let t = field(&v, key)?.to_owned();
        let ttl = ["expire", "expires_in", "expireIn"]
            .iter()
            .find_map(|k| v[*k].as_u64().or_else(|| v[*k].as_str()?.parse().ok()))
            .unwrap_or(300);
        *cache = Some((
            std::time::Instant::now() + Duration::from_secs(ttl.saturating_sub(60).min(7200)),
            t.clone(),
        ));
        Ok(t)
    }
    pub(super) async fn download(&self, r: &Route, f: &Attachment) -> Result<(Vec<u8>, String)> {
        let req = match self.name {
            "feishu" => self
                .http
                .get(format!(
                    "{FS}/im/v1/messages/{}/resources/{}",
                    segment(&r.mid)?,
                    segment(&f.key)?
                ))
                .query(&[("type", if f.image { "image" } else { "file" })])
                .bearer_auth(self.token().await?),
            "dingtalk" => {
                let v = json_response(
                    self.http
                        .post(format!("{DD}/v1.0/robot/messageFiles/download"))
                        .header("x-acs-dingtalk-access-token", self.token().await?)
                        .json(&json!({"downloadCode":f.key,"robotCode":self.a.id})),
                )
                .await?;
                self.http.get(field(&v, "downloadUrl")?)
            }
            "wecom" => self.http.get(media_url(
                &f.key,
                &[
                    "weixin.qq.com",
                    "wecom.work",
                    "qpic.cn",
                    "qq.com",
                    "wework.qpic.cn",
                ],
            )?),
            "qq" => self.http.get(media_url(
                &f.key,
                &[
                    "qq.com",
                    "qpic.cn",
                    "qqbot.cn",
                    "qq.com.cn",
                    "gtimg.cn",
                    "gtimg.com",
                ],
            )?),
            "whatsapp" => {
                let t = self.token().await?;
                let v = json_response(
                    self.http
                        .get(format!("{GRAPH}/{}", segment(&f.key)?))
                        .bearer_auth(&t),
                )
                .await?;
                self.http
                    .get(media_url(
                        field(&v, "url")?,
                        &["facebook.com", "fbcdn.net", "fbsbx.com", "whatsapp.net"],
                    )?)
                    .bearer_auth(t)
            }
            _ => bail!("未知渠道"),
        };
        let mut resp = response(req).await?;
        let name = if !f.name.is_empty() {
            f.name.clone()
        } else {
            resp.headers()
                .get("content-disposition")
                .and_then(|h| h.to_str().ok())
                .and_then(filename)
                .unwrap_or_else(|| "附件".into())
        };
        const MAX: usize = 100 * 1024 * 1024;
        ensure!(resp.content_length().unwrap_or(0) <= MAX as u64, "附件太大");
        let mut data = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("附件下载中断"))?
        {
            ensure!(chunk.len() <= MAX - data.len(), "附件太大");
            data.extend_from_slice(&chunk);
        }
        if !f.aes.is_empty() {
            decrypt(&mut data, &f.aes)?;
        }
        Ok((data, name))
    }
    pub(super) async fn send_part(&self, r: &Route, id: &str, part: Part<'_>) -> Result<()> {
        let (text, image, name, data) = match part {
            Part::Text(t) => (Some(t), false, String::new(), vec![]),
            Part::Photo(b) => {
                let fmt = image::guess_format(&b)?;
                (None, true, format!("LING.{}", fmt.extensions_str()[0]), b)
            }
            Part::Document(n, b) => (None, false, n.into(), b),
        };
        let mime = mime_guess::from_path(&name)
            .first_or_octet_stream()
            .to_string();
        match self.name {
            "feishu" => {
                let token = self.token().await?;
                let (kind, content) = if let Some(t) = text {
                    ("text", json!({"text":t}))
                } else {
                    let (kind, api, key, form) = if image {
                        (
                            "image",
                            "images",
                            "image_key",
                            multipart::Form::new().text("image_type", "message"),
                        )
                    } else {
                        (
                            "file",
                            "files",
                            "file_key",
                            multipart::Form::new()
                                .text("file_type", "stream")
                                .text("file_name", name.clone()),
                        )
                    };
                    let form = form.part(
                        kind,
                        multipart::Part::bytes(data)
                            .file_name(name)
                            .mime_str(&mime)?,
                    );
                    let res = json_response(
                        self.http
                            .post(format!("{FS}/im/v1/{api}"))
                            .bearer_auth(&token)
                            .multipart(form),
                    )
                    .await?;
                    (kind, json!({(key):field(&res["data"],key)?}))
                };
                json_response(self.http.post(format!("{FS}/im/v1/messages")).query(&[("receive_id_type","open_id")]).bearer_auth(token).json(&json!({"receive_id":r.peer,"msg_type":kind,"content":content.to_string(),"uuid":hex::encode(&Sha256::digest(id)[..16])}))).await?;
            }
            "dingtalk" => {
                let token = self.token().await?;
                let (key, param) = if let Some(t) = text {
                    ("sampleText", json!({"content":t}))
                } else {
                    let form = multipart::Form::new().part(
                        "media",
                        multipart::Part::bytes(data)
                            .file_name(name.clone())
                            .mime_str(&mime)?,
                    );
                    let v = json_response(
                        self.http
                            .post("https://oapi.dingtalk.com/media/upload")
                            .query(&[
                                ("access_token", token.as_str()),
                                ("type", if image { "image" } else { "file" }),
                            ])
                            .multipart(form),
                    )
                    .await?;
                    let media = field(&v, "media_id")?;
                    if image {
                        ("sampleImageMsg", json!({"photoURL":media}))
                    } else {
                        (
                            "sampleFile",
                            json!({"mediaId":media,"fileName":name,"fileType":Path::new(&name).extension().and_then(|v|v.to_str()).unwrap_or("bin")}),
                        )
                    }
                };
                let v=json_response(self.http.post(format!("{DD}/v1.0/robot/oToMessages/batchSend")).header("x-acs-dingtalk-access-token",token).json(&json!({"robotCode":self.a.id,"userIds":[r.peer],"msgKey":key,"msgParam":param.to_string()}))).await?;
                ensure!(
                    v["invalidStaffIdList"].as_array().is_none_or(Vec::is_empty)
                        && v["flowControlledStaffIdList"]
                            .as_array()
                            .is_none_or(Vec::is_empty)
                        && v["processQueryKey"].is_string(),
                    "钉钉未接受消息"
                );
            }
            "qq" => {
                let base = format!("{}/v2/users/{}", self.qq_base(), segment(&r.peer)?);
                let auth = format!("QQBot {}", self.token().await?);
                let mut body = if let Some(t) = text {
                    json!({"msg_type":0,"content":t})
                } else {
                    let upload=json_response(self.http.post(format!("{base}/files")).header("Authorization",&auth).json(&json!({"file_type":if image{1}else{4},"file_name":name,"file_data":STANDARD.encode(data),"srv_send_msg":false}))).await?;
                    json!({"msg_type":7,"media":{"file_info":field(&upload,"file_info")?}})
                };
                if !r.mid.is_empty() { body["msg_id"] = json!(r.mid); }
                let bytes = Sha256::digest(id);
                body["msg_seq"] =
                    json!((u32::from_be_bytes(bytes[..4].try_into()?) & 0x3fff_ffff) + 1);
                json_response(
                    self.http
                        .post(format!("{base}/messages"))
                        .header("Authorization", auth)
                        .json(&body),
                )
                .await?;
            }
            "whatsapp" => {
                let base = format!("{GRAPH}/{}", segment(&self.a.id)?);
                let (kind, content) = if let Some(t) = text {
                    ("text", json!({"body":t}))
                } else {
                    let form = multipart::Form::new()
                        .text("messaging_product", "whatsapp")
                        .text("type", mime.clone())
                        .part(
                            "file",
                            multipart::Part::bytes(data)
                                .file_name(name.clone())
                                .mime_str(&mime)?,
                        );
                    let res = json_response(
                        self.http
                            .post(format!("{base}/media"))
                            .bearer_auth(&self.a.secret)
                            .multipart(form),
                    )
                    .await?;
                    let mut media = json!({"id":field(&res,"id")?});
                    if !image {
                        media["filename"] = json!(name);
                    }
                    (if image { "image" } else { "document" }, media)
                };
                json_response(self.http.post(format!("{base}/messages")).bearer_auth(&self.a.secret).json(&json!({"messaging_product":"whatsapp","to":r.peer,"type":kind,(kind):content}))).await?;
            }
            "wecom" => {
                let (kind, body) = if let Some(t) = text {
                    ("markdown", json!({"content":t}))
                } else {
                    let kind = if image { "image" } else { "file" };
                    let chunks = data.chunks(512 * 1024);
                    ensure!((1..=100).contains(&chunks.len()), "企微附件大小超限");
                    let init=self.call("aibot_upload_media_init",json!({"type":kind,"filename":name,"total_size":data.len(),"total_chunks":chunks.len(),"md5":hex::encode(Md5::digest(&data))})).await?;
                    let upload = field(&init, "upload_id")?;
                    for (i, c) in chunks.enumerate() {
                        self.call("aibot_upload_media_chunk",json!({"upload_id":upload,"chunk_index":i,"base64_data":STANDARD.encode(c)})).await?;
                    }
                    let res = self
                        .call("aibot_upload_media_finish", json!({"upload_id":upload}))
                        .await?;
                    (kind, json!({"media_id":field(&res,"media_id")?}))
                };
                self.call(
                    "aibot_send_msg",
                    json!({"chatid":r.peer,"msgtype":kind,(kind):body}),
                )
                .await?;
            }
            _ => bail!("未知渠道"),
        }
        Ok(())
    }
    async fn call(&self, cmd: &'static str, body: Value) -> Result<Value> {
        let (tx, rx) = oneshot::channel();
        self.rpc
            .send(sockets::Rpc(cmd, body, tx))
            .await
            .map_err(|_| anyhow::anyhow!("企微连接关闭"))?;
        tokio::time::timeout(Duration::from_secs(20), rx).await??
    }
}
fn decrypt(bytes: &mut Vec<u8>, secret: &str) -> Result<()> {
    let key = STANDARD
        .decode(secret)
        .or_else(|_| STANDARD_NO_PAD.decode(secret))?;
    let cipher = Aes256::new_from_slice(&key).map_err(|_| anyhow::anyhow!("附件密钥长度无效"))?;
    ensure!(
        !bytes.is_empty() && bytes.len() % 16 == 0,
        "附件密文长度无效"
    );
    let mut prev: [u8; 16] = key[..16].try_into()?;
    for block in bytes.chunks_exact_mut(16) {
        let current: [u8; 16] = block[..].try_into()?;
        let mut b = current.into();
        cipher.decrypt_block(&mut b);
        for i in 0..16 {
            block[i] = b[i] ^ prev[i];
        }
        prev = current;
    }
    let n = *bytes.last().unwrap() as usize;
    ensure!(
        (1..=32).contains(&n)
            && n <= bytes.len()
            && bytes[bytes.len() - n..].iter().all(|b| *b == n as u8),
        "附件解密失败"
    );
    bytes.truncate(bytes.len() - n);
    Ok(())
}

fn filename(header: &str) -> Option<String> {
    let fields: Vec<_> = header
        .split(';')
        .filter_map(|p| p.trim().split_once('='))
        .collect();
    let name = fields
        .iter()
        .find_map(|(k, v)| {
            k.eq_ignore_ascii_case("filename*")
                .then(|| v.split_once("''").map(|p| p.1))
                .flatten()
        })
        .or_else(|| {
            fields
                .iter()
                .find_map(|(k, v)| k.eq_ignore_ascii_case("filename").then_some(*v))
        })?;
    Some(
        percent_encoding::percent_decode_str(name.trim_matches('"'))
            .decode_utf8_lossy()
            .into_owned(),
    )
}
