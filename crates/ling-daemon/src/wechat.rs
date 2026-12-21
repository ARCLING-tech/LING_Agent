//! 微信 iLink 本人绑定与文字通道。凭据、会话令牌和收发进度仅存本机。
mod pictures;
use super::{Command, State};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use qrcode::{QrCode, render::unicode::Dense1x2};
use reqwest::{Client, RequestBuilder, Url};
use ling_protocol::{Method, SOURCE_WECHAT};
use ling_store::{Store, private_write};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::IsTerminal,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    sync::oneshot,
    time::{Instant, sleep},
};

const ORIGIN: &str = "https://ilinkai.weixin.qq.com";
const VERSION: &str = "3.0.1";
const WAIT: Duration = Duration::from_secs(40);

#[derive(Serialize, Deserialize, PartialEq)]
struct Account {
    base: String,
    bot: String,
    owner: String,
    token: String,
}

fn origin(value: &str) -> Result<String> {
    let url = Url::parse(value).context("微信服务地址格式不正确")?;
    let host = url.host_str().unwrap_or_default();
    ensure!(
        url.scheme() == "https"
            && (host.ends_with(".weixin.qq.com") || host.ends_with(".wechat.com"))
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none(),
        "微信返回的服务地址无法确认"
    );
    Ok(url.origin().ascii_serialization())
}

fn client() -> Result<Client> {
    Ok(Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(WAIT)
        .build()?)
}

fn headers(req: RequestBuilder) -> RequestBuilder {
    req.header("iLink-App-Id", "bot")
        .header("iLink-App-ClientVersion", (3u32 << 16) + 1)
}

fn post(client: &Client, base: &str, endpoint: &str) -> RequestBuilder {
    let id = uuid::Uuid::new_v4();
    let uin = u32::from_be_bytes(id.as_bytes()[..4].try_into().unwrap());
    headers(client.post(format!("{base}/ilink/bot/{endpoint}")))
        .header("AuthorizationType", "ilink_bot_token")
        .header("X-WECHAT-UIN", STANDARD.encode(uin.to_string()))
}

async fn response(req: RequestBuilder) -> Result<Value> {
    let raw = req.send().await.map_err(reqwest::Error::without_url)?;
    ensure!(
        raw.status().is_success(),
        "微信 HTTP {}",
        raw.status().as_u16()
    );
    let data: Value = raw.json().await.map_err(reqwest::Error::without_url)?;
    for field in ["ret", "errcode"] {
        if let Some(code) = data[field].as_i64()
            && code != 0
        {
            bail!("微信业务错误 {code}");
        }
    }
    Ok(data)
}

fn required<'a>(data: &'a Value, key: &str) -> Result<&'a str> {
    data[key]
        .as_str()
        .filter(|v| !v.is_empty())
        .with_context(|| format!("微信响应缺少 {key}"))
}

pub async fn login(home: &Path) -> Result<()> {
    ensure!(
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
        "请在交互终端运行，远程连接请用 ssh -t"
    );
    let qr = begin(home).await?;
    let symbol = QrCode::new(&qr.content)?;
    let drawing = symbol.render::<Dense1x2>().quiet_zone(true).build();
    println!("请用你本人的微信扫描二维码并确认绑定。");
    for line in drawing.lines() {
        println!("\x1b[30;47m{line}\x1b[0m");
    }
    let (tx, pins) = tokio::sync::mpsc::unbounded_channel();
    let done = finish(home, qr, pins, move || {
        println!("请输入手机微信显示的验证码，再按回车：");
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut pin = String::new();
            if std::io::stdin().read_line(&mut pin).is_ok() { let _ = tx.send(pin); }
        });
    })
    .await?;
    println!("{done}");
    Ok(())
}

/// 一次扫码绑定：二维码内容和后面查状态用的口令
pub struct Qr {
    /// 二维码里的内容，画成二维码给本人扫
    pub content: String,
    code: String,
    previous: Option<Account>,
}

