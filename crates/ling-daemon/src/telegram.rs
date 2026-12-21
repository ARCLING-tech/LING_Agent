//! Telegram Bot API 本人私聊。配对可离线准备，只有这个通道使用其专用代理。
use super::{
    Command, State,
    social_outbox::{self, Part, Transport},
};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, RequestBuilder, multipart};
use ling_protocol::{Method, SOURCE_TELEGRAM};
use ling_store::{Store, private_write};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{sync::oneshot, time::sleep};

const BASE: &str = "https://api.telegram.org";
const DOWNLOAD_LIMIT: usize = 20_000_000;

#[derive(Serialize, Deserialize, Clone)]
struct Binding {
    token: String,
    proxy: String,
    generation: String,
    pairing: Option<String>,
    owner: Option<i64>,
}
impl Binding {
    fn bot(&self) -> &str {
        self.token.split_once(':').map(|pair| pair.0).unwrap_or("")
    }
    fn directory(&self, home: &Path) -> PathBuf {
        home.join("telegram").join(self.bot())
    }
    fn prefix(&self, owner: i64) -> String {
        // 足够长且仅使用 ASCII，共用附件队列可安全构造分段编号。
        format!("tg-{:016x}-{owner}-", self.bot().parse::<u64>().unwrap())
    }
}

fn read(home: &Path) -> Result<Binding> {
    let binding: Binding = serde_json::from_slice(&fs::read(home.join("telegram-account.json"))?)?;
    ensure!(
        binding.bot().parse::<u64>().is_ok_and(|id| id > 0),
        "Telegram 配置中的机器人编号无效"
    );
    Ok(binding)
}
fn locked(home: &Path) -> Result<fs::File> {
    fs::create_dir_all(home)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(home.join("telegram-account.lock"))?;
    lock.lock()?;
    Ok(lock)
}
fn save(home: &Path, b: &Binding) -> Result<()> {
    private_write(&home.join("telegram-account.json"), &serde_json::to_vec(b)?)
}

pub fn setup(home: &Path, token: &str, proxy: &str) -> Result<String> {
    let _lock = locked(home)?;
    let previous = if home.join("telegram-account.json").try_exists()? {
        Some(read(home)?)
    } else {
        None
    };
    let token = if token.trim().is_empty() {
        previous
            .as_ref()
            .context("首次绑定需要 BotFather Token")?
            .token
            .as_str()
    } else {
        token.trim()
    };
    let (bot, secret) = token.split_once(':').context("BotFather Token 格式有误")?;
    ensure!(
        bot.parse::<u64>().is_ok_and(|v| v > 0)
            && !secret.is_empty()
            && secret
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "BotFather Token 格式有误"
    );
    let proxy = match proxy.trim() {
        "" => previous.as_ref().map(|p| p.proxy.as_str()).unwrap_or(""),
        "-" => "",
        addr => addr,
    };
    let _ = http_client(proxy)?;
    let owner = previous
        .as_ref()
        .filter(|p| p.bot() == bot)
        .and_then(|p| p.owner);
    let binding = Binding {
        token: token.into(),
        proxy: proxy.into(),
        generation: uuid::Uuid::new_v4().to_string(),
        owner,
        pairing: owner
            .is_none()
            .then(|| uuid::Uuid::new_v4().simple().to_string()),
    };
    save(home, &binding)?;
    Ok(match binding.pairing {
        Some(code) => format!("配置已保存。用本人的 Telegram 打开 BotFather 创建的机器人，在私聊中发送这一行：\n/start {code}\n运行主机能连通 Telegram 后会确认配对。"),
        None => "配置已保存，继续使用已绑定的本人私聊。".into(),
    })
}

pub fn status(home: &Path) -> Result<()> {
    println!("{}", describe(home)?);
    Ok(())
}
/// Telegram 现在的状态：未配置、等待配对（附配对口令）或已绑定
pub fn describe(home: &Path) -> Result<String> {
    if !home.join("telegram-account.json").try_exists()? {
        return Ok("Telegram 未配置".into());
    }
    let b = read(home)?;
    Ok(match (b.owner, b.pairing) {
        (Some(_), _) => "Telegram 已绑定本人私聊".into(),
        (None, Some(code)) => format!("Telegram 等待配对，请在机器人私聊里发送：\n/start {code}"),
        (None, None) => "Telegram 等待配对".into(),
    })
}

