//! 让麦克风：别的程序在用麦克风（开会、语音通话、录音）时，LING 先停下不听也不说，放开后接着听。
//! 每秒看一次：连续 2 次看到别人在用才停，连续 2 次没人用才接着听，免得一闪而过的程序来回折腾。

/// 停／开的判断
pub struct Watch { busy: u8, free: u8, paused: bool }
impl Default for Watch { fn default() -> Self { Self::new() } }
impl Watch {
    pub fn new() -> Self { Self { busy: 0, free: 0, paused: false } }
    pub fn paused(&self) -> bool { self.paused }
    /// 喂这一次看到的「别的程序」；返回 Some(true) = 现在该停，Some(false) = 现在该接着听
    pub fn update(&mut self, others: &[String]) -> Option<bool> {
        if others.is_empty() { self.busy = 0; self.free = self.free.saturating_add(1); } else { self.free = 0; self.busy = self.busy.saturating_add(1); }
        if !self.paused && self.busy >= 2 { self.paused = true; return Some(true); }
        if self.paused && self.free >= 2 { self.paused = false; return Some(false); }
        None
    }
}

/// 除 LING 自己以外，正在用麦克风的程序（名字）。查不了就当没人用
#[cfg(target_os = "macos")]
pub fn others() -> Vec<String> {
    use coreaudio::sys::{AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize, AudioObjectID, AudioObjectPropertyAddress, kAudioHardwarePropertyProcessObjectList, kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject, kAudioProcessPropertyBundleID, kAudioProcessPropertyIsRunningInput, kAudioProcessPropertyPID};
    let address = |selector| AudioObjectPropertyAddress { mSelector: selector, mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain };
    fn read<T: Default>(object: AudioObjectID, address: &AudioObjectPropertyAddress) -> Option<T> {
        let mut value = T::default();
        let mut size = std::mem::size_of::<T>() as u32;
        let status = unsafe { AudioObjectGetPropertyData(object, address, 0, std::ptr::null(), &mut size, &mut value as *mut T as *mut _) };
        (status == 0).then_some(value)
    }
    let list = address(kAudioHardwarePropertyProcessObjectList);
    let mut size = 0u32;
    // 进程对象是 macOS 14 起才有的；老系统查不到就不让麦克风
    if unsafe { AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &list, 0, std::ptr::null(), &mut size) } != 0 { return Vec::new(); }
    let mut ids = vec![0 as AudioObjectID; size as usize / std::mem::size_of::<AudioObjectID>()];
    if unsafe { AudioObjectGetPropertyData(kAudioObjectSystemObject, &list, 0, std::ptr::null(), &mut size, ids.as_mut_ptr() as *mut _) } != 0 { return Vec::new(); }
    ids.truncate(size as usize / std::mem::size_of::<AudioObjectID>());
    let me = std::process::id() as i32;
    ids.into_iter().filter_map(|id| {
        let input: u32 = read(id, &address(kAudioProcessPropertyIsRunningInput))?;
        let pid: i32 = read(id, &address(kAudioProcessPropertyPID))?;
        if input == 0 || pid == me { return None; }
        // 系统设置「声音」页的输入音量条也算开着麦克风，不算别人在用
        let bundle: usize = read(id, &address(kAudioProcessPropertyBundleID)).unwrap_or(0);
        if bundle_id(bundle).is_some_and(|b| SYSTEM_APPS.contains(&b.as_str())) { return None; }
        let name = name(pid);
        // 系统自己的语音后台（Siri、听写）会跟着 LING 一起开麦，不算别人在用
        (!SYSTEM.contains(&name.as_str())).then_some(name)
    }).collect()
}
#[cfg(target_os = "macos")]
const SYSTEM: [&str; 4] = ["corespeechd", "coreaudiod", "assistantd", "localspeechrecognition"];
#[cfg(target_os = "macos")]
const SYSTEM_APPS: [&str; 1] = ["com.apple.Sound-Settings.extension"];
/// 读出系统给的应用标识（CFString），读完放掉
#[cfg(target_os = "macos")]
fn bundle_id(cf: usize) -> Option<String> {
    unsafe extern "C" {
        fn CFStringGetCString(s: usize, buf: *mut std::ffi::c_char, size: isize, encoding: u32) -> u8;
        fn CFRelease(cf: usize);
    }
    if cf == 0 { return None; }
    let mut buf = [0 as std::ffi::c_char; 256];
    let ok = unsafe { CFStringGetCString(cf, buf.as_mut_ptr(), buf.len() as isize, 0x0800_0100) } != 0;
    unsafe { CFRelease(cf) };
    ok.then(|| unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }.to_string_lossy().into_owned())
}
#[cfg(target_os = "macos")]
fn name(pid: i32) -> String {
    let mut buf = [0u8; 256];
    let n = unsafe { libc::proc_name(pid, buf.as_mut_ptr() as *mut _, buf.len() as u32) };
    if n > 0 { String::from_utf8_lossy(&buf[..n as usize]).into_owned() } else { format!("进程 {pid}") }
}

