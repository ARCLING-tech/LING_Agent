//! 耳朵：人声检测（Silero）把一段段说话切出来，SenseVoice 转成文字。都在本机 CPU 上跑。
//! 说话中每半秒把已经听到的部分识别一次（边说边出字），停 0.6 秒算一句说完。
use crate::{Flags, Heard};
use anyhow::{Context, Result, bail};
use std::{path::Path, sync::{atomic::Ordering, mpsc}, time::{Duration, Instant}};

pub const SAMPLE_RATE: u32 = 16_000;
/// Silero 每次要 512 个采样（32 毫秒）
const WINDOW: usize = 512;
/// 说话开始前多留这么多声音，免得开头一个字被切掉
const PREROLL: usize = SAMPLE_RATE as usize * 3 / 10;
/// 停多久算一句说完：0.6 秒（切开的两段 3 秒内会被合起来重做）
pub const PAUSE: f32 = 0.6;
/// 说话中每多听到这么多声音，就把这句重新识别一次给胶囊显示
const PARTIAL_EVERY: usize = SAMPLE_RATE as usize / 2;
/// 音量最多每隔这么久报一次
const LEVEL_EVERY: Duration = Duration::from_millis(50);

/// 一段话识别出来的结果
pub struct Recognized { pub text: String, pub lang: String }

pub struct Ears { recognizer: sherpa_onnx::OfflineRecognizer, vad_config: sherpa_onnx::VadModelConfig }

/// 新建一个人声检测器。不用它的 reset()：实测 reset 以后再也检测不到人声
fn new_vad(config: &sherpa_onnx::VadModelConfig) -> Result<sherpa_onnx::VoiceActivityDetector> {
    sherpa_onnx::VoiceActivityDetector::create(config, 30.0).context("人声检测模型加载失败")
}

impl Ears {
    /// models 目录里要有 sense-voice/model.int8.onnx、sense-voice/tokens.txt、silero_vad.onnx
    pub fn load(models: &Path) -> Result<Self> {
        let path = |p: &str| -> Result<String> {
            let full = models.join(p);
            if !full.is_file() { bail!("缺少听写模型文件：{}", full.display()); }
            Ok(full.to_string_lossy().into_owned())
        };
        let mut config = sherpa_onnx::OfflineRecognizerConfig::default();
        config.model_config.sense_voice = sherpa_onnx::OfflineSenseVoiceModelConfig { model: Some(path("sense-voice/model.int8.onnx")?), language: Some("auto".into()), use_itn: true };
        config.model_config.tokens = Some(path("sense-voice/tokens.txt")?);
        config.model_config.num_threads = 2;
        let recognizer = sherpa_onnx::OfflineRecognizer::create(&config).context("SenseVoice 模型加载失败")?;
        let vad_config = sherpa_onnx::VadModelConfig {
            silero_vad: sherpa_onnx::SileroVadModelConfig { model: Some(path("silero_vad.onnx")?), threshold: 0.5, min_silence_duration: PAUSE, min_speech_duration: 0.25, window_size: WINDOW as i32, max_speech_duration: 20.0 },
            sample_rate: SAMPLE_RATE as i32, num_threads: 1, ..Default::default()
        };
        new_vad(&vad_config)?;
        Ok(Self { recognizer, vad_config })
    }

    /// 一段声音（16 kHz）转成文字
    pub fn recognize(&self, samples: &[f32]) -> Recognized {
        let stream = self.recognizer.create_stream();
        stream.accept_waveform(SAMPLE_RATE as i32, samples);
        self.recognizer.decode(&stream);
        stream.get_result().map(|r| Recognized { text: r.text.trim().to_string(), lang: r.lang }).unwrap_or(Recognized { text: String::new(), lang: String::new() })
    }

