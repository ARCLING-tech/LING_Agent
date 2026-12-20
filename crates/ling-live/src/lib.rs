//! 通过 FreeFall 操作桌面，并接收任务进度与结果。

pub mod shim;

// 手眼按平台选：Linux = freefall-linux，Windows = freefall-windows，macOS = LING 自己的 src/macos/（底层 Cua platform-macos），其余系统给清楚的中文错误
#[cfg_attr(not(windows), allow(dead_code))] mod typing;
#[cfg(target_os = "linux")] #[path = "hands_linux.rs"] mod platform;
#[cfg(windows)] #[path = "hands_windows.rs"] mod platform;
#[cfg(target_os = "macos")] #[path = "hands_macos.rs"] mod platform;
#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))] #[path = "hands_other.rs"] mod platform;

use std::{path::PathBuf, process::Stdio, time::{Duration, Instant}};

use anyhow::{Context, Result, bail};
use tokio::{io::{AsyncBufReadExt, BufReader}, sync::mpsc};
use tokio_util::sync::CancellationToken;

pub use shim::Log;
/// 双击 Esc 全部停下时 Out::Lost 带的话（LING 据此当强制退出，不总结）
pub const ESC_STOP: &str = "Esc 按了两下，全部停下";

/// FreeFall 怎么起：发布包里 ling 旁边的 python 文件夹（自带 Python，FreeFall 已装好，用 `python -m freefall`）优先；
/// 没有时用开发机上 integrations/freefall/安装.sh 装的；环境变量 LING_FREEFALL 指定 freefall 命令时用它
pub fn default_exe() -> PathBuf {
    if let Ok(p) = std::env::var("LING_FREEFALL") && !p.is_empty() { return p.into(); }
    if let Some(python) = bundled_python() { return python; }
    #[cfg(windows)] { ling_store::shared_tool("freefall").join("venv/Scripts/freefall.exe") }
    #[cfg(not(windows))] { ling_store::shared_tool("freefall").join("venv/bin/freefall") }
}

fn bundled_python() -> Option<PathBuf> {
    // 解开链接（~/.local/bin/ling → 包里的 ling）再找旁边的 python
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let dir = exe.parent()?.join("python");
    #[cfg(windows)] let python = dir.join("python.exe");
    #[cfg(not(windows))] let python = dir.join("bin/python3");
    python.is_file().then_some(python)
}

#[derive(Clone)]
pub struct Settings {
    /// `freefall` 命令
    pub exe: PathBuf,
    /// FreeFall 的数据目录（计时日志等），放在 LING 数据目录下
    pub data_dir: PathBuf,
    pub model: String,
    pub effort: String,
    /// 截图缩到多宽发给模型（FreeFall 说慢模型用 1280 好些）
    pub frame_width: u32,
}

/// 手交回来的东西
#[derive(Debug, Clone, PartialEq)]
pub enum Out {
    /// 决策端要对用户说的一句
    Say(String),
    /// 这件事里第一次真动电脑（点、打字、按键、滚动…）：这时才显示「正在操作电脑…」，只回话不算
    Acting,
    /// 这件事结束：Ok = 做完；Err = 没做成（原因）
    Done(Result<(), String>),
    /// 手断了（Esc 两下、连接断开）：这次 Computer Live 没法继续
    Lost(String),
}

enum Cmd { Task(String), Quit }

