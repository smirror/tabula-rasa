use std::time::Instant;
use tabula_rasa::{Change, File, reference};

fn main() -> anyhow::Result<()> {
    let n = 4000;
    let base = reference::fixture(n);
    let edits = [0, 1].map(|i| Change::Put(format!("docs/{i:06}"), File::plain(vec![42])));
    let mut times = Vec::new();
    for _ in 0..31 {
        let start = Instant::now();
        let next = reference::apply(&base, &edits, None)?;
        times.push(start.elapsed().as_micros());
        assert_eq!(next.len(), n);
        std::hint::black_box(next);
    }
    times.sort();
    println!(
        "full-map n={n} k=2 trials=31 p50_us={} p95_us={}",
        times[15], times[29]
    );
    Ok(())
}
