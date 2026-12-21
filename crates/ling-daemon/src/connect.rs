//! 教用户接聊天软件。各平台的接入说明随程序内置；LING 能自己做的（打开渠道模块、写入凭据、
//! 发起配对、出微信二维码、配对后发测试消息）由它自己做，只把必须本人动手的步骤交给用户。
//! 网络、代理之类不主动提；用户问了照常回答。
use crate::{channels, tasks, telegram, wechat};
use anyhow::{Context, Result, bail, ensure};
use ling_core::Input;
use ling_store::{Config, Store};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use tokio::sync::mpsc;

/// 渠道 id、中文名、内置接入说明
pub const GUIDES: [(&str, &str, &str); 7] = [
    ("wechat", "微信", include_str!("../guides/wechat.md")),
    ("telegram", "Telegram", include_str!("../guides/telegram.md")),
    ("feishu", "飞书", include_str!("../guides/feishu.md")),
    ("dingtalk", "钉钉", include_str!("../guides/dingtalk.md")),
    ("wecom", "企业微信", include_str!("../guides/wecom.md")),
    ("qq", "QQ", include_str!("../guides/qq.md")),
    ("whatsapp", "WhatsApp", include_str!("../guides/whatsapp.md")),
];

#[cfg(test)]
fn label(id: &str) -> Option<&'static str> {
    GUIDES.iter().find(|(i, ..)| *i == id).map(|(_, l, _)| *l)
}

/// 这个渠道的模块在不在编译产物里、在 config.toml 里开没开
fn module(config: &Config, id: &str) -> bool {
    match id {
        "wechat" => config.modules.wechat(),
        "telegram" => config.modules.telegram(),
        _ => config.modules.channels(),
    }
}

/// 一个渠道现在怎样：未配置 / 等配对 / 已绑定
pub fn describe(home: &Path, id: &str) -> Result<String> {
    match id {
        "wechat" => Ok(if home.join("wechat-account.json").try_exists()? { "微信 已绑定本人".into() } else { "微信 未配置".into() }),
        "telegram" => telegram::describe(home),
        _ => channels::describe(home, id),
    }
}

/// 是否已和本人私聊接通
pub fn paired(home: &Path, id: &str) -> bool {
    match id {
        "wechat" => home.join("wechat-account.json").is_file(),
        "telegram" => telegram::describe(home).is_ok_and(|t| t.contains("已绑定")),
        _ => channels::paired(home, id).unwrap_or(false),
    }
}