pub struct Session {
    cmd: std::sync::mpsc::Sender<Cmd>,
    pub out: mpsc::UnboundedReceiver<Out>,
    brain: tokio::process::Child,
    /// Computer Live 开着时不许桌面空闲黑屏（gnome-session-inhibit），收工时关掉
    awake: Option<tokio::process::Child>,
    stop: CancellationToken,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Session {
    /// 开本机模型地址、起决策端、连上手。任何一步不行就整个不开（已开的都关掉）
    pub async fn open(settings: Settings, client: ling_model::Client, log: Log) -> Result<Self> {
        anyhow::ensure!(settings.exe.is_file(), "运行主机上还没装 FreeFall（{} 不存在）", settings.exe.display());
        let stop = CancellationToken::new();
        let close_shim = stop.clone().drop_guard();
        let key = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
        let done: shim::DoneNote = Default::default();
        let shim_port = shim::serve(key.clone(), settings.model.clone(), settings.effort.clone(), client, log.clone(), done.clone(), stop.clone()).await?;
        let brain_port = { let l = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?; l.local_addr()?.port() };
        let owner = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
        std::fs::create_dir_all(&settings.data_dir).ok();
        let mut cmd = tokio::process::Command::new(&settings.exe);
        if Some(&settings.exe) == bundled_python().as_ref() {
            cmd.args(["-m", "freefall"]);
            // 包里的 Python 只用自己的库，不受用户电脑上 Python 环境变量影响
            cmd.env_remove("PYTHONPATH").env_remove("PYTHONHOME").env("PYTHONNOUSERSITE", "1");
        }
        cmd.env("HOME", ling_store::tool_home());
        // Windows 上 Python 的 Path.home() 看 USERPROFILE 不看 HOME
        #[cfg(windows)] cmd.env("USERPROFILE", ling_store::tool_home());
        // FreeFall 默认 Drive 10 步、120 秒：打开浏览器→搜索→播放→关掉 这种一整件事不够。
        // 用户在环境里自己设了就用用户的
        for (name, value) in [("FREEFALL_MAX_TURNS", "30"), ("FREEFALL_MAX_SECONDS", "300")] {
            if std::env::var_os(name).is_none() { cmd.env(name, value); }
        }
        cmd.args(["serve", "--port", &brain_port.to_string(), "--provider", &format!("openai-compatible:{}", settings.model), "--decider", "local", "--only-named-hosted"])
            .env("FREEFALL_OPENAI_COMPATIBLE_BASE_URL", format!("http://127.0.0.1:{shim_port}/v1"))
            .env("OPENAI_COMPATIBLE_API_KEY", &key)
            .env("FREEFALL_OWNER_TOKEN", &owner)
            .env("FREEFALL_DATA_DIR", &settings.data_dir)
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        let mut brain = cmd.spawn().with_context(|| format!("FreeFall 决策端起不来（{}）", settings.exe.display()))?;
        // 决策端说 brain listening 才算起好；它的其余输出照抄进 LING 日志
        let (ready_tx, mut ready_rx) = mpsc::unbounded_channel::<()>();
        for pipe in [brain.stdout.take().map(|p| Box::new(p) as Box<dyn tokio::io::AsyncRead + Unpin + Send>), brain.stderr.take().map(|p| Box::new(p) as _)].into_iter().flatten() {
            let (log, ready) = (log.clone(), ready_tx.clone());
            tokio::spawn(async move {
                let mut lines = BufReader::new(pipe).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if line.contains("brain listening") { let _ = ready.send(()); }
                    log(&format!("FreeFall 决策端：{}", line.chars().take(300).collect::<String>()));
                }
            });
        }
        drop(ready_tx);
        tokio::select! {
            r = ready_rx.recv() => if r.is_none() { stop.cancel(); bail!("FreeFall 决策端没起来就退出了（看日志里「FreeFall 决策端：」）"); },
            _ = tokio::time::sleep(Duration::from_secs(90)) => { stop.cancel(); bail!("FreeFall 决策端 90 秒没起好"); }
        }
        let awake = keep_screen_awake(&log).await;
        // 手在自己的线程里跑（FreeFall 客户端是阻塞的）
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let (out_tx, out) = mpsc::unbounded_channel();
        let (ok_tx, ok_rx) = tokio::sync::oneshot::channel();
        let url = format!("ws://127.0.0.1:{brain_port}/v1/session");
        let width = settings.frame_width;
        let hands_log = log.clone();
        // FreeFall 自己的控制口（~/.freefall/control-端口.sock）：用户补话时用它的 stop 停下正在做的那件
        let control = platform::control_file(brain_port);
        let thread = std::thread::Builder::new().name("ling-hands".into()).spawn(move || hands::run(&url, owner, width, control, done, cmd_rx, out_tx, ok_tx, hands_log))?;
        match tokio::time::timeout(Duration::from_secs(20), ok_rx).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(e))) => { stop.cancel(); bail!("FreeFall 的手接不上：{e}"); }
            _ => { stop.cancel(); bail!("FreeFall 的手 20 秒没接上"); }
        }
        let _ = close_shim.disarm();
        Ok(Self { cmd: cmd_tx, out, brain, awake, stop, thread: Some(thread) })
    }
    /// 用户说的一句：交给决策端去做（正在做上一件时也直接交过去，决策端自己接着排）
    pub fn task(&self, text: &str) { let _ = self.cmd.send(Cmd::Task(text.to_string())); }
    /// 收工：松开手上按着的键鼠，关连接、关决策端
    pub async fn close(mut self) {
        let _ = self.cmd.send(Cmd::Quit);
        // 先等手自己停（最多 3 秒）；不停就关决策端，连接一断手必停
        if let Some(t) = self.thread.take() {
            let join = tokio::task::spawn_blocking(move || t.join());
            tokio::pin!(join);
            if tokio::time::timeout(Duration::from_secs(3), &mut join).await.is_err() {
                let _ = self.brain.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(5), &mut join).await;
            }
        }
        let _ = self.brain.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.brain.wait()).await;
        if let Some(mut a) = self.awake.take() { let _ = a.start_kill(); let _ = a.wait().await; }
        self.stop.cancel();
    }
}