    /// 一直听，直到麦克风关掉（flags.stop）
    pub(crate) fn run(self, audio: mpsc::Receiver<Vec<f32>>, flags: &Flags, notify: &(dyn Fn(Heard) + Send + Sync), log: &(dyn Fn(String) + Send + Sync)) {
        let mut vad = match new_vad(&self.vad_config) { Ok(v) => v, Err(e) => { log(format!("{e:#}")); return; } };
        let mut pending: Vec<f32> = Vec::new();
        // 最近的声音（说话开始前留一点）和这一段说话的声音
        let mut recent: Vec<f32> = Vec::new();
        let mut live: Vec<f32> = Vec::new();
        let mut talking = false;
        // 上次边说边出字时这句有多长；上次报音量的时间和这段时间里的最大音量
        let mut partial_at = 0usize;
        let (mut level_at, mut peak) = (Instant::now(), 0f32);
        let mut was_muted = false;
        loop {
            let chunk = match audio.recv_timeout(Duration::from_millis(500)) {
                Ok(chunk) => chunk,
                Err(mpsc::RecvTimeoutError::Timeout) => { if flags.stop.load(Ordering::SeqCst) { break; } continue; }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            if flags.stop.load(Ordering::SeqCst) { break; }
            // 暂停听：正在说的这句作废，人声检测器换新的
            if flags.muted.load(Ordering::SeqCst) {
                if !was_muted {
                    was_muted = true;
                    if talking || !live.is_empty() { notify(Heard::Partial(String::new())); }
                    (talking, partial_at) = (false, 0);
                    live.clear(); recent.clear(); pending.clear();
                    match new_vad(&self.vad_config) { Ok(v) => vad = v, Err(e) => log(format!("人声检测器重建失败：{e}")) }
                    notify(Heard::Level(0.0));
                }
                continue;
            }
            was_muted = false;
            peak = chunk.iter().fold(peak, |m, s| m.max(s.abs()));
            if level_at.elapsed() >= LEVEL_EVERY { notify(Heard::Level(loudness(peak))); (level_at, peak) = (Instant::now(), 0.0); }
            pending.extend_from_slice(&chunk);
            let whole = pending.len() / WINDOW * WINDOW;
            for window in pending[..whole].chunks(WINDOW) {
                vad.accept_waveform(window);
                if vad.detected() {
                    if !talking { talking = true; live = recent.clone(); partial_at = 0; }
                    live.extend_from_slice(window);
                } else if talking { talking = false; }
                recent.extend_from_slice(window);
                if recent.len() > PREROLL { recent.drain(..recent.len() - PREROLL); }
            }
            pending.drain(..whole);
            // 边说边出字
            if talking && live.len() >= partial_at + PARTIAL_EVERY {
                partial_at = live.len();
                let heard = self.recognize(&live);
                if worth_hearing(&heard) { notify(Heard::Partial(heard.text)); }
            }
            while let Some(segment) = vad.front() {
                // 自己攒的这一段带着开头前 0.3 秒，比检测器切出的完整，第一个字不容易丢
                let samples = if live.len() >= segment.samples().len() { std::mem::take(&mut live) } else { segment.samples().to_vec() };
                vad.pop();
                (talking, partial_at) = (false, 0);
                live.clear();
                let seconds = samples.len() as f64 / SAMPLE_RATE as f64;
                let started = Instant::now();
                let heard = self.recognize(&samples);
                let took = started.elapsed().as_secs_f64();
                if worth_hearing(&heard) {
                    log(format!("听到：说了 {seconds:.1} 秒，识别用 {took:.2} 秒，「{}」", heard.text));
                    notify(Heard::Text(heard.text));
                } else {
                    log(format!("听到：说了 {seconds:.1} 秒，识别用 {took:.2} 秒，「{}」（杂音或语气词，不算）", heard.text));
                    notify(Heard::Partial(String::new()));
                }
            }
        }
        notify(Heard::Level(0.0));
    }
}

/// 最大音量换成 0～1 的显示高度：按分贝算，-50 dB 以下算 0，-10 dB 以上算 1
pub fn loudness(peak: f32) -> f32 {
    if peak <= 0.0 { return 0.0; }
    ((20.0 * peak.log10() + 50.0) / 40.0).clamp(0.0, 1.0)
}

/// 语气词：只说了这些不算一句指令
pub const FILLERS: [&str; 22] = ["嗯", "啊", "哦", "噢", "呃", "额", "唉", "哎", "欸", "诶", "嗯嗯", "啊啊", "yeah", "yes", "oh", "um", "uh", "hmm", "mm", "ah", "the", "i"];

/// 识别结果值不值得当成一句话：要有字；不是中文、英文、粤语的多半是杂音（日语、韩语之类）；纯语气词也不算
pub fn worth_hearing(heard: &Recognized) -> bool {
    let core: String = heard.text.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase();
    if core.is_empty() { return false; }
    let lang = heard.lang.trim_matches(|c| c == '<' || c == '|' || c == '>');
    if !matches!(lang, "" | "zh" | "en" | "yue") { return false; }
    !FILLERS.contains(&core.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fillers_and_languages() {
        let h = |t: &str, l: &str| Recognized { text: t.into(), lang: l.into() };
        assert!(!worth_hearing(&h("Yeah.", "<|en|>")));
        assert!(!worth_hearing(&h("嗯。", "<|zh|>")));
        assert!(!worth_hearing(&h("すみません", "<|ja|>")));
        assert!(worth_hearing(&h("往下翻一点", "<|zh|>")));
        assert!(worth_hearing(&h("等一下", "<|zh|>")));
    }
    #[test]
    fn loudness_scale() {
        assert_eq!(loudness(0.0), 0.0);
        assert_eq!(loudness(1.0), 1.0);
        assert!(loudness(0.001) < 0.05);
        assert!((loudness(0.05) - 0.6).abs() < 0.05);
    }
}
