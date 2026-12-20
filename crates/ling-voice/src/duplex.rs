//! macOS 收音：用系统的「语音处理」声卡模式（FaceTime、视频会议用的那个，带降噪）。
//! LING 不出声，喇叭这一路只填静音（这个模式要求两路都开）。
use anyhow::Result;
use std::sync::mpsc;

/// 16 kHz 单声道浮点，直接给识别用
pub const RATE: u32 = 16_000;

#[cfg(target_os = "macos")]
/// 麦克风这么久没送声音来就当声卡卡住了，关掉重开（实测出现过开着开着不再送声音）
const STALL: std::time::Duration = std::time::Duration::from_secs(3);

/// 打开麦克风；flags.stop 以后放开麦克风、线程退出。别的程序在用麦克风时先关掉声卡，经 notify 报 Mic
#[cfg(target_os = "macos")]
pub(crate) fn open(flags: std::sync::Arc<crate::Flags>, log: crate::Log, notify: crate::Notify) -> Result<mpsc::Receiver<Vec<f32>>> {
    use anyhow::{Context, anyhow};
    use std::{sync::{Arc, atomic::{AtomicU64, Ordering}}, time::Instant};
    let (tx, rx) = mpsc::channel();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
    // 上一次收到麦克风声音的时间（从 base 起算的毫秒）
    let base = Instant::now();
    let heard_at = Arc::new(AtomicU64::new(0));
    // 声卡单元不能跨线程传，单开一个线程一直拿着它
    std::thread::Builder::new().name("ling-mic".into()).spawn(move || {
        let start = |tx: mpsc::Sender<Vec<f32>>, heard_at: Arc<AtomicU64>| -> Result<vpio::Unit> {
            vpio::Unit::open(Box::new(move |samples: &[f32]| {
                heard_at.store(base.elapsed().as_millis() as u64, Ordering::Relaxed);
                let _ = tx.send(samples.to_vec());
            })).map_err(|e| anyhow!(e))
        };
        let unit = match start(tx.clone(), heard_at.clone()) {
            Ok(unit) => { let _ = ready_tx.send(Ok(())); unit }
            Err(err) => { let _ = ready_tx.send(Err(err)); return; }
        };
        heard_at.store(base.elapsed().as_millis() as u64, Ordering::Relaxed);
        // 重开声卡；收工了返回 None
        let reopen = |why: &str| loop {
            if flags.stop.load(Ordering::SeqCst) { return None; }
            match start(tx.clone(), heard_at.clone()) {
                Ok(u) => { heard_at.store(base.elapsed().as_millis() as u64, Ordering::Relaxed); log(why.into()); return Some(u); }
                Err(e) => { log(format!("声卡重新打开失败，5 秒后再试：{e}")); std::thread::sleep(std::time::Duration::from_secs(5)); }
            }
        };
        // 声卡单元拿着就在工作；None = 让出麦克风中
        let mut unit = Some(unit);
        let mut watch = crate::mic_share::Watch::new();
        // 每 0.25 秒看一次收工没有，每秒看一次麦克风
        let mut ticks = 0u32;
        while !flags.stop.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(250));
            ticks += 1;
            if ticks % 4 != 0 { continue; }
            // 别的程序在用麦克风：关掉声卡，放开后再打开
            let others = crate::mic_share::others();
            match watch.update(&others) {
                Some(true) => { unit = None; let who = others.join("、"); log(format!("{who} 在用麦克风，先停下不听")); notify(crate::Heard::Mic(Some(who))); continue; }
                Some(false) => { unit = reopen("麦克风没人用了，接着听"); notify(crate::Heard::Mic(None)); continue; }
                None if watch.paused() => continue,
                None => {}
            }
            let silent = base.elapsed().as_millis() as u64 - heard_at.load(Ordering::Relaxed);
            if silent < STALL.as_millis() as u64 { continue; }
            log(format!("麦克风 {:.0} 秒没有声音进来，重新打开声卡", silent as f64 / 1000.0));
            drop(unit.take());
            unit = reopen("声卡重新打开了");
        }
        drop(unit);
    })?;
    ready_rx.recv().context("麦克风线程意外退出")??;
    Ok(rx)
}

/// 直接调系统接口的语音处理声卡单元。
/// 不用 coreaudio-rs 的回调：它在收音回调里读声卡属性，别的软件一开麦克风系统会重配声卡，
/// 两边互相等锁，整条语音线程卡死，连关掉声卡都卡住（实测）。这里回调里只取声音不读属性。
#[cfg(target_os = "macos")]
mod vpio {
    use coreaudio::sys;
    use std::{ffi::c_void, ptr};

    type Heard = Box<dyn FnMut(&[f32]) + Send>;
    struct Input { unit: sys::AudioUnit, buffer: Vec<f32>, heard: Heard }

    pub struct Unit { unit: sys::AudioUnit, _input: Box<Input> }
    unsafe impl Send for Unit {}

    const GLOBAL: u32 = sys::kAudioUnitScope_Global;
    const IN: u32 = sys::kAudioUnitScope_Input;
    const OUT: u32 = sys::kAudioUnitScope_Output;
    /// 喇叭这一路是 0 号，麦克风这一路是 1 号
    const SPEAKER: u32 = 0;
    const MIC: u32 = 1;

    fn check(status: sys::OSStatus, what: &str) -> Result<(), String> {
        if status == 0 { Ok(()) } else { Err(format!("{what}（错误 {status}）")) }
    }
    unsafe fn set<T>(unit: sys::AudioUnit, id: u32, scope: u32, element: u32, value: &T, what: &str) -> Result<(), String> {
        check(unsafe { sys::AudioUnitSetProperty(unit, id, scope, element, value as *const T as *const c_void, std::mem::size_of::<T>() as u32) }, what)
    }