/// 桌面闲了 5 分钟 GNOME 会盖一层黑屏保，截出来全黑：先把屏保关掉，再挂一个「别空闲」直到收工。都是尽力而为
#[cfg(target_os = "linux")]
async fn keep_screen_awake(log: &Log) -> Option<tokio::process::Child> {
    let bus = std::env::var("DBUS_SESSION_BUS_ADDRESS").ok().filter(|b| !b.is_empty()).or_else(|| {
        use std::os::unix::fs::MetadataExt;
        let uid = std::fs::metadata(std::env::var_os("HOME")?).ok()?.uid();
        Some(format!("unix:path=/run/user/{uid}/bus"))
    })?;
    let off = tokio::process::Command::new("gdbus").env("DBUS_SESSION_BUS_ADDRESS", &bus)
        .args(["call", "--session", "--dest", "org.gnome.ScreenSaver", "--object-path", "/org/gnome/ScreenSaver", "--method", "org.gnome.ScreenSaver.SetActive", "false"])
        .stdout(Stdio::null()).stderr(Stdio::null()).status().await;
    if !off.is_ok_and(|s| s.success()) { log("Computer Live：关屏保没成（截图可能是黑的）"); }
    // 屏保关了还会留一层时钟遮罩，要有人动一下才退：鼠标原地挪一下
    if let Err(e) = tokio::task::spawn_blocking(nudge).await.unwrap_or_else(|e| Err(e.to_string())) { log(&format!("Computer Live：挪鼠标没成（{e}）")); }
    // 遮罩退掉、屏幕亮起来有个渐变，等它亮完再截第一张
    tokio::time::sleep(Duration::from_millis(1500)).await;
    match tokio::process::Command::new("gnome-session-inhibit").env("DBUS_SESSION_BUS_ADDRESS", &bus)
        .args(["--inhibit", "idle", "--reason", "LING 正在用电脑", "sleep", "86400"])
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true).spawn() {
        Ok(c) => Some(c),
        Err(e) => { log(&format!("Computer Live：挡不住桌面空闲黑屏（{e}）")); None }
    }
}

/// macOS：用 caffeinate 挡住显示器睡眠和空闲睡眠，直到收工（-t 是上限一天）。锁屏由用户自己的设置管。
#[cfg(target_os = "macos")]
async fn keep_screen_awake(log: &Log) -> Option<tokio::process::Child> {
    match tokio::process::Command::new("/usr/bin/caffeinate").args(["-d", "-i", "-t", "86400"])
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true).spawn() {
        Ok(c) => Some(c),
        Err(e) => { log(&format!("Computer Live：挡不住显示器睡眠（{e}）")); None }
    }
}

/// 其余系统：没有 GNOME 屏保这回事，不处理（Windows 上锁屏/睡眠由用户自己的电源设置管）
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
async fn keep_screen_awake(_log: &Log) -> Option<tokio::process::Child> { None }

impl Drop for Session {
    fn drop(&mut self) { let _ = self.cmd.send(Cmd::Quit); let _ = self.brain.start_kill(); self.stop.cancel(); }
}

/// 一件事最长做多久
const TASK_BUDGET: Duration = Duration::from_secs(600);

mod hands {
    use super::*;
    use freefall_client_core::{Client, ClientConfig, protocol::{BrainEvent, Mode}, safety::ConfirmPolicy, transport::WsTransport};