fn http_client(proxy: &str) -> Result<Client> {
    let mut builder = Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(12))
        .timeout(Duration::from_secs(50));
    if !proxy.is_empty() {
        let url =
            reqwest::Url::parse(proxy).map_err(|_| anyhow::anyhow!("Telegram 代理地址格式有误"))?;
        ensure!(
            matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h") && url.host().is_some(),
            "Telegram 代理支持 HTTP、HTTPS、SOCKS5 地址"
        );
        builder = builder.proxy(
            reqwest::Proxy::all(url).map_err(|_| anyhow::anyhow!("无法使用 Telegram 代理地址"))?,
        );
    }
    builder
        .build()
        .map_err(|_| anyhow::anyhow!("Telegram 网络客户端初始化失败"))
}
struct Bot<'a> {
    http: Client,
    binding: &'a Binding,
    base: &'a str,
}
impl Bot<'_> {
    fn post(&self, method: &str) -> RequestBuilder {
        self.http
            .post(format!("{}/bot{}/{method}", self.base, self.binding.token))
    }
    async fn request(&self, method: &str, body: Value) -> Result<Value> {
        response(self.post(method).json(&body)).await
    }
    async fn download(&self, item: &Value) -> Result<Vec<u8>> {
        check_size(item)?;
        let id = item["file_id"].as_str().context("附件缺少编号")?;
        let result = self.request("getFile", json!({"file_id":id})).await?;
        check_size(&result)?;
        let path = result["file_path"].as_str().context("附件没有下载地址")?;
        let mut url = reqwest::Url::parse(self.base)?;
        {
            let mut parts = url
                .path_segments_mut()
                .map_err(|_| anyhow::anyhow!("下载地址无效"))?;
            parts
                .pop_if_empty()
                .push("file")
                .push(&format!("bot{}", self.binding.token));
            for part in path.split('/') {
                ensure!(!matches!(part, "" | "." | ".."), "下载路径无效");
                parts.push(part);
            }
        }
        let mut resp = self
            .http
            .get(url)
            .timeout(Duration::from_secs(600))
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Telegram 附件下载连接失败"))?;
        ensure!(
            resp.status().is_success(),
            "Telegram 下载 HTTP {}",
            resp.status().as_u16()
        );
        ensure!(
            resp.content_length().unwrap_or(0) <= DOWNLOAD_LIMIT as u64,
            "附件超过 20 MB"
        );
        let mut bytes = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("附件下载中断"))?
        {
            ensure!(
                bytes.len() + chunk.len() <= DOWNLOAD_LIMIT,
                "附件超过 20 MB"
            );
            bytes.extend_from_slice(&chunk);
        }
        if let Some(n) = result["file_size"].as_u64() {
            ensure!(bytes.len() as u64 == n, "附件下载不完整")
        }
        Ok(bytes)
    }
    async fn upload(
        &self,
        method: &str,
        field: &'static str,
        name: &str,
        bytes: Vec<u8>,
        chat: i64,
        reply: &str,
    ) -> Result<()> {
        let form = multipart::Form::new()
            .text("chat_id", chat.to_string())
            .part(
                field,
                multipart::Part::bytes(bytes).file_name(name.to_owned()),
            );
        let form = if reply == "null" {form} else {form.text("reply_parameters", reply.to_owned())};
        response(
            self.post(method)
                .multipart(form)
                .timeout(Duration::from_secs(600)),
        )
        .await?;
        Ok(())
    }
}

fn check_size(item: &Value) -> Result<()> {
    ensure!(
        item["file_size"].as_u64().unwrap_or(0) <= DOWNLOAD_LIMIT as u64,
        "附件超过 Telegram 云端下载上限 20 MB"
    );
    Ok(())
}

