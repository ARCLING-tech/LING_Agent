//! Computer Live：
//! 前台调 computer_live 就开一次，马上返回，不等它。开着时用户对着电脑说话（或在屏幕顶部胶囊里打字），
//! 一句一句交给 FreeFall 当场做，回话显示在顶部胶囊里，LING 不出声。
//! 用户说不用了 / 结束（由模型判断，不靠关键词）就收工，往主聊天里记一句总结；
//! 双击 Esc 是强制退出：不总结，只记一句「强制退出了」。
//!
//! 「直接做」（mode = direct）：主模型交代一件一句话说得清的电脑活。胶囊照样在，麦克风开场就暂停
//! （用户可以点按钮接着听），马上开做，做完自动收工、把电脑还给用户，总结交回主聊天，由主模型在原渠道回复。
//! 要用户扫码、输验证码时胶囊上一直提示；两分钟没有进展就退出，告诉主模型卡在哪。

use anyhow::{Result, ensure};
use ling_live::{ESC_STOP, Out, Session, Settings, default_exe};
use ling_model::{Client, Item, Request};
use ling_protocol::Event;
use ling_store::{Config, Model, Store};
use ling_tools::ControlCall;
use serde_json::json;
use std::{path::PathBuf, sync::{Arc, Mutex}, time::{Duration, Instant}};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use crate::capsule::{self, Capsule, Typed};

pub struct Live {
    enabled: bool,
    role: Model,
    client: Client,
    models: PathBuf,
    /// 开着时：前台又调 computer_live 带的话交到这里
    active: Mutex<Option<mpsc::UnboundedSender<String>>>,
}

/// 强制退出时交给主聊天的话
const FORCED: &str = "[Computer Live]用户双击 Esc 强制退出了 Computer Live，未得到总结。";
/// 「直接做」等用户扫码、输验证码最多等这么久
const WAIT_USER: Duration = Duration::from_secs(120);

/// 怎么开：对话（听用户一句一句说）或直接做（做完一件就收工）
#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode { Talk, Direct }

impl Live {
    pub fn new(config: &Config, home: &std::path::Path) -> Self {
        let role = config.models.live.as_ref().unwrap_or(&config.models.front);
        Self {
            enabled: config.modules.live(),
            role: role.clone(),
            client: Client::configured(config, role),
            models: models_dir(home, config),
            active: Mutex::new(None),
        }
    }

    /// 开着没有（开着时本机聊天页不收话，请用户在顶部说或打字）
    pub fn running(&self) -> bool { self.active.lock().is_ok_and(|a| a.is_some()) }

    /// 前台的 computer_live：没开就开，开着就把这句交过去。都马上返回
    pub fn handle(self: &Arc<Self>, call: ControlCall, store: Store, events: broadcast::Sender<Event>, notes: mpsc::UnboundedSender<String>, stop: CancellationToken) {
        let task = call.args["task"].as_str().unwrap_or("").trim().to_owned();
        let mode = if call.args["mode"] == "direct" { Mode::Direct } else { Mode::Talk };
        let origin = call.args["origin"].as_str().map(channel_name).filter(|o| !o.is_empty());
        let result = self.open(task, mode, origin, store, events, notes, stop).map_err(|e| e.to_string());
        let _ = call.reply.send(result);
    }

