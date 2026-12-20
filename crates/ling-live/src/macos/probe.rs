//! ProcessProbe：进程开始时间（proc_pidinfo 的 pbi_start_tvsec/usec），用来确认 pid 没被别的进程复用。

use freefall_client_core::privacy::ProcessProbe;

pub struct MacProbe;

/// 微秒级开始时间；进程不在返回 None
pub fn start_time_of(pid: u32) -> Option<u64> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: info 是足够大的 proc_bsdinfo，size 如实传入
    let got = unsafe {
        libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDTBSDINFO, 0, (&mut info as *mut libc::proc_bsdinfo).cast(), size)
    };
    (got == size).then(|| info.pbi_start_tvsec.saturating_mul(1_000_000).saturating_add(info.pbi_start_tvusec))
}

impl ProcessProbe for MacProbe {
    fn start_time(&self, pid: u32) -> Option<u64> { start_time_of(pid) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_process_has_a_start_time_and_a_dead_pid_does_not() {
        let me = std::process::id();
        let t = start_time_of(me).expect("自己的开始时间");
        assert!(t > 1_000_000_000_000_000, "{t}"); // 2001 年之后的微秒
        assert_eq!(MacProbe.start_time(me), Some(t), "两次读一致");
        assert_eq!(start_time_of(u32::MAX >> 1), None);
    }
}