async fn response(req: RequestBuilder) -> Result<Value> {
    // Bot API 把 Token 放在 URL 中，因此网络错误和响应原文都不进入日志。
    let r = req
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("Telegram 网络不可用，请检查连接或专用代理"))?;
    let status = r.status().as_u16();
    let data: Value = r
        .json()
        .await
        .map_err(|_| anyhow::anyhow!("Telegram 响应格式有误（HTTP {status}）"))?;
    if data["ok"] != true {
        let code = data["error_code"].as_u64().unwrap_or(status.into());
        if code == 429 {
            sleep(Duration::from_secs(
                data["parameters"]["retry_after"]
                    .as_u64()
                    .unwrap_or(10)
                    .max(1),
            ))
            .await;
        }
        bail!(
            "Telegram 接口错误 {code}{}",
            match code {
                401 => "（Token 无效）",
                409 => "（已有 Webhook 或另一个轮询进程）",
                403 => "（机器人无法向此私聊发送消息）",
                _ => "",
            }
        );
    }
    Ok(data["result"].clone())
}

fn private_sender(m: &Value) -> Option<i64> {
    let id = m["from"]["id"].as_i64()?;
    (id > 0
        && m["chat"]["type"] == "private"
        && m["chat"]["id"] == id
        && m["from"]["is_bot"] == false)
        .then_some(id)
}
fn pairing_matches(b: &Binding, text: &str) -> bool {
    b.owner.is_none()
        && b.pairing
            .as_ref()
            .is_some_and(|p| text.strip_prefix("/start ") == Some(p.as_str()))
}
fn claim(home: &Path, b: &Binding, id: i64) -> Result<bool> {
    let _lock = locked(home)?;
    let mut current = read(home)?;
    if current.generation != b.generation || current.pairing.is_none() || current.owner.is_some() {
        return Ok(false);
    }
    current.pairing = None;
    current.owner = Some(id);
    save(home, &current)?;
    Ok(true)
}
fn clean_name(name: &str) -> String {
    let name: String = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .chars()
        .map(|c| if c.is_control() { '_' } else { c })
        .collect();
    if matches!(name.trim(), "" | "." | "..") {
        "Telegram附件".into()
    } else {
        name
    }
}

async fn receive(bot: &Bot<'_>, home: &Path, dir: &Path, state: &State) -> Result<()> {
    let offset_path = dir.join("offset");
    // Telegram 在闲置一周后可能重新随机分配 update_id。
    let recent_offset = offset_path
        .metadata()
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < Duration::from_secs(7 * 86400));
    let mut offset: i64 = if recent_offset {
        fs::read_to_string(&offset_path)?.parse()?
    } else {
        0
    };
    let mut last_update = tokio::time::Instant::now();
    loop {
        if last_update.elapsed() >= Duration::from_secs(7 * 86400) {
            offset = 0;
        }
        let updates = bot
            .request(
                "getUpdates",
                json!({"offset":offset,"timeout":30,"allowed_updates":["message"]}),
            )
            .await?;
        for update in updates.as_array().context("Telegram 更新列表无效")? {
            let uid = update["update_id"]
                .as_i64()
                .context("Telegram 更新编号无效")?;
            if uid < offset {
                continue;
            }
            let message = &update["message"];
            let mut paired = false;
            if let Some(sender) = private_sender(message) {
                let text = message["text"].as_str().unwrap_or("");
                if pairing_matches(bot.binding, text) {
                    paired = claim(home, bot.binding, sender)?;
                    if paired {
                        bot.request(
                            "sendMessage",
                            json!({"chat_id":sender,"text":"LING 已绑定你的 Telegram 私聊。"}),
                        )
                        .await?;
                    }
                } else if bot.binding.owner == Some(sender) {
                    if text.split_whitespace().next() == Some("/start") {
                        bot.request(
                            "sendMessage",
                            json!({"chat_id":sender,"text":"LING 已绑定这个私聊。"}),
                        )
                        .await?;
                    } else {
                        ingest(bot, dir, state, sender, message).await?;
                    }
                }
            }
            offset = uid.checked_add(1).context("更新编号越界")?;
            private_write(&offset_path, offset.to_string().as_bytes())?;
            last_update = tokio::time::Instant::now();
            if paired {
                return Ok(());
            }
        }
    }
}