    #[allow(clippy::too_many_arguments)]
    fn open(self: &Arc<Self>, task: String, mode: Mode, origin: Option<String>, store: Store, events: broadcast::Sender<Event>, notes: mpsc::UnboundedSender<String>, stop: CancellationToken) -> Result<serde_json::Value> {
        ensure!(self.enabled, "请在 config.toml 的 [modules] 打开 computer_live");
        ensure!(mode == Mode::Talk || !task.is_empty(), "直接做要在 task 里写清要做的事");
        let mut active = self.active.lock().map_err(|_| anyhow::anyhow!("Computer Live 状态丢失"))?;
        if let Some(tx) = active.as_ref() {
            if !task.is_empty() { let _ = tx.send(task); }
            return Ok(json!({"text":"Computer Live 已经开着，这件已经交给它"}));
        }
        ensure!(default_exe().is_file(), "没找到 Computer Live 要用的组件：发布包里 ling 旁边应该有 python 文件夹，请用完整的发布包重新安装");
        let (tx, rx) = mpsc::unbounded_channel();
        *active = Some(tx);
        drop(active);
        let live = self.clone();
        let first = (!task.is_empty()).then_some(task);
        let _ = store.log(&format!("Computer Live 开工（{}）{}", if mode == Mode::Direct { "直接做" } else { "对话" }, first.as_deref().map(|t| format!("：{t}")).unwrap_or_default()));
        tokio::spawn(async move {
            let ended = live.run(&store, &events, first, mode, rx, stop).await;
            if let Ok(mut a) = live.active.lock() { *a = None; }
            let time = chrono::Local::now().format("%H:%M");
            let note = match (ended, mode) {
                (Ended::Forced, _) => FORCED.to_owned(),
                (Ended::Summary(summary), Mode::Talk) => format!("[Computer Live] {time} 刚才 Computer Live 替你在电脑上做了：{summary}。用户全程在场，对用户来说这就是你做的；接着自然往下聊，不用提交接、不用表明身份"),
                (Ended::Summary(summary), Mode::Direct) => {
                    let reply = match &origin {
                        Some(o) => format!("用户是从{o}交代的：用 send_reply 发到{o}，一两句说结果，并用 screen 附上现在的屏幕截图"),
                        None => "用一两句告诉用户结果".into(),
                    };
                    format!("[Computer Live] {time} 直接做完了，电脑已交还用户：{summary}。{reply}；没做成的说清卡在哪。对用户来说这就是你做的，不用提交接")
                }
            };
            let summary = store.redact(&note);
            let _ = store.log(&format!("Computer Live 收工：{summary}"));
            let _ = store.append("computer_live", json!({"summary":summary}));
            let _ = events.send(Event::Notice { kind: "live_end".into(), text: summary.trim_start_matches("[Computer Live] ").to_owned() });
            let _ = notes.send(summary);
        });
        Ok(json!({"started":true,"text":"Computer Live 已打开，在后台听用户说话、看着屏幕做；结束后聊天里会多一句它做了什么。这轮不用等它"}))
    }