/// Windows：所有麦克风上「正在收音」的会话里，不是 LING 自己的
#[cfg(windows)]
pub fn others() -> Vec<String> {
    use wasapi::{DeviceEnumerator, Direction, SessionState};
    let me = std::process::id();
    let Ok(enumerator) = DeviceEnumerator::new() else { return Vec::new() };
    let Ok(devices) = enumerator.get_device_collection(Direction::Capture) else { return Vec::new() };
    let mut found = Vec::new();
    for device in &devices {
        let Ok(device) = device else { continue };
        let Ok(manager) = device.get_iaudiosessionmanager() else { continue };
        let Ok(sessions) = manager.get_audiosessionenumerator() else { continue };
        for session in &sessions {
            let Ok(session) = session else { continue };
            if !matches!(session.get_state(), Ok(SessionState::Active)) { continue; }
            let Ok(pid) = session.get_process_id() else { continue };
            // 0 是系统声音会话
            if pid == me || pid == 0 { continue; }
            let name = session.get_display_name().ok().filter(|n| !n.is_empty()).unwrap_or_else(|| format!("进程 {pid}"));
            if !found.contains(&name) { found.push(name); }
        }
    }
    found
}

/// Linux：问 PulseAudio / PipeWire（pactl）谁在录音。没装 pactl 就当没人用
#[cfg(target_os = "linux")]
pub fn others() -> Vec<String> {
    let Ok(out) = std::process::Command::new("pactl").args(["list", "source-outputs"]).env("LC_ALL", "C")
        .stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).output() else { return Vec::new() };
    if !out.status.success() { return Vec::new(); }
    pactl_recorders(&String::from_utf8_lossy(&out.stdout), std::process::id())
}

/// 从 `pactl list source-outputs` 里挑出别的程序的名字：去掉自己（含 LING 开的 parec）、音量面板的电平条（只看音量，不算在录）
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn pactl_recorders(text: &str, me: u32) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for block in text.split("Source Output #").skip(1) {
        let prop = |key: &str| block.lines().find_map(|l| {
            let (k, v) = l.trim().split_once(" = ")?;
            (k == key).then(|| v.trim().trim_matches('"').to_string())
        });
        if prop("application.process.id").and_then(|p| p.parse::<u32>().ok()) == Some(me) { continue; }
        // LING 自己开的 parec（客户端名 LING，进程号是 parec 的）
        if prop("application.name").as_deref() == Some("LING") { continue; }
        if prop("media.name").is_some_and(|m| m.contains("Peak detect")) { continue; }
        if prop("application.id").is_some_and(|a| ["org.PulseAudio.pavucontrol", "org.gnome.Settings", "org.gnome.ControlCenter"].contains(&a.as_str())) { continue; }
        let name = prop("application.name").or_else(|| prop("application.process.binary")).unwrap_or_else(|| "别的程序".into());
        if !found.contains(&name) { found.push(name); }
    }
    found
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
pub fn others() -> Vec<String> { Vec::new() }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pactl_lists_other_recorders() {
        let text = "Source Output #12\n\tDriver: PipeWire\n\tProperties:\n\t\tmedia.name = \"ALSA Capture\"\n\t\tapplication.name = \"ling\"\n\t\tapplication.process.id = \"100\"\n\nSource Output #15\n\tProperties:\n\t\tapplication.name = \"LING\"\n\t\tapplication.process.id = \"101\"\n\nSource Output #13\n\tProperties:\n\t\tmedia.name = \"Peak detect\"\n\t\tapplication.id = \"org.PulseAudio.pavucontrol\"\n\t\tapplication.process.id = \"200\"\n\nSource Output #14\n\tProperties:\n\t\tmedia.name = \"WebRTC\"\n\t\tapplication.name = \"Firefox\"\n\t\tapplication.process.id = \"300\"\n";
        assert_eq!(pactl_recorders(text, 100), vec!["Firefox".to_string()]);
        assert!(pactl_recorders("", 1).is_empty());
    }
    #[test]
    fn pauses_and_resumes_after_two_checks() {
        let mut w = Watch::new();
        let busy = vec!["zoom.us".to_string()];
        assert_eq!(w.update(&busy), None);
        assert_eq!(w.update(&[]), None);
        assert_eq!(w.update(&busy), None);
        assert_eq!(w.update(&busy), Some(true));
        assert_eq!(w.update(&busy), None);
        assert_eq!(w.update(&[]), None);
        assert_eq!(w.update(&[]), Some(false));
        assert!(!w.paused());
    }
}