async fn ingest(bot: &Bot<'_>, dir: &Path, state: &State, sender: i64, m: &Value) -> Result<()> {
    let mid = m["message_id"].as_i64().context("Telegram 消息缺少编号")?;
    let id = format!("{}{mid}", bot.binding.prefix(sender));
    let mut text = m["text"]
        .as_str()
        .or_else(|| m["caption"].as_str())
        .unwrap_or("")
        .to_owned();
    let mut images = Vec::new();
    let mut note = String::new();
    if let Some(list) = m["photo"].as_array() {
        let photo = list
            .iter()
            .filter(|p| check_size(p).is_ok())
            .max_by_key(|p| {
                p["width"]
                    .as_u64()
                    .unwrap_or(0)
                    .saturating_mul(p["height"].as_u64().unwrap_or(0))
            });
        let path = ling_store::received_path(
            ling_store::channel_home(dir),
            "Telegram",
            Some(&format!("{sender}/{mid}")),
            ling_store::Received::Image("jpg"),
        )?;
        let decoded = async {
            let bytes = bot.download(photo.context("没有可下载的照片尺寸")?).await?;
            let path = path.clone();
            tokio::task::spawn_blocking(move || social_outbox::received_image(bytes, &path)).await?
        }
        .await;
        if text.trim().is_empty() {
            text = "我发来了 Telegram 图片。".into();
        }
        match decoded {
            Ok((image, saved)) => {
                images.push(image);
                match saved {
                    Some(path) => {
                        text.push_str("\nTelegram 图片（本机路径）：");
                        text.push_str(&serde_json::to_string(&path)?);
                    }
                    None => note = "这张 Telegram 照片没能存到本机，只能看不能转交。".into(),
                }
            }
            Err(_) => note = "本次 Telegram 照片读取失败，请提示用户重发。".into(),
        }
    } else if let Some(doc) = m["document"].as_object() {
        let name = clean_name(doc.get("file_name").and_then(Value::as_str).unwrap_or(""));
        let path = ling_store::received_path(
            ling_store::channel_home(dir),
            "Telegram",
            Some(&format!("{sender}/{mid}/file")),
            ling_store::Received::File(&name),
        )?;
        // 路径描述在重试时保持一致，接收结果单独放进附注。
        text.push_str("\nTelegram 文件附件（本机路径）：");
        text.push_str(&serde_json::to_string(&path)?);
        let saved: Result<()> = async {
            if path.is_file() {
                return Ok(());
            }
            let bytes = bot.download(&m["document"]).await?;
            fs::create_dir_all(path.parent().unwrap())?;
            private_write(&path, &bytes)
        }
        .await;
        if let Err(e) = saved {
            note = format!("Telegram 文件未保存（{e}），请告知用户。");
        }
    }
    if text.trim().is_empty() {
        return Ok(());
    }
    let (reply, ack) = oneshot::channel();
    private_write(&dir.join(&id), mid.to_string().as_bytes())?;
    state
        .commands
        .send(Command {
            images,
            method: Method::SendMessage {
                text,
                client_id: Some(id),
                source: SOURCE_TELEGRAM.into(),
                note,
            },
            reply,
        })
        .await
        .map_err(|_| anyhow::anyhow!("LING 后台已停止"))?;
    ack.await?
        .map_err(|_| anyhow::anyhow!("LING 后台没收到 Telegram 消息"))?;
    Ok(())
}