/// 所有渠道一览，`ling channels` 和 channels 工具共用
pub fn overview(home: &Path, config: &Config) -> String {
    GUIDES
        .iter()
        .map(|(id, label, _)| {
            let state = describe(home, id).unwrap_or_else(|e| format!("{label} 状态读不出：{e}"));
            let state = state.lines().next().unwrap_or_default().to_owned();
            if module(config, id) { state } else { format!("{state}（渠道模块未开，接入时会自动打开）") }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 打开渠道模块并写回 config.toml；返回这次是不是新打开的
pub fn enable(home: &Path, id: &str) -> Result<bool> {
    let mut config = Config::load_raw(home)?;
    if module(&config, id) { return Ok(false); }
    match id {
        "wechat" => config.modules.wechat = true,
        "telegram" => config.modules.telegram = true,
        _ => config.modules.channels = true,
    }
    config.save(home)?;
    Ok(true)
}

/// 微信扫码绑定进行中时，验证码从这里交给等待的那一步
static PIN: std::sync::Mutex<Option<mpsc::UnboundedSender<String>>> = std::sync::Mutex::new(None);

/// 把二维码内容画成 PNG
fn qr_png(content: &str) -> Result<Vec<u8>> {
    let code = qrcode::QrCode::new(content)?;
    let width = code.width();
    let (scale, quiet) = (8u32, 4u32);
    let side = (width as u32 + quiet * 2) * scale;
    let colors = code.to_colors();
    let img = image::GrayImage::from_fn(side, side, |x, y| {
        let (cx, cy) = (x / scale, y / scale);
        let dark = cx >= quiet && cy >= quiet && cx < quiet + width as u32 && cy < quiet + width as u32
            && colors[((cy - quiet) as usize) * width + (cx - quiet) as usize] == qrcode::Color::Dark;
        image::Luma([if dark { 0 } else { 255 }])
    });
    let mut out = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)?;
    Ok(out)
}

/// 在这台电脑的屏幕上打开一个文件（本机聊天时给本人看二维码）
fn show_on_screen(path: &Path) {
    let mut cmd = if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else if cfg!(windows) {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", ""]);
        c
    } else {
        std::process::Command::new("xdg-open")
    };
    let _ = cmd.arg(path).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
}

/// 前台的 channels 工具
pub struct Connect {
    pub home: std::path::PathBuf,
    pub store: Store,
    pub front: mpsc::UnboundedSender<Input>,
    /// 新打开的渠道，交给守护进程当场启动收发
    pub start: mpsc::UnboundedSender<&'static str>,
}

impl Connect {
    pub async fn handle(&self, args: &Value) -> Result<Value> {
        let action = args["action"].as_str().unwrap_or("status");
        let id = args["channel"].as_str().unwrap_or_default();
        let origin = args["origin"].as_str().unwrap_or_default();
        if action == "status" {
            let config = Config::load_raw(&self.home)?;
            return Ok(json!(overview(&self.home, &config)));
        }
        let (id, name) = GUIDES.iter().find(|(i, ..)| *i == id).map(|(i, l, _)| (*i, *l)).context("channel 要写 wechat、telegram、feishu、dingtalk、wecom、qq、whatsapp 之一")?;
        match action {
            "guide" => {
                let guide = GUIDES.iter().find(|(i, ..)| *i == id).map(|(.., g)| *g).unwrap_or_default();
                Ok(json!(format!("{guide}\n\n现在的状态：{}", describe(&self.home, id)?)))
            }
            "connect" => self.connect(id, name, &args["fields"], origin).await,
            "code" => {
                let code = args["fields"]["code"].as_str().unwrap_or_default().trim().to_owned();
                ensure!(id == "wechat" && !code.is_empty(), "只有微信绑定会要验证码，写在 fields.code");
                let tx = PIN.lock().ok().and_then(|p| p.clone()).context("现在没有在等微信验证码")?;
                tx.send(code).map_err(|_| anyhow::anyhow!("微信绑定已经结束，请重新发起"))?;
                Ok(json!("验证码已交给微信，等确认"))
            }
            _ => bail!("action 只能是 status、guide、connect、code"),
        }
    }

    async fn connect(&self, id: &'static str, name: &'static str, fields: &Value, origin: &str) -> Result<Value> {
        let field = |k: &str| fields[k].as_str().map(str::trim).unwrap_or_default().to_owned();
        let text = match id {
            "wechat" => return self.wechat(origin).await,
            "telegram" => {
                let proxy = fields["proxy"].as_str().map(str::trim).unwrap_or_default();
                telegram::setup(&self.home, &field("token"), proxy)?
            }
            _ => {
                let values: Vec<String> = match &fields["values"] {
                    Value::Array(v) => v.iter().map(|x| x.as_str().unwrap_or_default().to_owned()).collect(),
                    _ => Vec::new(),
                };
                let need = channels::prompts(id);
                ensure!(values.len() == need.len(), "{name} 要按顺序填 {} 项（fields.values）：{}", need.len(), need.join("、"));
                channels::setup(&self.home, id, values)?
            }
        };
        self.opened(id)?;
        self.watch(id, name);
        let _ = self.store.log(&format!("渠道接入：{name} 已写入凭据"));
        Ok(json!(format!("{text}\n把配对这一行原样转告用户。配对成功后会通知你，那时用 send_reply 往{name}发一句简短的测试消息。")))
    }

    async fn wechat(&self, origin: &str) -> Result<Value> {
        let qr = wechat::begin(&self.home).await?;
        let dir = ling_store::files_root(&self.home).join(ling_store::TEMP);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("微信绑定二维码.png");
        std::fs::write(&path, qr_png(&qr.content)?)?;
        let (tx, pins) = mpsc::unbounded_channel();
        if let Ok(mut p) = PIN.lock() { *p = Some(tx); }
        let (home, store, front) = (self.home.clone(), self.store.clone(), self.front.clone());
        let asked_store = store.clone();
        let asked_front = front.clone();
        tokio::spawn(async move {
            let result = wechat::finish(&home, qr, pins, move || {
                let _ = tasks::system_input(&asked_store, &asked_front, "[渠道接入] 微信要验证码：请让用户把手机微信上显示的数字验证码告诉你，再用 channels（action code，fields.code）交上去。", false, true);
            }).await;
            if let Ok(mut p) = PIN.lock() { *p = None; }
            let text = match result {
                Ok(done) => format!("[渠道接入] {done} 请用 send_reply 往微信发一句简短的测试消息，再告诉用户已接好。"),
                Err(e) => format!("[渠道接入] 微信绑定没成：{e}。告诉用户，需要的话重新发起。"),
            };
            let _ = store.log(text.trim_start_matches("[渠道接入] "));
            let _ = tasks::system_input(&store, &front, &text, false, true);
        });
        self.opened("wechat")?;
        let local = origin.is_empty() || origin == "terminal";
        if local { show_on_screen(&path); }
        let how = if local {
            "已在这台电脑的屏幕上打开二维码。".to_owned()
        } else {
            format!("用户不在电脑前：用 reply_image（source file，image_path 填上面的路径）把二维码发到{}。", if origin == "app" { "App" } else { "当前渠道" })
        };
        Ok(json!(format!("二维码已生成：{}\n{how}请用户用本人的微信扫码并在手机上确认，8 分钟内有效。绑好或失败都会通知你。", path.display())))
    }

    /// 打开模块，并让守护进程当场开始收发
    fn opened(&self, id: &'static str) -> Result<()> {
        enable(&self.home, id)?;
        let _ = self.start.send(id);
        Ok(())
    }

    /// 等本人在机器人私聊里配对，最多 15 分钟；配上了通知前台发测试消息
    fn watch(&self, id: &'static str, name: &'static str) {
        if paired(&self.home, id) { return; }
        let (home, store, front) = (self.home.clone(), self.store.clone(), self.front.clone());
        tokio::spawn(async move {
            for _ in 0..180 {
                tokio::time::sleep(Duration::from_secs(5)).await;
                if paired(&home, id) {
                    let _ = tasks::system_input(&store, &front, &format!("[渠道接入] {name} 已和本人私聊配对成功。请用 send_reply 往{name}发一句简短的测试消息，再告诉用户已接好。"), false, true);
                    return;
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_channel_has_a_guide_and_a_label() {
        for (id, label_text, guide) in GUIDES {
            assert_eq!(label(id), Some(label_text));
            assert!(guide.len() > 200, "{id} 的说明太短");
            assert!(!guide.contains("代理"), "{id} 的说明不主动提代理");
        }
    }

    #[test]
    fn qr_png_is_a_png() {
        let png = qr_png("https://example.com/bind?x=1").unwrap();
        assert_eq!(&png[1..4], b"PNG");
    }

    #[test]
    fn overview_lists_every_channel_and_marks_closed_modules() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.modules.telegram = false;
        let text = overview(dir.path(), &config);
        assert_eq!(text.lines().count(), GUIDES.len());
        assert!(text.contains("Telegram 未配置（渠道模块未开"));
    }

    #[test]
    fn enable_writes_module_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.modules.telegram = false;
        config.save(dir.path()).unwrap();
        assert!(enable(dir.path(), "telegram").unwrap());
        assert!(!enable(dir.path(), "telegram").unwrap());
        assert!(Config::load_raw(dir.path()).unwrap().modules.telegram());
    }
}