/// 向微信要一张绑定二维码
pub async fn begin(home: &Path) -> Result<Qr> {
    fs::create_dir_all(home)?;
    let path = home.join("wechat-account.json");
    let previous = if path.try_exists()? {
        Some(read_account(&path)?)
    } else {
        None
    };
    let tokens: Vec<_> = previous.iter().map(|a| &a.token).collect();
    let qr = response(
        post(&client()?, ORIGIN, "get_bot_qrcode")
            .query(&[("bot_type", "3")])
            .json(&json!({"local_token_list":tokens})),
    )
    .await?;
    Ok(Qr {
        content: required(&qr, "qrcode_img_content")?.into(),
        code: required(&qr, "qrcode")?.into(),
        previous,
    })
}

/// 等本人扫码确认，最多 8 分钟。要验证码时调 asked，验证码从 pins 收
pub async fn finish(
    home: &Path,
    qr: Qr,
    mut pins: tokio::sync::mpsc::UnboundedReceiver<String>,
    asked: impl Fn(),
) -> Result<String> {
    let path = home.join("wechat-account.json");
    let http = client()?;
    let mut base = ORIGIN.to_owned();
    let mut pin = String::new();
    let deadline = Instant::now() + Duration::from_secs(480);
    while Instant::now() < deadline {
        let mut req = headers(http.get(format!("{base}/ilink/bot/get_qrcode_status")))
            .query(&[("qrcode", qr.code.as_str())]);
        if !pin.is_empty() {
            req = req.query(&[("verify_code", pin.trim())]);
        }
        let data = match response(req).await {
            Err(e)
                if e.downcast_ref::<reqwest::Error>()
                    .is_some_and(|x| x.is_timeout() || x.is_connect()) =>
            {
                sleep(Duration::from_secs(1)).await;
                continue;
            }
            result => result?,
        };
        match required(&data, "status")? {
            "wait" => {}
            "scaned" => {
                pin.clear();
            }
            "scaned_but_redirect" => {
                base = origin(&format!("https://{}", required(&data, "redirect_host")?))?;
            }
            "expired" | "verify_code_blocked" => {
                bail!("二维码已失效，请重新发起绑定")
            }
            "binded_redirect" => {
                ensure!(
                    qr.previous.is_some(),
                    "微信提示已绑定，但此机没有凭据，请在微信中重新发起绑定"
                );
                return Ok("微信提示已绑定，本机保留现有绑定。".into());
            }
            status if status.contains("need_verifycode") => {
                asked();
                let remaining = deadline.saturating_duration_since(Instant::now());
                pin = tokio::time::timeout(remaining, pins.recv())
                    .await
                    .ok()
                    .flatten()
                    .context("等验证码超时，请重新发起绑定")?;
                ensure!(
                    !pin.trim().is_empty() && pin.trim().bytes().all(|c| c.is_ascii_digit()),
                    "验证码应为数字"
                );
            }
            "confirmed" => {
                let account = Account {
                    base: origin(
                        data["baseurl"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .unwrap_or(&base),
                    )?,
                    bot: required(&data, "ilink_bot_id")?.into(),
                    owner: required(&data, "ilink_user_id")?.into(),
                    token: required(&data, "bot_token")?.into(),
                };
                private_write(&path, &serde_json::to_vec(&account)?)?;
                return Ok("微信绑定成功。运行中的 LING 会自动接收你发来的文字。".into());
            }
            _ => bail!("微信返回了未识别的绑定状态"),
        }
        sleep(Duration::from_secs(1)).await;
    }
    bail!("扫码等待超时，请重新发起绑定")
}

fn read_account(path: &Path) -> Result<Account> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn digest(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update(part.len().to_string());
        hash.update(b":");
        hash.update(part);
    }
    format!("{:x}", hash.finalize())
}

