//! 听写：LING 不再出声，只在 Computer Live 里听。
//! 开始 Computer Live 时 `listen` 打开麦克风，人声检测切句、SenseVoice 转文字；结束时丢掉返回的 `Listening` 就关麦克风。
//! 别的程序在用麦克风（开会、通话、录音）时先停下不听，放开后接着听。都在本机 CPU 上跑。
#[cfg(target_os = "linux")]
mod linux_audio;
#[cfg(windows)]
#[doc(hidden)] pub mod windows_audio;
#[cfg(target_os = "macos")]
#[doc(hidden)] pub mod duplex;
#[doc(hidden)] pub mod mic_share;
#[doc(hidden)] pub mod ears;

use anyhow::{Context, Result};
use std::{path::{Path, PathBuf}, sync::{Arc, atomic::{AtomicBool, Ordering}}};

/// 耳朵往外报的事
#[derive(Debug, Clone, PartialEq)]
pub enum Heard {
    /// 音量 0～1（大约每 50 毫秒一次；不听时报 0）
    Level(f32),
    /// 正在说的这句，到现在听出来的字（说话中大约每半秒更新；空字符串 = 这句作废，清掉）
    Partial(String),
    /// 一句说完了，最后的文字
    Text(String),
    /// 麦克风被别的程序占着（Some(谁在用)），或者放开了、接着听（None）
    Mic(Option<String>),
}

pub type Notify = Arc<dyn Fn(Heard) + Send + Sync>;
pub type Log = Arc<dyn Fn(String) + Send + Sync>;

/// 正在听。丢掉它就关麦克风
pub struct Listening { flags: Arc<Flags> }

/// 听写线程和收音线程共用的开关
#[derive(Default)]
pub(crate) struct Flags {
    /// 收工：收音线程放开麦克风退出
    pub stop: AtomicBool,
    /// 暂停听（胶囊上的麦克风按钮）：声音照收，直接丢掉
    pub muted: AtomicBool,
}

impl Listening {
    /// 暂停听 / 接着听
    pub fn mute(&self, on: bool) { self.flags.muted.store(on, Ordering::SeqCst); }
    pub fn muted(&self) -> bool { self.flags.muted.load(Ordering::SeqCst) }
}
impl Drop for Listening {
    fn drop(&mut self) { self.flags.stop.store(true, Ordering::SeqCst); }
}

/// 打开麦克风开始听。models 里要有 sense-voice/、silero_vad.onnx（`models_dir` 找）
pub fn listen(models: &Path, log: Log, notify: Notify) -> Result<Listening> {
    anyhow::ensure!(models.is_dir(), "找不到听写模型：发布包里的 models 文件夹要和 ling 放在一起；从源码运行的先执行 bash integrations/voice/下载模型.sh");
    let ears = ears::Ears::load(models)?;
    let flags = Arc::new(Flags::default());
    let audio = open_mic(flags.clone(), log.clone(), notify.clone())?;
    let thread_flags = flags.clone();
    std::thread::Builder::new().name("ling-ears".into()).spawn(move || ears.run(audio, &thread_flags, &*notify, &*log)).context("听写线程没起来")?;
    Ok(Listening { flags })
}

/// 打开本机麦克风：16 kHz 单声道浮点一块块送出来，flags.stop 以后放开麦克风
fn open_mic(flags: Arc<Flags>, log: Log, notify: Notify) -> Result<std::sync::mpsc::Receiver<Vec<f32>>> {
    #[cfg(target_os = "macos")]
    { duplex::open(flags, log, notify) }
    #[cfg(windows)]
    { windows_audio::open(flags, log, notify) }
    #[cfg(target_os = "linux")]
    { linux_audio::input(flags, log, notify) }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    { let _ = (flags, log, notify); anyhow::bail!("这个系统上 LING 还不能用麦克风") }
}

/// 听写模型在哪：配置里指定的 → 数据目录下的 models → 发布包里和 ling 放在一起的 models
pub fn models_dir(home: &Path, configured: &str) -> PathBuf {
    if !configured.is_empty() { return configured.into(); }
    let own = home.join("models");
    if own.is_dir() { return own; }
    // 先解开链接：从 ~/.local/bin/ling 这类链接启动时，也能找到发布包里的
    let bundled = std::env::current_exe().ok().and_then(|exe| exe.canonicalize().ok()).and_then(|exe| exe.parent().map(|dir| dir.join("models")));
    match bundled { Some(dir) if dir.is_dir() => dir, _ => own }
}
