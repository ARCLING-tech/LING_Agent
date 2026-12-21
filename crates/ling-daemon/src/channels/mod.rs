//! 五个平台共用本人配对、输入去重和按来源回信；未配置时只等待本地配置。
use super::{
    Command, State,
    social_outbox::{self, Part, Transport},
};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, RequestBuilder};
use ling_protocol::Method;
use ling_store::{Store, private_write};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::time::sleep;

mod api;
mod events;
mod registration;
pub use registration::feishu_qr;
mod sockets;
#[cfg(test)]
mod tests;
mod whatsapp;
pub const NAMES: [&str; 5] = ["feishu", "dingtalk", "wecom", "qq", "whatsapp"];
/// 收到的文件名前面用的渠道名
fn label(name: &str) -> &'static str {
    match name {
        "feishu" => "飞书",
        "dingtalk" => "钉钉",
        "wecom" => "企业微信",
        "qq" => "QQ",
        "whatsapp" => "WhatsApp",
        _ => "其他渠道",
    }
}
pub fn prompts(name: &str) -> &'static [&'static str] {
    match name {
        "feishu" => &["飞书自建应用 App ID", "App Secret"],
        "dingtalk" => &["钉钉 Stream 应用 Client ID（RobotCode）", "Client Secret"],
        "wecom" => &["企业微信长连接 Bot ID", "Secret"],
        "qq" => &[
            "QQ 机器人 App ID",
            "App Secret",
            "沙箱输入 sandbox，正式环境输入 live",
        ],
        "whatsapp" => &[
            "WhatsApp Phone Number ID",
            "Meta 访问令牌",
            "Meta App Secret",
            "自定 Webhook Verify Token",
        ],
        _ => &[],
    }
}
#[derive(Serialize, Deserialize)]
struct Account {
    id: String,
    secret: String,
    extra: Vec<String>,
    generation: String,
    pairing: String,
}
fn config(home: &Path, name: &str) -> PathBuf {
    home.join(format!("{name}-account.json"))
}
fn directory(home: &Path, name: &str, a: &Account) -> PathBuf {
    home.join(name).join(&a.generation)
}
pub fn setup(home: &Path, name: &str, fields: Vec<String>) -> Result<String> {
    ensure!(
        NAMES.contains(&name)
            && fields.len() == prompts(name).len()
            && fields.iter().all(|s| !s.trim().is_empty()),
        "配置项不能为空"
    );
    if name == "qq" {
        ensure!(
            matches!(fields[2].trim(), "sandbox" | "live"),
            "QQ 环境须为 sandbox 或 live"
        );
    }
    if matches!(name, "qq" | "whatsapp") {
        ensure!(
            fields[0].trim().bytes().all(|b| b.is_ascii_digit()),
            "账号 ID 应为数字"
        );
    }
    fs::create_dir_all(home)?;
    let path = config(home, name);
    let mut a = Account {
        id: fields[0].trim().into(),
        secret: fields[1].trim().into(),
        extra: fields[2..].iter().map(|s| s.trim().to_owned()).collect(),
        generation: uuid::Uuid::new_v4().to_string(),
        pairing: uuid::Uuid::new_v4().simple().to_string(),
    };
    if path.try_exists()? {
        let old: Account = serde_json::from_slice(&fs::read(&path)?)?;
        if old.id == a.id && (name != "qq" || a.extra == old.extra) {
            a.generation = old.generation;
            a.pairing = old.pairing;
        }
    }
    private_write(&path, &serde_json::to_vec(&a)?)?;
    describe(home, name)
}
pub fn status(home: &Path, name: &str) -> Result<()> {
    println!("{}", describe(home, name)?);
    Ok(())
}
/// 渠道现在的状态：未配置、等待配对（附配对口令）或已绑定
pub fn describe(home: &Path, name: &str) -> Result<String> {
    ensure!(NAMES.contains(&name), "未知渠道");
    let path = config(home, name);
    if !path.try_exists()? {
        return Ok(format!("{} 未配置", label(name)));
    }
    let a: Account = serde_json::from_slice(&fs::read(path)?)?;
    let mut text = String::new();
    if name == "whatsapp" {
        text.push_str("Meta HTTPS 回调需转发到本机 127.0.0.1:47829/whatsapp，订阅 messages。\n");
    }
    if paired(home, name)? {
        text.push_str(&format!("{} 已绑定本人私聊", label(name)));
    } else {
        text.push_str(&format!("{} 等待配对，请在机器人私聊发送：\n/start {}", label(name), a.pairing));
    }
    Ok(text)
}
/// 是否已和本人私聊配对
pub fn paired(home: &Path, name: &str) -> Result<bool> {
    let path = config(home, name);
    if !path.try_exists()? { return Ok(false); }
    let a: Account = serde_json::from_slice(&fs::read(path)?)?;
    Ok(directory(home, name, &a).join("owner").try_exists()?)
}
fn field<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str()
        .filter(|s| !s.is_empty())
        .context("平台消息缺少字段")
}
async fn response(r: RequestBuilder) -> Result<reqwest::Response> {
    #[cfg(test)]
    let r = tests::redirect(r)?;
    let r = r
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("平台网络请求失败"))?;
    ensure!(r.status().is_success(), "平台 HTTP {}", r.status().as_u16());
    Ok(r)
}
async fn json_response(r: RequestBuilder) -> Result<Value> {
    let v: Value = response(r)
        .await?
        .json()
        .await
        .map_err(|_| anyhow::anyhow!("平台响应格式无效"))?;
    for k in ["code", "errcode"] {
        if let Some(n) = v[k].as_i64() {
            ensure!(n == 0, "平台错误码 {n}");
        }
    }
    Ok(v)
}
#[derive(Serialize, Deserialize)]
struct Route {
    peer: String,
    mid: String,
}
struct Incoming {
    route: Route,
    text: String,
    attachments: Vec<Attachment>,
}
struct Attachment {
    image: bool,
    name: String,
    key: String,
    aes: String,
}
struct Channel {
    name: &'static str,
    a: Account,
    http: Client,
    dir: PathBuf,
    state: State,
    // 同一渠道按到达顺序处理，避免两个首次配对同时认领。
    input: Mutex<()>,
    token_cache: Mutex<Option<(std::time::Instant, String)>>,
    rpc: mpsc::Sender<sockets::Rpc>,
}
impl Channel {
    async fn ingest(&self, m: Incoming) -> Result<()> {
        let _guard = self.input.lock().await;
        let owner = self.dir.join("owner");
        if !owner.try_exists()? {
            if m.text.trim() != format!("/start {}", self.a.pairing) {
                return Ok(());
            }
            private_write(&owner, m.route.peer.as_bytes())?;
        }
        if fs::read_to_string(owner)? != m.route.peer {
            return Ok(());
        }
        let id = format!(
            "sc-{:x}",
            Sha256::digest(serde_json::to_vec(&(
                self.name,
                &self.a.generation,
                &m.route
            ))?)
        );
        private_write(&self.dir.join("latest-route"), &serde_json::to_vec(&m.route)?)?;
        if m.text.trim() == format!("/start {}", self.a.pairing) {
            return self
                .send_part(&m.route, &id, Part::Text("LING 已绑定你的私聊。"))
                .await;
        }
        let path = self.dir.join(&id);
        let mut text = m.text;
        let mut images = Vec::new();
        let mut note = String::new();
        for (i, f) in m.attachments.into_iter().enumerate() {
            let saved: Result<()> = async {
                let (bytes, name) = self.download(&m.route, &f).await?;
                if f.image {
                    let file = ling_store::received_path(
                        ling_store::channel_home(&self.dir),
                        label(self.name),
                        Some(&format!("{id}/{i}")),
                        ling_store::Received::Image("jpg"),
                    )?;
                    let (image, saved) = tokio::task::spawn_blocking(move || {
                        social_outbox::received_image(bytes, &file)
                    })
                    .await??;
                    images.push(image);
                    match saved {
                        Some(file) => text.push_str(&format!(
                            "\n收到图片，本机路径 {}",
                            serde_json::to_string(&file)?
                        )),
                        None => note.push_str("有图片没能存到本机，只能看不能转交。"),
                    }
                } else {
                    let name = name.rsplit(['/', '\\']).next().unwrap_or("").trim();
                    let name = if name.is_empty()
                        || name.starts_with('.')
                        || name.chars().any(char::is_control)
                    {
                        "附件"
                    } else {
                        name
                    };
                    let file = ling_store::received_path(
                        ling_store::channel_home(&self.dir),
                        label(self.name),
                        Some(&format!("{id}/{i}")),
                        ling_store::Received::File(name),
                    )?;
                    private_write(&file, &bytes)?;
                    text.push_str(&format!(
                        "\n收到文件，本机路径 {}",
                        serde_json::to_string(&file)?
                    ));
                }
                Ok(())
            }
            .await;
            if saved.is_err() {
                note.push_str("附件读取失败，请提示用户重发。");
            }
        }
        if text.trim().is_empty() {
            if images.is_empty() && note.is_empty() {
                return Ok(());
            }
            text = "我发来了附件。".into();
        }
        private_write(&path, &serde_json::to_vec(&m.route)?)?;
        let (reply, ack) = oneshot::channel();
        self.state
            .commands
            .send(Command {
                images,
                method: Method::SendMessage {
                    text,
                    source: self.name.into(),
                    client_id: Some(id),
                    note,
                },
                reply,
            })
            .await
            .map_err(|_| anyhow::anyhow!("LING 后台已停止"))?;
        ack.await?.map_err(|_| anyhow::anyhow!("LING 后台没收到消息"))?;
        Ok(())
    }
}
impl Transport for Channel {
    fn source(&self) -> &'static str {
        self.name
    }
    fn context(&self, dir: &Path, id: &str) -> Result<Option<String>> {
        if !id
            .strip_prefix("sc-")
            .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Ok(None);
        }
        let path = dir.join(id);
        if !path.try_exists()? {
            return Ok(None);
        }
        let raw = fs::read_to_string(path)?;
        let r: Route = serde_json::from_str(&raw)?;
        Ok((fs::read_to_string(dir.join("owner"))? == r.peer).then_some(raw))
    }
    fn owner_context(&self, dir: &Path, _: &Store) -> Result<String> {
        let peer = fs::read_to_string(dir.join("owner")).context("该渠道尚未绑定本人")?;
        let route = if dir.join("latest-route").try_exists()? {
            serde_json::from_slice::<Route>(&fs::read(dir.join("latest-route"))?)?
        } else { Route { peer: peer.clone(), mid: String::new() } };
        ensure!(route.peer == peer, "私聊绑定已变化");
        Ok(serde_json::to_string(&route)?)
    }
    async fn send(&self, ctx: &str, id: &str, part: Part<'_>) -> Result<()> {
        self.send_part(&serde_json::from_str(ctx)?, id, part).await
    }
}
pub(super) async fn monitor(name: &'static str, home: PathBuf, store: Store, state: State) {
    let path = config(&home, name);
    loop {
        let session: Result<()> = async {
            if !path.try_exists()? {
                return Ok(());
            }
            let raw = fs::read(&path)?;
            let a: Account = serde_json::from_slice(&raw)?;
            let dir = directory(&home, name, &a);
            fs::create_dir_all(&dir)?;
            let (rpc, rx) = mpsc::channel(16);
            let ch = Arc::new(Channel {
                name,
                a,
                http: Client::builder().timeout(Duration::from_secs(60)).build()?,
                dir,
                state: state.clone(),
                input: Mutex::new(()),
                token_cache: Mutex::new(None),
                rpc,
            });
            let inbox = async {
                if name == "whatsapp" {
                    whatsapp::listen(ch.clone()).await
                } else {
                    sockets::listen(&ch, rx).await
                }
            };
            let changed = async {
                loop {
                    sleep(Duration::from_secs(3)).await;
                    if fs::read(&path).ok().as_deref() != Some(&raw) {
                        break;
                    }
                }
            };
            tokio::select! {
                _=state.routes.serve(&*ch,&ch.dir,&store)=>Ok(()),
                r=inbox=>r,
                r=social_outbox::deliver(&*ch,&ch.dir,&store,state.events.subscribe())=>r,
                _=changed=>Ok(())
            }
        }
        .await;
        if let Err(e) = session {
            let _ = store.log(&format!("{name} 渠道重连：{e}"));
        }
        sleep(Duration::from_secs(5)).await;
    }
}
