#[cfg(target_os = "macos")]
#[repr(C)]
struct RusageInfoV4 {
    uuid: [u8; 16],
    counters: [u64; 40],
}

#[cfg(target_os = "macos")]
extern "C" {
    fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut RusageInfoV4) -> i32;
}

/// (instructions, cycles) retired so far by the specified process, all threads.
#[cfg(target_os = "macos")]
pub(super) fn host_counters(pid: u32) -> (u64, u64) {
    let mut info = RusageInfoV4 {
        uuid: [0; 16],
        counters: [0; 40],
    };
    // SAFETY: the kernel fills the buffer for flavour 4 (RUSAGE_INFO_V4).
    if unsafe { proc_pid_rusage(pid as i32, 4, &mut info) } != 0 {
        return (0, 0);
    }
    // Lifetime instructions and cycles are counters 30 and 31 in rusage_info_v4.
    (info.counters[29], info.counters[30])
}

// proc_pid_rusage is specific to macOS. The runner still reports its CPU time.
#[cfg(not(target_os = "macos"))]
pub(super) fn host_counters(_pid: u32) -> (u64, u64) {
    (0, 0)
}