    async fn run(&self, store: &Store, events: &broadcast::Sender<Event>, first: Option<String>, mode: Mode, mut more: mpsc::UnboundedReceiver<String>, stop: CancellationToken) -> Ended {
        let log: ling_live::Log = { let s = store.clone(); Arc::new(move |line: &str| { let _ = s.log(line); }) };
        let started = Instant::now();
        // 顶部胶囊（另一个进程）；起不来就把听到的和回话显示在聊天页
        let (mut ui, mut typed) = Show::open(store, events).await;
        ui.status("正在打开…");
        let (heard_tx, mut heard) = mpsc::unbounded_channel();
        let ears = listen(&self.models, store, heard_tx);
        let ears = match ears {
            Ok(e) => Some(e),
            Err(hint) => { let _ = store.log(&format!("Computer Live 不听：{hint}")); ui.mic(Some(hint)); None }
        };
        // 直接做：开场先不听，按钮显示暂停，用户点了才接着听
        if mode == Mode::Direct {
            if let Some(e) = &ears { e.mute(true); }
            ui.muted(true);
        }
        let settings = Settings { exe: default_exe(), data_dir: store.home().join("freefall"), model: self.role.model.clone(), effort: self.role.effort.clone(), frame_width: 1280 };
        let mut transcript: Vec<String> = Vec::new();
        let session = tokio::select! {
            s = Session::open(settings, self.client.clone(), log.clone()) => s,
            _ = stop.cancelled() => Err(anyhow::anyhow!("LING 停了")),
        };
        let mut session = match session {
            Ok(s) => s,
            Err(e) => {
                let _ = store.log(&format!("Computer Live 没开起来：{e:#}"));
                ui.reply("电脑这边没开起来。", false);
                tokio::time::sleep(Duration::from_secs(3)).await;
                ui.close().await;
                return Ended::Summary(format!("没开起来（{e:#}），什么也没做。"));
            }
        };
        let _ = store.log(&format!("Computer Live 开好了，用了 {:.1} 秒", started.elapsed().as_secs_f64()));
        ui.status("");
        let (exit_tx, mut exit_rx) = mpsc::unbounded_channel::<String>();
        let mut said = false;
        let mut working = false;
        // 直接做：等用户扫码、输验证码从什么时候开始，说了什么
        let mut waiting: Option<(Instant, String)> = None;
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        let say = |me: &Self, ui: &mut Show, transcript: &mut Vec<String>, session: &Session, text: String, said: &mut bool, working: &mut bool| {
            let _ = store.log(&format!("Computer Live 收到：{text}"));
            transcript.push(format!("用户：{text}"));
            ui.heard(&text);
            // 是不是让它收工，交给模型判断（跟活一起并行，不拖慢干活）
            let (client, role, exit_tx, t) = (me.client.clone(), me.role.clone(), exit_tx.clone(), text.clone());
            tokio::spawn(async move { if wants_exit(&client, &role, &t).await { let _ = exit_tx.send(t); } });
            session.task(&text);
            // 下面的小胶囊只在两种时候出现：真动电脑（Out::Acting 才显示「正在操作电脑…」）和回话；平时只有上面的输入条
            ui.status("");
            *said = false; *working = true;
        };
        if let Some(t) = first { say(self, &mut ui, &mut transcript, &session, t, &mut said, &mut working); }
        let ended = loop {
            tokio::select! {
                _ = stop.cancelled() => break Ended::Summary(summary_text(self, &transcript, started, "LING 停了").await),
                _ = tick.tick(), if waiting.is_some() => {
                    if let Some((since, ask)) = &waiting && since.elapsed() >= WAIT_USER {
                        let ask = ask.clone();
                        ui.reply("等了两分钟没有回应，先退出了。", false);
                        break Ended::Summary(summary_text(self, &transcript, started, &format!("要用户处理（{ask}），两分钟没有回应，先退出")).await);
                    }
                }
                Some(t) = more.recv() => { waiting = None; say(self, &mut ui, &mut transcript, &session, t, &mut said, &mut working) }
                Some(h) = heard.recv() => match h {
                    Heard::Text(t) => { waiting = None; say(self, &mut ui, &mut transcript, &session, t, &mut said, &mut working) }
                    Heard::Partial(t) => ui.partial(&t),
                    Heard::Level(l) => ui.level(l),
                    Heard::Mic(who) => ui.mic(who.map(|w| format!("麦克风被 {w} 占用，可以打字"))),
                },
                Some(t) = typed.recv() => match t {
                    Typed::Text(t) => { waiting = None; say(self, &mut ui, &mut transcript, &session, t, &mut said, &mut working) }
                    Typed::Mute(on) => if let Some(e) = &ears { e.mute(on); },
                },
                Some(text) = exit_rx.recv() => {
                    ui.reply("好，电脑还给你。", false);
                    break Ended::Summary(summary_text(self, &transcript, started, &format!("用户说「{text}」，收工")).await);
                }
                out = session.out.recv() => match out {
                    Some(Out::Say(t)) => {
                        transcript.push(format!("Computer Live：{t}"));
                        said = true;
                        let hold = needs_user(&t);
                        if mode == Mode::Direct { waiting = hold.then(|| (Instant::now(), t.clone())); }
                        ui.reply(&t, hold);
                    }
                    Some(Out::Acting) => ui.status("正在操作电脑…"),
                    Some(Out::Done(r)) => {
                        // 做的时候补的话手那边合进同一件重做，所以一件结束就是全做完了
                        working = false;
                        ui.status("");
                        let ok = r.is_ok();
                        match r {
                            Ok(()) => { transcript.push("（这件做完了）".into()); if !said { ui.reply("好了。", false); } }
                            Err(why) => { transcript.push(format!("（这件没做成：{why}）")); if !said { ui.reply("这件没做成。", false); } }
                        }
                        said = false;
                        // 直接做：这件做完（或没做成）就收工，把电脑还给用户
                        if mode == Mode::Direct {
                            break Ended::Summary(summary_text(self, &transcript, started, if ok { "直接做完，自动交还" } else { "没做成，自动交还" }).await);
                        }
                    }
                    Some(Out::Lost(why)) if why == ESC_STOP => break Ended::Forced,
                    Some(Out::Lost(why)) => { ui.reply("先停下了。", false); break Ended::Summary(summary_text(self, &transcript, started, &format!("手停了：{why}")).await); }
                    None => break Ended::Summary(summary_text(self, &transcript, started, "连接断了").await),
                },
            }
        };
        let _ = working;
        drop(ears);
        session.close().await;
        // 最后一句回话留一会儿再收起
        if !matches!(ended, Ended::Forced) { tokio::time::sleep(Duration::from_millis(1500)).await; }
        ui.close().await;
        ended
    }
}

enum Ended { Forced, Summary(String) }