    pub(super) fn run(url: &str, owner: String, width: u32, control: PathBuf, done: shim::DoneNote, cmd: std::sync::mpsc::Receiver<Cmd>, out: mpsc::UnboundedSender<Out>, ok: tokio::sync::oneshot::Sender<Result<(), String>>, log: Log) {
        let client = (|| -> Result<Client<WsTransport>, String> {
            let hands = platform::connect(width)?;
            let mut cfg = ClientConfig::new(hands.client_name);
            cfg.mode = Mode::Drive;
            cfg.drive_consent = true;
            cfg.confirm = ConfirmPolicy::Approve;
            cfg.owner_token = Some(owner);
            let t = WsTransport::connect(url, Duration::from_secs(5))?;
            let mut c = Client::new(cfg, t, hands.backends);
            c.set_user_monitor(hands.monitor);
            if let Some(opener) = platform::opener() { c.set_opener(opener); }
            let created = c.start(Duration::from_secs(5))?;
            log(&format!("Computer Live 的手接上了：{}（模型 {}）", created.brain, created.provider.unwrap_or_default()));
            Ok(c)
        })();
        let mut c = match client { Ok(c) => { let _ = ok.send(Ok(())); c } Err(e) => { let _ = ok.send(Err(e)); return; } };
        loop {
            match cmd.recv_timeout(Duration::from_millis(200)) {
                Ok(Cmd::Task(text)) => match task(&mut c, &text, &control, &done, &cmd, &out, &log) {
                    Ok(Ended::Quit) => break,
                    Ok(Ended::Task) => {}
                    Err(why) => { let _ = out.send(Out::Lost(why)); break; }
                },
                Ok(Cmd::Quit) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    // 闲着也收一下决策端的消息，连接断了就报；也看用户按没按两下 Esc（没在做事时也能强制退出）
                    if let Err(why) = c.poll_user().and_then(|_| c.pump(Duration::from_millis(10))) { let _ = out.send(Out::Lost(why)); break; }
                    flush_log(&mut c, &log);
                }
            }
            if c.stopped() { let _ = out.send(Out::Lost(ESC_STOP.into())); break; }
        }
        let released = c.release_input();
        if !released.is_empty() { log(&format!("Computer Live 松开了：{}", released.join("、"))); }
    }

    fn flush_log(c: &mut Client<WsTransport>, log: &Log) { for line in c.log.drain(..) { log(&format!("Computer Live：{line}")); } }

    pub(super) enum Ended { Task, Quit }

    /// 用 FreeFall 自己的控制口停下正在做的那件（它的 MCP 也走这个）；各系统的口不同，见 platform
    /// 交出去这么久之内又说的话，当成同一句被切开了
    const SPLIT_WINDOW: Duration = Duration::from_secs(3);

    /// 新的一句：带上前面那句当背景，但说清楚不要重做
    fn followup(before: &str, now: &str) -> String {
        format!("用户接着说：「{now}」\n（前面那句「{before}」已经做过或做到一半停下了，别再重做它，看当前屏幕只按这句来。）")
    }

    fn stop_current(control: &std::path::Path) -> Result<(), String> { platform::stop_current(control) }

    /// 这条命令会不会动电脑：说话、收尾、记一笔、等一下、查界面都不算（动词表见 vendor/freefall/clients/core/src/lines.rs）
    pub(super) fn touches_screen(line: &str) -> bool {
        let line = line.trim_start();
        let end = line.find(|c: char| !(c.is_ascii_alphabetic() || c == '_')).unwrap_or(line.len());
        let verb = line[..end].to_ascii_lowercase();
        !verb.is_empty() && !["say", "done", "finish", "note", "task", "point", "inspect", "wait", "sleep"].contains(&verb.as_str())
    }

    /// 做一件事：先发一张最新的屏幕，再把话交给决策端，一直接决策端的命令直到它说这件事完了。
    /// 做的时候用户又说了话：决策端忙时不收新话，就停下这件再交新的。
    /// 刚交出去 3 秒内又说的，多半是一句被停顿切成两段（比如「搜一下这个」「猪脚」），合起来重做；
    /// 过了 3 秒的是新的一句：只交这句，并说明前面那句别再重做（比如「点击第一个」「你在干什么」
    /// 每次都和前面合起来重做，结果一路乱点，自己开了 B 站放视频）。
    /// 返回 Err 只表示手断了；事情本身做没做成用 Out::Done 交回去
    fn task(c: &mut Client<WsTransport>, text: &str, control: &std::path::Path, done: &shim::DoneNote, cmd: &std::sync::mpsc::Receiver<Cmd>, out: &mpsc::UnboundedSender<Out>, log: &Log) -> Result<Ended, String> {
        let mut start = Instant::now();
        let mut current = text.to_string();
        c.capture_once()?;
        c.send_text(&current)?;
        let mut said = c.said.len();
        let mut acting = false;
        let mut last_frame = Instant::now();
        // 停了上一件、等它报 stopped 后要接着交的话
        let mut restart: Option<(String, Instant)> = None;
        let mut quit = false;
        let result = loop {
            if start.elapsed() > TASK_BUDGET { break Err("做了 10 分钟还没做完，先停下".to_string()); }
            match cmd.try_recv() {
                Ok(Cmd::Task(more)) => {
                    let merged = match &restart {
                        Some((m, _)) => format!("{m} {more}"),
                        None if start.elapsed() < SPLIT_WINDOW => format!("{current} {more}"),
                        None => followup(&current, &more),
                    };
                    if restart.is_none() {
                        log(&format!("Computer Live：用户又说了「{more}」，停下这件，交新的：{merged}"));
                        if let Err(e) = stop_current(control) { log(&format!("Computer Live：停不下来（{e}），补的话等这件做完再说")); }
                    }
                    restart = Some((merged, Instant::now()));
                }
                Ok(Cmd::Quit) | Err(std::sync::mpsc::TryRecvError::Disconnected) => { quit = true; let _ = stop_current(control); break Err("Computer Live 收工了".into()); }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
            c.poll_user()?;
            if c.stopped() { return Err(ESC_STOP.into()); }
            let event = c.pump(Duration::from_millis(100))?;
            while said < c.said.len() { let _ = out.send(Out::Say(c.said[said].clone())); said += 1; }
            if !acting && let Some(BrainEvent::Commands(batch)) = &event && batch.cmds.iter().any(|w| touches_screen(&w.line)) {
                acting = true;
                let _ = out.send(Out::Acting);
            }
            flush_log(c, log);
            let ended = match &event {
                Some(BrainEvent::TaskUpdated(t)) => match t.state.as_str() { "done" => Some(Ok(())), "stopped" => Some(Err("决策端把这件事停了".to_string())), _ => None },
                Some(BrainEvent::Error(e)) if matches!(e.code.as_str(), "missing_key" | "dry_run_only") => Some(Err(e.message.clone())),
                _ => None,
            };
            // 等着重做：上一件一结束（或等了 5 秒还没报）就把合起来的话交过去
            if let Some((merged, since)) = &restart && (ended.is_some() || since.elapsed() > Duration::from_secs(5)) {
                current = merged.clone();
                restart = None;
                c.capture_once()?;
                c.send_text(&current)?;
                start = Instant::now();
                log(&format!("Computer Live 重做：{current}"));
                continue;
            }
            if let Some(r) = ended { break r; }
            if last_frame.elapsed() >= Duration::from_secs(1) { c.capture_once()?; last_frame = Instant::now(); }
        };
        while said < c.said.len() { let _ = out.send(Out::Say(c.said[said].clone())); said += 1; }
        // 决策端收尾那句 done "…" 是这件事的结果，最后说出来（不然交回去的只是最后一句进度）
        let note = done.lock().ok().and_then(|mut d| d.take());
        if result.is_ok() && let Some(note) = note { let _ = out.send(Out::Say(note)); }
        let fails: Vec<String> = c.results.iter().filter(|r| !r.ok).filter_map(|r| r.error.clone()).collect();
        if !fails.is_empty() { log(&format!("Computer Live：有 {} 步没成：{}", fails.len(), fails.join("；").chars().take(300).collect::<String>())); }
        c.results.clear();
        if quit { return Ok(Ended::Quit); }
        let _ = out.send(Out::Done(result));
        Ok(Ended::Task)
    }
}