    extern "C" fn on_input(refcon: *mut c_void, flags: *mut sys::AudioUnitRenderActionFlags, time: *const sys::AudioTimeStamp, bus: u32, frames: u32, _data: *mut sys::AudioBufferList) -> sys::OSStatus {
        let input = unsafe { &mut *(refcon as *mut Input) };
        let n = frames as usize;
        if input.buffer.len() < n { input.buffer.resize(n, 0.0); }
        let mut list = sys::AudioBufferList { mNumberBuffers: 1, mBuffers: [sys::AudioBuffer { mNumberChannels: 1, mDataByteSize: (n * 4) as u32, mData: input.buffer.as_mut_ptr() as *mut c_void }] };
        let status = unsafe { sys::AudioUnitRender(input.unit, flags, time, bus, frames, &mut list) };
        if status == 0 { (input.heard)(&input.buffer[..n]); }
        status
    }

    /// 喇叭这一路：LING 不出声，一直填静音
    extern "C" fn on_output(_refcon: *mut c_void, _flags: *mut sys::AudioUnitRenderActionFlags, _time: *const sys::AudioTimeStamp, _bus: u32, _frames: u32, data: *mut sys::AudioBufferList) -> sys::OSStatus {
        let Some(list) = (unsafe { data.as_mut() }) else { return 0 };
        let buffers = unsafe { std::slice::from_raw_parts_mut(list.mBuffers.as_mut_ptr(), list.mNumberBuffers as usize) };
        for buffer in buffers {
            if buffer.mData.is_null() { continue; }
            unsafe { std::ptr::write_bytes(buffer.mData as *mut u8, 0, buffer.mDataByteSize as usize) };
        }
        0
    }

    impl Unit {
        pub fn open(heard: Heard) -> Result<Self, String> {
            unsafe {
                let desc = sys::AudioComponentDescription { componentType: sys::kAudioUnitType_Output, componentSubType: sys::kAudioUnitSubType_VoiceProcessingIO, componentManufacturer: sys::kAudioUnitManufacturer_Apple, componentFlags: 0, componentFlagsMask: 0 };
                let component = sys::AudioComponentFindNext(ptr::null_mut(), &desc);
                if component.is_null() { return Err("找不到系统的语音处理声卡".into()); }
                let mut unit: sys::AudioUnit = ptr::null_mut();
                check(sys::AudioComponentInstanceNew(component, &mut unit), "打不开系统的语音处理声卡")?;
                // 先放进 Unit：后面哪一步出错，Drop 都会把它释放
                let mut this = Unit { unit, _input: Box::new(Input { unit, buffer: vec![0.0; 4096], heard }) };
                set(unit, sys::kAudioOutputUnitProperty_EnableIO, IN, MIC, &1u32, "打不开麦克风输入")?;
                set(unit, sys::kAudioOutputUnitProperty_EnableIO, OUT, SPEAKER, &1u32, "打不开喇叭输出")?;
                // 默认会把电脑上其他声音（音乐、视频）压得很低，改成压得最少
                let ducking = sys::AUVoiceIOOtherAudioDuckingConfiguration { mEnableAdvancedDucking: 0, mDuckingLevel: sys::kAUVoiceIOOtherAudioDuckingLevelMin };
                let _ = set(unit, sys::kAUVoiceIOProperty_OtherAudioDuckingConfiguration, GLOBAL, SPEAKER, &ducking, "");
                // 两边都是 16 kHz 单声道浮点、非交错
                let format = sys::AudioStreamBasicDescription { mSampleRate: super::RATE as f64, mFormatID: sys::kAudioFormatLinearPCM,
                    mFormatFlags: sys::kAudioFormatFlagIsFloat | sys::kAudioFormatFlagIsPacked | sys::kAudioFormatFlagIsNonInterleaved,
                    mBytesPerPacket: 4, mFramesPerPacket: 1, mBytesPerFrame: 4, mChannelsPerFrame: 1, mBitsPerChannel: 32, mReserved: 0 };
                set(unit, sys::kAudioUnitProperty_StreamFormat, OUT, MIC, &format, "麦克风设不成 16 kHz 单声道")?;
                set(unit, sys::kAudioUnitProperty_StreamFormat, IN, SPEAKER, &format, "喇叭设不成 16 kHz 单声道")?;
                let speaker = sys::AURenderCallbackStruct { inputProc: Some(on_output), inputProcRefCon: ptr::null_mut() };
                set(unit, sys::kAudioUnitProperty_SetRenderCallback, IN, SPEAKER, &speaker, "喇叭回调设置失败")?;
                let mic = sys::AURenderCallbackStruct { inputProc: Some(on_input), inputProcRefCon: &mut *this._input as *mut Input as *mut c_void };
                set(unit, sys::kAudioOutputUnitProperty_SetInputCallback, GLOBAL, SPEAKER, &mic, "麦克风回调设置失败")?;
                check(sys::AudioUnitInitialize(unit), "语音处理声卡初始化失败（是不是没给麦克风权限？）")?;
                check(sys::AudioOutputUnitStart(unit), "语音处理声卡无法开始工作")?;
                this.unit = unit;
                Ok(this)
            }
        }
    }
    impl Drop for Unit {
        fn drop(&mut self) {
            unsafe {
                sys::AudioOutputUnitStop(self.unit);
                sys::AudioUnitUninitialize(self.unit);
                sys::AudioComponentInstanceDispose(self.unit);
            }
        }
    }
}
