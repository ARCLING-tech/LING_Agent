//! Windows 收音（WASAPI）：默认麦克风，16 kHz 单声道 f32（系统自动换算）。LING 不出声，不开喇叭。
//! 不设成「通信」类别：那样系统会默认把别的声音压低 80%，Computer Live 操作视频、音乐时会听不清。
use anyhow::{Context, Result, anyhow};
use std::{collections::VecDeque, sync::{Arc, atomic::Ordering, mpsc}, time::Duration};
use wasapi::{DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat, initialize_mta};

pub const RATE: u32 = 16_000;
/// 每块送给识别的采样数（20 ms）
const CHUNK: usize = 320;

/// 收音结束的原因
enum Ended { Stopped, Yield(String) }

/// 收音：一直读到出错或收工，每凑够 CHUNK 个采样发一块
fn capture(tx: &mpsc::Sender<Vec<f32>>, flags: &crate::Flags, ready: &mut Option<mpsc::Sender<Result<()>>>, watch: &mut crate::mic_share::Watch) -> Result<Ended> {
    let enumerator = DeviceEnumerator::new().map_err(|e| anyhow!("打不开系统音频：{e}"))?;
    let device = enumerator.get_default_device(Direction::Capture).map_err(|e| anyhow!("找不到默认麦克风：{e}"))?;
    let mut client = device.get_iaudioclient().map_err(|e| anyhow!("打不开麦克风：{e}"))?;
    let fmt = WaveFormat::new(32, 32, SampleType::Float, RATE as usize, 1, None);
    let (_, min_time) = client.get_device_period().map_err(|e| anyhow!("读不到麦克风周期：{e}"))?;
    client.initialize_client(&fmt, Direction::Capture, StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: min_time }, None).map_err(|e| anyhow!("麦克风初始化失败（是不是没给麦克风权限？）：{e}"))?;
    let event = client.set_get_eventhandle().map_err(|e| anyhow!("麦克风事件设置失败：{e}"))?;
    let reader = client.get_audiocaptureclient().map_err(|e| anyhow!("麦克风读取器打不开：{e}"))?;
    client.start_stream().map_err(|e| anyhow!("麦克风无法开始工作：{e}"))?;
    if let Some(r) = ready.take() { let _ = r.send(Ok(())); }
    let mut bytes: VecDeque<u8> = VecDeque::new();
    let mut checked = std::time::Instant::now();
    loop {
        if flags.stop.load(Ordering::SeqCst) { let _ = client.stop_stream(); return Ok(Ended::Stopped); }
        if checked.elapsed() >= Duration::from_secs(1) {
            checked = std::time::Instant::now();
            let others = crate::mic_share::others();
            if watch.update(&others) == Some(true) { let _ = client.stop_stream(); return Ok(Ended::Yield(others.join("、"))); }
        }
        reader.read_from_device_to_deque(&mut bytes).map_err(|e| anyhow!("读麦克风失败：{e}"))?;
        while bytes.len() >= CHUNK * 4 {
            let chunk: Vec<f32> = (0..CHUNK).map(|_| { let b = [bytes.pop_front().unwrap(), bytes.pop_front().unwrap(), bytes.pop_front().unwrap(), bytes.pop_front().unwrap()]; f32::from_le_bytes(b) }).collect();
            if tx.send(chunk).is_err() { return Ok(Ended::Stopped); }
        }
        // 3 秒没有事件就当设备卡住，交给外层重开
        if event.wait_for_event(3000).is_err() { return Err(anyhow!("麦克风 3 秒没有声音进来")); }
    }
}

/// 打开麦克风，返回 16 kHz 单声道块；出错自动 5 秒后重开；flags.stop 以后放开麦克风
pub(crate) fn open(flags: Arc<crate::Flags>, log: crate::Log, notify: crate::Notify) -> Result<mpsc::Receiver<Vec<f32>>> {
    let (tx, rx) = mpsc::channel();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
    std::thread::Builder::new().name("ling-mic".into()).spawn(move || {
        // WASAPI 要求线程先进多线程套间
        let _ = initialize_mta().ok();
        let mut ready = Some(ready_tx);
        let mut watch = crate::mic_share::Watch::new();
        loop {
            match capture(&tx, &flags, &mut ready, &mut watch) {
                Ok(Ended::Stopped) => return,
                // 让出麦克风：每秒看一次，没人用了再开
                Ok(Ended::Yield(who)) => {
                    log(format!("{who} 在用麦克风，先停下不听"));
                    notify(crate::Heard::Mic(Some(who)));
                    loop {
                        if flags.stop.load(Ordering::SeqCst) { return; }
                        if watch.update(&crate::mic_share::others()) == Some(false) { break; }
                        std::thread::sleep(Duration::from_secs(1));
                    }
                    log("麦克风没人用了，接着听".into());
                    notify(crate::Heard::Mic(None));
                }
                Err(e) => {
                    // 第一次就失败：告诉 open 并退出；用过之后出错：重开
                    if let Some(r) = ready.take() { let _ = r.send(Err(e)); return; }
                    if flags.stop.load(Ordering::SeqCst) { return; }
                    log(format!("麦克风出错，5 秒后重开：{e}"));
                    std::thread::sleep(Duration::from_secs(5));
                }
            }
        }
    })?;
    ready_rx.recv_timeout(Duration::from_secs(10)).context("Windows 麦克风线程没有就绪")??;
    Ok(rx)
}
