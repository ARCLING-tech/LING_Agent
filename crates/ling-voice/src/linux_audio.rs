//! Linux 收音使用 PulseAudio 或 PipeWire 的 PulseAudio 兼容服务（parec）。
//! 跟 Mac、Windows 一样让麦克风：每秒问一次 pactl 谁在录音，别的程序连续 2 次在用就关掉 parec 先不听，
//! 连续 2 次没人用再打开。
use anyhow::{Context, Result};
use std::{io::Read, process::{Command, Stdio}, sync::{Arc, atomic::{AtomicBool, Ordering}, mpsc}, time::Duration};

/// parec 的客户端名，pactl 里看到这个名字的录音是 LING 自己
pub(crate) const CLIENT: &str = "LING";

/// 开一个 parec，读到的声音送进 tx；stop 置上（或 LING 收工）就关掉。等到第一块声音才返回
fn record(tx: mpsc::Sender<Vec<f32>>, flags: Arc<crate::Flags>, stop: Arc<AtomicBool>, log: crate::Log) -> Result<()> {
    let mut child = Command::new("parec")
        .args(["--raw", "--format=s16le", "--channels=1", "--latency-msec=40", &format!("--client-name={CLIENT}"), "--rate=16000"])
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null())
        .spawn()
        .context("启动 parec 失败，请安装 pulseaudio-utils")?;
    let mut source = child.stdout.take().context("无法打开 parec 输出")?;
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut pcm = [0; 1280];
        let first = source.read_exact(&mut pcm);
        if first.is_ok() && ready_tx.send(()).is_ok() {
            while !flags.stop.load(Ordering::SeqCst) && !stop.load(Ordering::SeqCst) {
                let samples = pcm.chunks_exact(2).map(|p| i16::from_le_bytes([p[0], p[1]]) as f32 / 32768.0).collect();
                if tx.send(samples).is_err() { break; }
                if let Err(e) = source.read_exact(&mut pcm) { log(format!("本机麦克风已停止：{e}")); break; }
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    });
    ready_rx.recv_timeout(Duration::from_secs(5)).context("parec 没有收到麦克风音频")?;
    Ok(())
}

pub(crate) fn input(flags: Arc<crate::Flags>, log: crate::Log, notify: crate::Notify) -> Result<mpsc::Receiver<Vec<f32>>> {
    let (tx, rx) = mpsc::channel();
    let mut stop = Arc::new(AtomicBool::new(false));
    record(tx.clone(), flags.clone(), stop.clone(), log.clone())?;
    std::thread::Builder::new().name("ling-mic-share".into()).spawn(move || {
        let mut watch = crate::mic_share::Watch::new();
        while !flags.stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_secs(1));
            let others = crate::mic_share::others();
            match watch.update(&others) {
                Some(true) => {
                    stop.store(true, Ordering::SeqCst);
                    let who = others.join("、");
                    log(format!("{who} 在用麦克风，先停下不听"));
                    notify(crate::Heard::Mic(Some(who)));
                }
                Some(false) => {
                    stop = Arc::new(AtomicBool::new(false));
                    match record(tx.clone(), flags.clone(), stop.clone(), log.clone()) {
                        Ok(()) => { log("麦克风没人用了，接着听".into()); notify(crate::Heard::Mic(None)); }
                        Err(e) => log(format!("麦克风重新打开失败：{e:#}")),
                    }
                }
                None => {}
            }
        }
        stop.store(true, Ordering::SeqCst);
    }).context("麦克风线程没起来")?;
    Ok(rx)
}