impl Account {
    async fn api(&self, http: &Client, name: &str, mut body: Value) -> Result<Value> {
        body["base_info"] = json!({"channel_version":VERSION,"bot_agent":concat!("LING/",env!("CARGO_PKG_VERSION"))});
        response(
            post(http, &self.base, name)
                .bearer_auth(&self.token)
                .json(&body),
        )
        .await
    }
    async fn send_item(&self, http: &Client, context: &str, id: &str, item: Value) -> Result<()> {
        self.api(
            http,
            "sendmessage",
            json!({"msg":{"from_user_id":"","to_user_id":self.owner,"client_id":id,
            "message_type":2,"message_state":2,"context_token":context,"item_list":[item]}}),
        )
        .await?;
        Ok(())
    }
    fn incoming(&self, msg: &Value) -> Option<(String, String, String)> {
        if msg["message_type"] != 1
            || msg["from_user_id"] != self.owner
            || msg["group_id"].as_str().is_some_and(|s| !s.is_empty())
        {
            return None;
        }
        let text = msg["item_list"]
            .as_array()?
            .iter()
            .filter(|item| item["type"] == 1)
            .filter_map(|item| item["text_item"]["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let context = msg["context_token"].as_str()?.to_owned();
        let id = match &msg["message_id"] {
            Value::Number(n) => n.to_string(),
            Value::String(s) if !s.is_empty() => s.clone(),
            _ => msg["client_id"]
                .as_str()
                .filter(|s| !s.is_empty())?
                .to_owned(),
        };
        let has_attachment = msg["item_list"]
            .as_array()?
            .iter()
            .any(|item| matches!(item["type"].as_u64(), Some(2 | 4)));
        if (text.trim().is_empty() && !has_attachment) || context.is_empty() {
            return None;
        }
        Some((
            format!("wx-{}", digest(&[&self.bot, &self.owner, &id])),
            text,
            context,
        ))
    }
}

fn received_name(item: &Value) -> String {
    let base = item["file_name"]
        .as_str()
        .unwrap_or("")
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("");
    let name: String = base
        .chars()
        .map(|c| if c.is_control() { '_' } else { c })
        .collect();
    if matches!(name.trim(), "" | "." | "..") {
        "微信附件".into()
    } else {
        name
    }
}

async fn save_received_file(http: &Client, item: &Value, path: &Path, cdn: &str) -> Result<()> {
    if path.is_file() {
        return Ok(());
    }
    let bytes = pictures::download(http, item, cdn).await?;
    if let Some(length) = item["len"]
        .as_u64()
        .or_else(|| item["len"].as_str()?.parse().ok())
    {
        ensure!(length == bytes.len() as u64, "文件长度不符");
    }
    fs::create_dir_all(path.parent().context("附件目录无效")?)?;
    private_write(path, &bytes)
}

async fn receive(http: &Client, account: &Account, dir: &Path, state: &State) -> Result<()> {
    let cursor_path = dir.join("cursor");
    let mut cursor = if cursor_path.try_exists()? {
        fs::read_to_string(&cursor_path)?
    } else {
        String::new()
    };
    loop {
        let batch = match account
            .api(http, "getupdates", json!({"get_updates_buf":cursor}))
            .await
        {
            Err(e)
                if e.downcast_ref::<reqwest::Error>()
                    .is_some_and(|e| e.is_timeout()) =>
            {
                continue;
            }
            result => result?,
        };
        for message in batch["msgs"].as_array().into_iter().flatten() {
            let Some((id, text, context)) = account.incoming(message) else {
                continue;
            };
            let mut images = Vec::new();
            let mut failed_images = 0;
            let mut unsaved_images = 0;
            let mut image_paths = Vec::new();
            let mut failed_files = Vec::new();
            let mut paths = Vec::new();
            for (index, item) in message["item_list"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                match item["type"].as_u64() {
                    Some(2) => {
                        let path = ling_store::received_path(
                            ling_store::channel_home(&dir),
                            "微信",
                            Some(&format!("{id}/{index}")),
                            ling_store::Received::Image("jpg"),
                        )?;
                        match pictures::load(http, &item["image_item"], path).await {
                            Ok((image, saved)) => {
                                images.push(image);
                                match saved {
                                    Some(path) => image_paths.push(path),
                                    None => unsaved_images += 1,
                                }
                            }
                            Err(_) => failed_images += 1,
                        }
                    }
                    Some(4) => {
                        let file = &item["file_item"];
                        let path = ling_store::received_path(
                            ling_store::channel_home(&dir),
                            "微信",
                            Some(&format!("{id}/{index}")),
                            ling_store::Received::File(&received_name(file)),
                        )?;
                        if save_received_file(http, file, &path, pictures::CDN_DOWNLOAD)
                            .await
                            .is_err()
                        {
                            failed_files.push(paths.len() + 1);
                        }
                        paths.push(path);
                    }
                    _ => {}
                }
            }
            let mut note = String::new();
            if failed_images > 0 {
                note = format!("有 {failed_images} 张图片读取失败，请告知用户重发。");
            }
            if unsaved_images > 0 {
                note.push_str(&format!("有 {unsaved_images} 张图片没能存到本机，只能看不能转交。"));
            }
            if !failed_files.is_empty() {
                note.push_str(&format!(
                    "附件清单中第 {failed_files:?} 项接收失败，请告知用户重发这些文件。"
                ));
            }
            let mut text = text;
            if text.trim().is_empty() && paths.is_empty() && !images.is_empty() {
                text = "我发来了微信图片。".into();
            }
            if !image_paths.is_empty() {
                text.push_str("\n微信图片（本机路径）：");
                text.push_str(&serde_json::to_string(&image_paths)?);
            }
            if !paths.is_empty() {
                text.push_str("\n微信文件附件（本机路径）：");
                text.push_str(&serde_json::to_string(&paths)?);
            } else if text.trim().is_empty() {
                text = "我发来了微信图片。".into();
            }
            private_write(&dir.join(&id), context.as_bytes())?;
            let (reply, accepted) = oneshot::channel();
            state
                .commands
                .send(Command {
                    images,
                    method: Method::SendMessage {
                        text,
                        client_id: Some(id),
                        source: SOURCE_WECHAT.into(),
                        note,
                    },
                    reply,
                })
                .await
                .map_err(|_| anyhow::anyhow!("LING 后台已停止"))?;
            accepted
                .await?
                .map_err(|_| anyhow::anyhow!("LING 后台没收到微信消息"))?;
        }
        if let Some(next) = batch["get_updates_buf"]
            .as_str()
            .filter(|s| !s.is_empty() && *s != cursor)
        {
            private_write(&cursor_path, next.as_bytes())?;
            cursor = next.into();
        }
        sleep(Duration::from_millis(200)).await;
    }
}

fn valid_input_id(id: &str) -> bool {
    id.strip_prefix("wx-")
        .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

const CDN_UPLOAD:&str="https://novac2c.cdn.weixin.qq.com/c2c/upload";
struct WechatSender<'a> { http:&'a Client, account:&'a Account, cdn:&'a str }
impl super::social_outbox::Transport for WechatSender<'_> {
    fn source(&self)->&'static str {SOURCE_WECHAT}
    fn context(&self,dir:&Path,id:&str)->Result<Option<String>> {
        if !valid_input_id(id) || !dir.join(id).try_exists()? {return Ok(None)}
        Ok(Some(fs::read_to_string(dir.join(id))?))
    }
    async fn send(&self,ctx:&str,id:&str,part:super::social_outbox::Part<'_>)->Result<()> {
        use super::social_outbox::Part;
        let item=match part {
            Part::Text(text)=>json!({"type":1,"text_item":{"text":text}}),
            Part::Photo(bytes)=>pictures::upload(self.http,self.account,bytes,self.cdn,None).await?,
            Part::Document(name,bytes)=>pictures::upload(self.http,self.account,bytes,self.cdn,Some(name)).await?,
        };
        self.account.send_item(self.http,ctx,id,item).await
    }
    /// 腾讯限制：用户每发一条，之后 24 小时内最多回 10 条，超了返回 -2，重试也不会成功。
    fn rejected(&self,error:&anyhow::Error)->bool {error.to_string()==WECHAT_OVER_LIMIT}
}
const WECHAT_OVER_LIMIT:&str="微信业务错误 -2";

#[cfg(test)]
async fn flush(http:&Client,account:&Account,dir:&Path,store:&Store,cdn:&str)->Result<()> {
    super::social_outbox::flush(&WechatSender{http,account,cdn},dir,store).await
}

pub(super) async fn monitor(home: PathBuf, store: Store, state: State) {
    let path = home.join("wechat-account.json");
    let Ok(http) = client() else {
        let _ = store.log("微信通道无法建立 HTTPS 客户端");
        return;
    };
    loop {
        if let Ok(account) = read_account(&path) {
            let dir = home
                .join("wechat")
                .join(digest(&[&account.bot, &account.owner]));
            if fs::create_dir_all(&dir).is_ok() {
                let changed = async {
                    loop {
                        sleep(Duration::from_secs(3)).await;
                        if read_account(&path).ok().as_ref() != Some(&account) {
                            break;
                        }
                    }
                };
                let sender=WechatSender{http:&http,account:&account,cdn:CDN_UPLOAD};
                let result = tokio::select! {
                    _ = changed => continue,
                    _ = state.routes.serve(&sender,&dir,&store) => continue,
                    res = receive(&http,&account,&dir,&state) => res,
                    res = super::social_outbox::deliver(&sender,&dir,&store,state.events.subscribe()) => res,
                };
                if let Err(e) = result {
                    let _ = store.log(&format!("微信通道稍后重连：{e}"));
                    if e.to_string().contains("业务错误 -14") {
                        tokio::select! {
                            _ = sleep(Duration::from_secs(3600)) => {},
                            _ = async {while read_account(&path).ok().as_ref()==Some(&account) {sleep(Duration::from_secs(3)).await;}} => {}
                        }
                    }
                }
            }
        }
        sleep(Duration::from_secs(3)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_bound_owner_text_reaches_ling() {
        let a = Account {
            base: ORIGIN.into(),
            token: "test".into(),
            owner: "owner".into(),
            bot: "bot".into(),
        };
        let mut msg = json!({"from_user_id":"owner","message_type":1,"message_id":123,"context_token":"context",
            "item_list":[{"type":1,"text_item":{"text":"你好"}}]});
        let (id, text, _) = a.incoming(&msg).unwrap();
        assert_eq!(text, "你好");
        assert_eq!(a.incoming(&msg).unwrap().0, id);
        msg["item_list"] = json!([{"type":2,"image_item":{}}]);
        assert!(a.incoming(&msg).unwrap().1.is_empty());
        msg["item_list"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":1,"text_item":{"text":"图上写着什么？"}}));
        assert_eq!(a.incoming(&msg).unwrap().1, "图上写着什么？");
        msg["from_user_id"] = json!("guest");
        assert!(a.incoming(&msg).is_none());
        msg["from_user_id"] = json!("owner");
        msg["group_id"] = json!("group");
        assert!(a.incoming(&msg).is_none());
    }
    #[tokio::test]
    async fn reply_goes_to_original_wechat_message_only_once_after_restart() -> Result<()> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let account = Account {
            base,
            bot: "test-bot".into(),
            owner: "owner".into(),
            token: "test".into(),
        };
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await?;
            let mut reader = BufReader::new(socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                ensure!(reader.read_line(&mut headers).await? > 0);
            }
            ensure!(headers.starts_with("POST /ilink/bot/sendmessage "));
            let len: usize = headers
                .lines()
                .find_map(|s| s.strip_prefix("content-length: "))
                .context("缺少长度")?
                .parse()?;
            let mut bytes = vec![0; len];
            reader.read_exact(&mut bytes).await?;
            let body: Value = serde_json::from_slice(&bytes)?;
            assert_eq!(body["msg"]["to_user_id"], "owner");
            assert_eq!(body["msg"]["context_token"], "test-context");
            assert_eq!(body["msg"]["item_list"][0]["text_item"]["text"], "收到");
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{\"ret\":0}")
                .await?;
            Ok::<_, anyhow::Error>(())
        });
        let temp = tempfile::tempdir()?;
        let store = Store::open(temp.path(), "")?;
        let id = format!("wx-{}", digest(&["test-bot", "owner", "10"]));
        let input = store.append("user", json!({"source":SOURCE_WECHAT,"client_id":id}))?;
        private_write(&temp.path().join(&id), b"test-context")?;
        store.append(
            "turn_done",
            json!({"wechat_input":input.seq,"wechat_reply":"收到"}),
        )?;
        store.append("turn_done", json!({"interrupted":false}))?;
        let http = Client::new();
        flush(&http, &account, temp.path(), &store, CDN_UPLOAD).await?;
        server.await??;
        // 第二次从磁盘恢复发送进度，此时测试接口已经关闭。
        flush(&http, &account, temp.path(), &store, CDN_UPLOAD).await?;
        Ok(())
    }
    #[tokio::test]
    async fn over_limit_reply_is_skipped_and_later_reply_still_goes() -> Result<()> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let account = Account { base, bot: "test-bot".into(), owner: "owner".into(), token: "test".into() };
        // 第一次请求（旧令牌）回 -2，第二次（新令牌）回 0。
        let server = tokio::spawn(async move {
            let mut texts = Vec::new();
            for ret in ["-2", "0"] {
                let (socket, _) = listener.accept().await?;
                let mut reader = BufReader::new(socket);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    ensure!(reader.read_line(&mut headers).await? > 0);
                }
                let len: usize = headers.lines().find_map(|s| s.strip_prefix("content-length: ")).context("缺少长度")?.parse()?;
                let mut bytes = vec![0; len];
                reader.read_exact(&mut bytes).await?;
                let body: Value = serde_json::from_slice(&bytes)?;
                texts.push((body["msg"]["context_token"].as_str().unwrap_or_default().to_owned(),
                    body["msg"]["item_list"][0]["text_item"]["text"].as_str().unwrap_or_default().to_owned()));
                let reply = format!("{{\"ret\":{ret}}}");
                reader.get_mut().write_all(format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{reply}", reply.len()).as_bytes()).await?;
            }
            Ok::<_, anyhow::Error>(texts)
        });
        let temp = tempfile::tempdir()?;
        let store = Store::open(temp.path(), "")?;
        let old = format!("wx-{}", digest(&["test-bot", "owner", "1"]));
        let new = format!("wx-{}", digest(&["test-bot", "owner", "2"]));
        let a = store.append("user", json!({"source":SOURCE_WECHAT,"client_id":old}))?;
        private_write(&temp.path().join(&old), b"old-context")?;
        store.append("turn_done", json!({"wechat_input":a.seq,"wechat_reply":"超额那条"}))?;
        let b = store.append("user", json!({"source":SOURCE_WECHAT,"client_id":new}))?;
        private_write(&temp.path().join(&new), b"new-context")?;
        store.append("turn_done", json!({"wechat_input":b.seq,"wechat_reply":"后面这条"}))?;
        let http = Client::new();
        flush(&http, &account, temp.path(), &store, CDN_UPLOAD).await?;
        let texts = server.await??;
        assert_eq!(texts, vec![("old-context".into(), "超额那条".into()), ("new-context".into(), "后面这条".into())]);
        // 再跑一次不会重发：测试接口已经关闭，有请求就会报错。
        flush(&http, &account, temp.path(), &store, CDN_UPLOAD).await?;
        Ok(())
    }

    #[test]
    fn credentials_only_go_to_wechat_https() {
        assert!(origin(ORIGIN).is_ok());
        assert!(origin("https://ilinkai.weixin.qq.com.example.org").is_err());
        assert!(origin("http://ilinkai.weixin.qq.com").is_err());
    }
}
