//! 顶部胶囊：另起一个 `ling capsule` 进程画界面（界面要在自己的主线程上跑）。
//! 后台写给它（一行一个 JSON）：status（空 = 收起状态条）、heard（整句听到，清空输入框）、partial（边说边出的字）、
//! level（0～1 音量）、mic（null = 好了；文字 = 被占用或打不开）、reply + hold（回话；hold = 要用户处理，一直留着）。
//! 它写回来：先一行 {"ready":true}（窗口开好了），之后 {"text":"打的字"}、{"mute":true/false}（圆按钮暂停、接着听）。stdin 关了它就收起退出。
//! 5 秒内没说 ready 就当没开起来（比如 Linux 没装 python3-gi、没有桌面）：杀掉，改在聊天页显示，终端也不收。

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{io::{AsyncBufReadExt, AsyncWriteExt, BufReader}, process::{Child, Command}, sync::mpsc};

pub enum Typed { Text(String), Mute(bool) }

pub struct Capsule { lines: mpsc::UnboundedSender<String>, child: Child, writer: tokio::task::JoinHandle<()> }

pub async fn open(home: &Path) -> Result<(Capsule, mpsc::UnboundedReceiver<Typed>)> {
    let exe = std::env::current_exe().context("找不到 ling 自己")?;
    let mut command = Command::new(exe);
    command.arg("capsule").arg(home.join("capsule.json"))
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
    // Windows：ling 是控制台程序，不加这个会多弹一个黑框
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let mut child = command.spawn().context("胶囊起不来")?;
    let mut stdin = child.stdin.take().context("胶囊没有输入")?;
    let stdout = child.stdout.take().context("胶囊没有输出")?;
    let (lines, mut rx) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            if stdin.write_all(line.as_bytes()).await.is_err() || stdin.write_all(b"\n").await.is_err() || stdin.flush().await.is_err() { break; }
        }
    });
    let mut out = BufReader::new(stdout).lines();
    let ready = tokio::time::timeout(Duration::from_secs(5), async {
        while let Ok(Some(line)) = out.next_line().await {
            if serde_json::from_str::<Value>(&line).is_ok_and(|v| v["ready"] == true) { return true; }
        }
        false
    }).await;
    if !matches!(ready, Ok(true)) {
        let _ = child.kill().await;
        writer.abort();
        bail!("胶囊没开起来（{}）", if ready.is_err() { "5 秒没回话" } else { "进程退出了" });
    }
    let (typed_tx, typed) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok(Some(line)) = out.next_line().await {
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            let t = if let Some(t) = v["text"].as_str().map(str::trim).filter(|t| !t.is_empty()) { Typed::Text(t.to_owned()) }
                else if let Some(m) = v["mute"].as_bool() { Typed::Mute(m) } else { continue };
            if typed_tx.send(t).is_err() { break; }
        }
    });
    Ok((Capsule { lines, child, writer }, typed))
}

impl Capsule {
    /// 送一条；胶囊已经没了返回 false
    pub fn send(&mut self, value: &Value) -> bool {
        if matches!(self.child.try_wait(), Ok(Some(_))) { return false; }
        self.lines.send(value.to_string()).is_ok()
    }
    /// 收起：关掉它的输入，等它自己退（最多 2 秒）
    pub async fn close(mut self) {
        drop(self.lines);
        let _ = tokio::time::timeout(Duration::from_secs(1), &mut self.writer).await;
        if tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await.is_err() { let _ = self.child.kill().await; }
    }
}