/// 顶部胶囊在就交给胶囊；不在就显示在聊天页（这时只显示听到的整句和回话）
struct Show { capsule: Option<Capsule>, events: broadcast::Sender<Event> }
impl Show {
    async fn open(store: &Store, events: &broadcast::Sender<Event>) -> (Self, mpsc::UnboundedReceiver<Typed>) {
        let (capsule, typed) = match capsule::open(store.home()).await {
            Ok((c, t)) => {
                // 胶囊开起来了：聊天页收到这条就把自己所在的终端收起来，结束（live_end）时再叫回来（§5.53）
                let _ = events.send(Event::Notice { kind: "live_start".into(), text: "Computer Live 开了：在屏幕顶部说话或打字；双击 Esc 退出".into() });
                (Some(c), t)
            }
            Err(e) => {
                let _ = store.log(&format!("顶部胶囊没有打开，改在聊天页显示：{e:#}"));
                let _ = events.send(Event::Notice { kind: "live".into(), text: "Computer Live 开了：对着电脑直接说；双击 Esc 退出".into() });
                (None, mpsc::unbounded_channel().1)
            }
        };
        (Self { capsule, events: events.clone() }, typed)
    }
    fn send(&mut self, value: serde_json::Value) {
        if let Some(c) = &mut self.capsule && !c.send(&value) { self.capsule = None; }
    }
    fn chat(&self, kind: &str, text: &str) {
        if self.capsule.is_none() { let _ = self.events.send(Event::Notice { kind: kind.into(), text: text.into() }); }
    }
    fn status(&mut self, text: &str) { self.send(json!({"status":text})); }
    fn heard(&mut self, text: &str) { self.send(json!({"heard":text})); self.chat("live_user", text); }
    fn partial(&mut self, text: &str) { self.send(json!({"partial":text})); }
    fn level(&mut self, level: f32) { self.send(json!({"level":level})); }
    /// 麦克风暂停（true）或在听（false），胶囊按钮跟着变
    fn muted(&mut self, on: bool) { self.send(json!({"muted":on})); }
    fn mic(&mut self, busy: Option<String>) { self.chat("live", busy.as_deref().unwrap_or("麦克风好了，接着听")); self.send(json!({"mic":busy})); }
    /// hold = 要用户处理的（扫码、验证码），一直留着
    fn reply(&mut self, text: &str, hold: bool) { self.send(json!({"reply":text,"hold":hold})); self.chat("live", text); }
    async fn close(self) { if let Some(c) = self.capsule { c.close().await; } }
}

/// 渠道名换成给模型看的中文
fn channel_name(source: &str) -> String {
    match source { "wechat" => "微信", "telegram" => "Telegram", "feishu" => "飞书", "dingtalk" => "钉钉", "wecom" => "企业微信", "qq" => "QQ", "whatsapp" => "WhatsApp", "app" => "App", "terminal" | "" => "", other => other }.to_owned()
}

/// 回话里要用户自己动手的（扫码、验证码、接管），胶囊上一直留着，不按字数收起
fn needs_user(text: &str) -> bool {
    ["扫码", "二维码", "验证码", "接管", "滑块"].iter().any(|k| text.contains(k))
}

enum Heard { Level(f32), Partial(String), Text(String), Mic(Option<String>) }

#[cfg(feature = "voice")]
struct Ears(ling_voice::Listening);
#[cfg(feature = "voice")]
impl Ears { fn mute(&self, on: bool) { self.0.mute(on); } }
#[cfg(not(feature = "voice"))]
struct Ears;
#[cfg(not(feature = "voice"))]
impl Ears { fn mute(&self, _: bool) {} }

/// 开麦克风听。打不开返回给用户看的一句（可以改打字）
#[cfg(feature = "voice")]
fn listen(models: &std::path::Path, store: &Store, tx: mpsc::UnboundedSender<Heard>) -> Result<Ears, String> {
    let log: ling_voice::Log = { let s = store.clone(); Arc::new(move |line: String| { let _ = s.log(&line); }) };
    let notify: ling_voice::Notify = Arc::new(move |h| { let _ = tx.send(match h {
        ling_voice::Heard::Level(l) => Heard::Level(l),
        ling_voice::Heard::Partial(t) => Heard::Partial(t),
        ling_voice::Heard::Text(t) => Heard::Text(t),
        ling_voice::Heard::Mic(w) => Heard::Mic(w),
    }); });
    ling_voice::listen(models, log, notify).map(Ears).map_err(|e| {
        let _ = store.log(&format!("Computer Live 麦克风没打开：{e:#}"));
        let text = format!("{e:#}");
        if text.contains("模型") { "没找到听写模型，可以打字".to_owned() }
        else if cfg!(target_os = "macos") { "麦克风打不开：到 系统设置 → 隐私与安全性 → 麦克风 允许 LING，可以先打字".to_owned() }
        else if cfg!(windows) { "麦克风打不开：到 设置 → 隐私和安全性 → 麦克风 允许桌面应用使用，可以先打字".to_owned() }
        else { "麦克风打不开，可以打字".to_owned() }
    })
}
#[cfg(not(feature = "voice"))]
fn listen(_: &std::path::Path, _: &Store, _: mpsc::UnboundedSender<Heard>) -> Result<Ears, String> { Err("这个版本没有听写，可以打字".into()) }