#[cfg(target_os = "linux")]
fn nudge() -> Result<(), String> {
    use x11rb::{connection::Connection, protocol::{xproto::MOTION_NOTIFY_EVENT, xtest::ConnectionExt}, wrapper::ConnectionExt as _};
    let (conn, screen) = x11rb::connect(None).map_err(|e| e.to_string())?;
    let root = conn.setup().roots[screen].root;
    for dx in [1i16, -1] {
        // detail = 1：相对移动
        conn.xtest_fake_input(MOTION_NOTIFY_EVENT, 1, x11rb::CURRENT_TIME, root, dx, 0, 0).map_err(|e| e.to_string())?;
        conn.flush().map_err(|e| e.to_string())?;
        std::thread::sleep(Duration::from_millis(80));
    }
    // GNOME 手动开的屏保遮罩挪鼠标不退，再点一下左 Shift（evdev 键码 50，不会在任何程序里打出字）
    for kind in [x11rb::protocol::xproto::KEY_PRESS_EVENT, x11rb::protocol::xproto::KEY_RELEASE_EVENT] {
        conn.xtest_fake_input(kind, 50, x11rb::CURRENT_TIME, root, 0, 0, 0).map_err(|e| e.to_string())?;
        conn.flush().map_err(|e| e.to_string())?;
        std::thread::sleep(Duration::from_millis(40));
    }
    conn.sync().map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod acting_tests {
    #[test]
    fn only_real_actions_touch_screen() {
        use super::hands::touches_screen;
        for l in ["click 120 300", "type \"百度\"", "press cmd+t", "scroll down 3", "open Chrome", "double 1 2", "move 3 4"] { assert!(touches_screen(l), "{l}"); }
        for l in ["say \"在看网页\"", "done \"好了\"", "wait 1", "note 记一下", "inspect", ""] { assert!(!touches_screen(l), "{l}"); }
    }
}