impl Transport for Bot<'_> {
    fn source(&self) -> &'static str {
        SOURCE_TELEGRAM
    }
    fn context(&self, dir: &Path, id: &str) -> Result<Option<String>> {
        let Some(owner) = self.binding.owner else {
            return Ok(None);
        };
        let Some(update) = id.strip_prefix(&self.binding.prefix(owner)) else {
            return Ok(None);
        };
        let path = dir.parent().context("Telegram 发件目录无效")?.join(id);
        if update.parse::<u64>().is_err() || !path.try_exists()? {
            return Ok(None);
        }
        Ok(Some(fs::read_to_string(path)?))
    }
    fn owner_context(&self, _: &Path, _: &Store) -> Result<String> {
        self.binding.owner.context("Telegram 未绑定")?;
        Ok(String::new())
    }
    async fn send(&self, context: &str, _id: &str, part: Part<'_>) -> Result<()> {
        let owner = self.binding.owner.context("Telegram 未绑定")?;
        let reply = if context.is_empty() {Value::Null} else {json!({"message_id":context.parse::<i64>()?,"allow_sending_without_reply":true})};
        match part {
            Part::Text(text) => {
                let mut body = json!({"chat_id":owner,"text":text});
                if !reply.is_null() { body["reply_parameters"] = reply; }
                self.request("sendMessage", body)
                .await?;
            }
            Part::Document(name, bytes) => {
                self.upload(
                    "sendDocument",
                    "document",
                    name,
                    bytes,
                    owner,
                    &reply.to_string(),
                )
                .await?
            }
            Part::Photo(bytes) => {
                let fmt = image::guess_format(&bytes)?;
                let name = format!(
                    "LING.{}",
                    fmt.extensions_str().first().copied().unwrap_or("jpg")
                );
                // Telegram 对 sendPhoto 还有长宽比、尺寸之和要求；超出时仍可作为原文件发送。
                let dims = image::ImageReader::new(std::io::Cursor::new(&bytes))
                    .with_guessed_format()?
                    .into_dimensions()
                    .ok();
                let photo = bytes.len() <= 10_000_000
                    && matches!(fmt, image::ImageFormat::Jpeg | image::ImageFormat::Png)
                    && dims.is_some_and(|(w, h)| {
                        u64::from(w) + u64::from(h) <= 10000
                            && w.max(h) <= w.min(h).saturating_mul(20)
                    });
                let (method, field) = if photo {
                    ("sendPhoto", "photo")
                } else {
                    ("sendDocument", "document")
                };
                self.upload(method, field, &name, bytes, owner, &reply.to_string())
                    .await?;
            }
        }
        Ok(())
    }
}
async fn session(home: &Path, binding: &Binding, store: &Store, state: &State) -> Result<()> {
    let bot = Bot {
        http: http_client(&binding.proxy)?,
        binding,
        base: BASE,
    };
    let dir = binding.directory(home);
    fs::create_dir_all(&dir)?;
    let changed = async {
        loop {
            sleep(Duration::from_secs(2)).await;
            if read(home)
                .ok()
                .is_none_or(|current| current.generation != binding.generation)
            {
                return;
            }
        }
    };
    let inbox = async {
        let mut last_error = String::new();
        loop {
            match receive(&bot, home, &dir, state).await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    let message = e.to_string();
                    if message != last_error {
                        store.log(&format!("Telegram 收件：{message}"))?;
                        last_error = message;
                    }
                    // 长轮询断线不取消正在上传的附件。
                    if binding.owner.is_none() && read(home).ok().is_some_and(|b| b.owner.is_some())
                    {
                        return Ok(());
                    }
                    sleep(Duration::from_secs(8)).await;
                }
            }
        }
    };
    let outbox = async {
        let Some(owner) = binding.owner else {
            return std::future::pending().await;
        };
        let delivery = dir.join(format!("out-{owner}"));
        fs::create_dir_all(&delivery)?;
        tokio::select! { _ = state.routes.serve(&bot,&delivery,store) => Ok(()), r=social_outbox::deliver(&bot,&delivery,store,state.events.subscribe()) => r }
    };
    tokio::select! { _=changed=>Ok(()), result=inbox=>result, result=outbox=>result }
}