#[cfg(feature = "voice")]
fn models_dir(home: &std::path::Path, config: &Config) -> PathBuf { ling_voice::models_dir(home, &config.voice.models_dir) }
#[cfg(not(feature = "voice"))]
fn models_dir(home: &std::path::Path, _: &Config) -> PathBuf { home.join("models") }

/// 用户这句是不是让它收工（不用电脑了、结束、你退下吧）。拿不准就当不是
async fn wants_exit(client: &Client, role: &Model, text: &str) -> bool {
    let request = Request { instructions: "你在判断用户对一个正在帮他操作电脑的助手说的话。可能是语音识别转的字，会有错字。\n- 让助手结束、退出、把电脑还回来（例如「电脑还给你」「结束吧」「你退下吧」「没事了，你走吧」）：只回 EXIT。\n- 句子里还交代了要在电脑上做的事，哪怕开头有「好了」「不用了」（例如「好了，不用了，关闭百度」是让它关百度、接着用）：只回 GO。\n- 要它继续做事、问问题或别的：只回 GO。\n拿不准回 GO。".into(),
        input: vec![Item::message("user", text)], tools: vec![], model: role.model.clone(), effort: role.effort.clone(), max_output_tokens: 256, cache_key: "ling-live-exit".into() };
    matches!(tokio::time::timeout(Duration::from_secs(15), client.collect_text(request, CancellationToken::new())).await,
        Ok(Ok(t)) if t.trim().to_uppercase().starts_with("EXIT"))
}

/// 一句话总结这次做了什么（给主 Agent 看）；模型不回就列出用户交代的事
async fn summary_text(live: &Live, transcript: &[String], started: Instant, end: &str) -> String {
    let minutes = started.elapsed().as_secs() / 60;
    let summary = match summarize(&live.client, &live.role, transcript).await {
        Some(s) => s,
        None => {
            let asks: Vec<&str> = transcript.iter().filter_map(|l| l.strip_prefix("用户：")).collect();
            if asks.is_empty() { "用户没交代具体的事。".into() } else { format!("用户让做：{}。", asks.join("；")) }
        }
    };
    format!("{summary}（用了约 {minutes} 分钟，结束原因：{end}）")
}

async fn summarize(client: &Client, role: &Model, transcript: &[String]) -> Option<String> {
    if transcript.is_empty() { return None; }
    let text: String = transcript.join("\n").chars().rev().take(6000).collect::<Vec<_>>().into_iter().rev().collect();
    let request = Request { instructions: "下面是用户和 Computer Live 刚才的对话记录（Computer Live 在当场替用户操作电脑）。用一句中文总结做了什么、结果如何（写给另一个助手看，不超过 80 字，不要客套）。".into(),
        input: vec![Item::message("user", text)], tools: vec![], model: role.model.clone(), effort: role.effort.clone(), max_output_tokens: 300, cache_key: "ling-live-summary".into() };
    let t = tokio::time::timeout(Duration::from_secs(30), client.collect_text(request, CancellationToken::new())).await.ok()?.ok()?;
    let t = t.trim().to_string();
    (!t.is_empty()).then_some(t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[tokio::test]
    async fn front_tool_task_is_optional_and_returns_at_once() -> Result<()> {
        let (events, _) = broadcast::channel(2);
        let (control, mut calls) = mpsc::unbounded_channel();
        let mut tools = ling_tools::Tools::new(std::env::temp_dir(), events).managed(true, None, control, None);
        tools.modules.computer_live = true;
        let request = async { tools.execute("computer_live", json!({}), CancellationToken::new()).await };
        let responder = async {
            let call = calls.recv().await.context("少了 Computer Live 调用")?;
            assert_eq!(call.name, "computer_live");
            assert!(call.args["task"].is_null());
            call.reply.send(Ok(json!({"started":true}))).ok().context("未接收结果")
        };
        let (result, ()) = tokio::try_join!(request, responder)?;
        assert_eq!(result["started"], true);
        Ok(())
    }

    #[test]
    fn verification_replies_stay() {
        assert!(needs_user("请用手机扫码登录"));
        assert!(!needs_user("已经打开百度了"));
    }
}
