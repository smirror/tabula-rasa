use serde_json::{Value, json};

unsafe extern "C" {
    fn selection_start();
    fn selection_stop(out: *mut u64);
}

pub fn reset() {
    // SAFETY: process-wide atomic counters only. One run per process at a time.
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