pub(super) async fn monitor(home: PathBuf, store: Store, state: State) {
    loop {
        if let Ok(binding) = read(&home)
            && let Err(e) = session(&home, &binding, &store, &state).await
        {
            let _ = store.log(&format!("Telegram 通道：{e}"));
            sleep(Duration::from_secs(10)).await;
        }
        sleep(Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
        sync::{broadcast, mpsc},
    };

    #[test]
    fn offline_pairing_checks_private_sender_and_consumes_nonce() -> Result<()> {
        let root = tempfile::tempdir()?;
        setup(
            root.path(),
            "100:example-local-token",
            "http://127.0.0.1:8888",
        )?;
        let b = read(root.path())?;
        let msg = json!({"from":{"id":71,"is_bot":false},"chat":{"id":71,"type":"private"}});
        assert_eq!(private_sender(&msg), Some(71));
        let mut group = msg.clone();
        group["chat"]["type"] = json!("group");
        assert_eq!(private_sender(&group), None);
        assert!(!pairing_matches(&b, "/start guessed"));
        assert!(pairing_matches(
            &b,
            &format!("/start {}", b.pairing.as_ref().unwrap())
        ));
        assert!(claim(root.path(), &b, 71)?);
        assert!(!claim(root.path(), &b, 72)?);
        setup(root.path(), "", "-")?;
        let bound = read(root.path())?;
        assert_eq!(bound.owner, Some(71));
        assert!(bound.proxy.is_empty());
        assert!(bound.pairing.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn private_updates_and_media_roundtrip() -> Result<()> {
        let root = tempfile::tempdir()?;
        let binding = Binding {
            token: "100:test".into(),
            proxy: String::new(),
            generation: "test".into(),
            pairing: None,
            owner: Some(71),
        };
        let dir = binding.directory(root.path());
        fs::create_dir_all(&dir)?;
        let store = Store::open(root.path(), "")?;
        let delivery = dir.join("out-71");
        fs::create_dir_all(&delivery)?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let bot = Bot {
            http: Client::builder().no_proxy().build()?,
            binding: &binding,
            base: &base,
        };
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(12, 7).write_to(&mut png, image::ImageFormat::Png)?;
        let png = png.into_inner();
        let binary = b"ISO-10303-21;\x00\xfe\xff".to_vec();
        let orig = binary.clone();
        let server = tokio::spawn(async move {
            let mut calls = Vec::new();
            loop {
                let (socket, _) = listener.accept().await?;
                let mut r = BufReader::new(socket);
                let mut h = String::new();
                while !h.ends_with("\r\n\r\n") {
                    ensure!(r.read_line(&mut h).await? > 0);
                }
                let path = h.split_whitespace().nth(1).unwrap().to_string();
                let n = h
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .and_then(|v| v.parse().ok())
                    })
                    .unwrap_or(0);
                let mut bytes = vec![0; n];
                r.read_exact(&mut bytes).await?;
                let payload = serde_json::from_slice::<Value>(&bytes).unwrap_or_default();
                let msg = |id: i64, chat: &str, extra: Value| {
                    let mut m = json!({"message_id":id,"from":{"id":id,"is_bot":false},"chat":{"id":id,"type":chat}});
                    m.as_object_mut()
                        .unwrap()
                        .extend(extra.as_object().unwrap().clone());
                    m
                };
                let ok = |result: Value| {
                    serde_json::to_vec(&json!({"ok":true,"result":result})).unwrap()
                };
                let body = match path.as_str() {
                    "/bot100:test/getUpdates" if payload["offset"] == 0 => ok(json!([
                        {"update_id":1,"message":msg(70,"private",json!({"text":"陌生消息"}))},
                        {"update_id":2,"message":msg(71,"group",json!({"text":"群消息"}))},
                        {"update_id":3,"message":msg(71,"private",json!({"message_id":10,"text":"你好"}))},
                        {"update_id":4,"message":msg(71,"private",json!({"message_id":11,"caption":"看图","photo":[{"width":12,"height":7,"file_id":"pic"}]}))},
                        {"update_id":5,"message":msg(71,"private",json!({"message_id":12,"document":{"file_name":"../装配.STEP","file_id":"doc"}}))}
                    ])),
                    "/bot100:test/getUpdates" => {
                        assert_eq!(payload["offset"], 6);
                        serde_json::to_vec(&json!({"ok":false,"error_code":409}))?
                    }
                    "/bot100:test/getFile" => ok(json!({"file_path":payload["file_id"]})),
                    "/file/bot100:test/pic" => png.clone(),
                    "/file/bot100:test/doc" => orig.clone(),
                    "/bot100:test/sendPhoto" => {
                        assert!(bytes.windows(4).any(|w| w == b"JFIF"));
                        calls.push("photo");
                        ok(json!({}))
                    }
                    "/bot100:test/sendDocument" => {
                        assert!(bytes.windows(orig.len()).any(|w| w == orig));
                        assert!(String::from_utf8_lossy(&bytes).contains("装配.STEP"));
                        calls.push("file");
                        ok(json!({}))
                    }
                    "/bot100:test/sendMessage" => {
                        assert_eq!(payload["chat_id"], 71);
                        assert_eq!(payload["reply_parameters"]["message_id"], 12);
                        assert_eq!(payload["text"], "完成");
                        calls.push("text");
                        ok(json!({}))
                    }
                    _ => bail!("unexpected mock request"),
                };
                r.get_mut()
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await?;
                r.get_mut().write_all(&body).await?;
                if calls.len() == 3 {
                    assert_eq!(calls, ["photo", "file", "text"]);
                    break;
                }
            }
            Ok::<_, anyhow::Error>(())
        });
        let (commands, mut rx) = mpsc::channel(4);
        let (events, _) = broadcast::channel(16);
        let state = State {
            commands,
            events,
            token: String::new(),
            routes: Default::default(),
                stop: Default::default(),
        };
        let handle_in = async {
            let mut picture = String::new();
            for (i, mid) in [10, 11, 12].into_iter().enumerate() {
                let cmd: Command = rx.recv().await.context("输入通道关闭")?;
                let Method::SendMessage {
                    text,
                    client_id,
                    source,
                    ..
                } = cmd.method
                else {
                    bail!("输入类型错误")
                };
                assert_eq!(source, SOURCE_TELEGRAM);
                let id = client_id.unwrap();
                assert!(id.starts_with(&binding.prefix(71)));
                let input =
                    store.append("user", json!({"source":source,"client_id":id,"text":text}))?;
                if i == 0 {
                    assert_eq!(text, "你好");
                }
                if i == 1 {
                    let saved = ling_store::files_root(ling_store::channel_home(&dir))
                        .join(ling_store::INPUT)
                        .join(format!("Telegram-{}-01.jpg", chrono::Local::now().format("%Y.%m.%d")));
                    assert!(text.starts_with("看图\nTelegram 图片（本机路径）："), "{text}");
                    assert!(text.contains(saved.to_str().unwrap()), "{text}");
                    assert_eq!(image::load_from_memory(&fs::read(&saved)?)?.width(), 12);
                    picture = cmd.images[0].clone();
                    assert!(picture.starts_with("data:image/jpeg;base64,"));
                }
                if i == 2 {
                    let file = ling_store::files_root(ling_store::channel_home(&dir))
                        .join("Input/Telegram-装配.STEP");
                    assert_eq!(fs::read(&file)?, binary);
                    assert!(text.contains(file.to_str().unwrap()));
                    let snapshot = store.stage_reply_file(&file, 50_000_000)?;
                    store.append_with_attachments(
                        "turn_done",
                        json!({"telegram_input":input.seq,"telegram_reply":"完成"}),
                        &[picture.clone()],
                        vec![snapshot],
                    )?;
                }
                assert_eq!(bot.context(&delivery, &id)?, Some(mid.to_string()));
                let _ = cmd.reply.send(Ok(json!({"accepted":true})));
            }
            Ok::<_, anyhow::Error>(())
        };
        let (incoming, verified) =
            tokio::join!(receive(&bot, root.path(), &dir, &state), handle_in);
        assert!(incoming.unwrap_err().to_string().contains("409"));
        verified?;
        social_outbox::flush(&bot, &delivery, &store).await?;
        server.await??;
        social_outbox::flush(&bot, &delivery, &store).await?;
        assert!(bot.context(&delivery, "wx-do-not-cross")?.is_none());
        Ok(())
    }
}
