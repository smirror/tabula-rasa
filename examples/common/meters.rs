#[cfg(target_os = "macos")]
pub fn cpu_ns() -> Option<u64> {
    unsafe extern "C" {
        fn clock_gettime_nsec_np(clock: u32) -> u64;
    }
    // Darwin CLOCK_THREAD_CPUTIME_ID, no pointer arguments.
    Some(unsafe { clock_gettime_nsec_np(16) })
}
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
pub fn cpu_ns() -> Option<u64> {
    unsafe extern "C" {
        fn clock_gettime(clock: i32, ts: *mut [i64; 2]) -> i32;
    }
    let mut ts = [0; 2];
    // Linux CLOCK_THREAD_CPUTIME_ID; timespec is two longs on LP64.
    (unsafe { clock_gettime(3, &mut ts) } == 0).then(|| (ts[0] * 1_000_000_000 + ts[1]) as u64)
}
#[cfg(not(any(
    target_os = "macos",
    all(target_os = "linux", target_pointer_width = "64")
)))]
pub fn cpu_ns() -> Option<u64> {
    None
}
