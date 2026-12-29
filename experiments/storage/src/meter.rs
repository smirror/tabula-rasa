use serde_json::{Value, json};

unsafe extern "C" {
    #[cfg(feature = "selection")]
    fn selection_fault(kind: u32);
    #[cfg(feature = "selection")]
    fn selection_hits() -> u64;
    #[cfg(feature = "selection")]
    fn selection_short_writes() -> u64;
    fn selection_start();
    fn selection_stop(out: *mut u64);
}

#[cfg(feature = "selection")]
pub fn arm_fault(kind: u32) {
    // SAFETY: the recovery child calls this with a private scratch cwd.
    unsafe { selection_fault(kind) }
}

#[cfg(feature = "selection")]
pub fn fault_hits() -> u64 {
    // SAFETY: reads a process-local atomic counter.
    unsafe { selection_hits() }
}

#[cfg(feature = "selection")]
pub fn short_writes() -> u64 {
    // SAFETY: reads a process-local atomic counter.
    unsafe { selection_short_writes() }
}

pub fn reset() {
    // SAFETY: process-wide counters. One run per process at a time.
    unsafe { selection_start() }
}

pub fn snapshot() -> Value {
    let mut data = [[0u64; 3]; 4];
    // SAFETY: selection_stop writes exactly four triples of uint64_t.
    unsafe { selection_stop(data.as_mut_ptr().cast()) };
    let mut result = json!({});
    for (kind, [calls, ns, errors]) in ["fsync", "fullfsync", "barrier", "msync"]
        .into_iter()
        .zip(data)
    {
        result[kind] = json!({"calls":calls,"ns":ns,"errors":errors});
    }
    result
}
