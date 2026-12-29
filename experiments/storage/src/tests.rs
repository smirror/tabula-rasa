use super::*;
use crate::log::Log;

#[test]
fn tiny_parallel_round_trip() -> Result<()> {
    for mode in MODES.into_iter().chain(["buffa", "lazy", "binary"]) {
        let row = cell(mode, 2, 2, 2, 0)?;
        assert_eq!(row["records"], 4);
        assert_eq!(row["verified"], true);
        assert!(row["bytes"].as_u64().unwrap() > 0);
    }
    Ok(())
}

#[test]
fn stale_or_reused_request_rejected_and_replay_is_read_only() -> Result<()> {
    let (first, tip) = prepare(0, 0, 1, None, |p| Ok(contents(0, 0, p)))?;
    let (second, _) = prepare(0, 1, 1, Some(&tip), |p| Ok(contents(0, 1, p)))?;
    let (stale, _) = prepare(0, 2, 1, Some(&tip), |_| Ok(vec![2]))?;
    let (reused, _) = prepare(0, 0, 1, None, |_| Ok(vec![3]))?;
    for mode in MODES.into_iter().chain(["buffa", "lazy", "binary"]) {
        let tmp = scratch()?;
        let dir = tmp.path();
        {
            let mut writer = store::workers(dir, mode, 1)?.remove(0);
            assert!(writer.write(&first)?);
            assert!(writer.write(&second)?);
        }
        let before = sizes(dir)?;
        {
            let mut writer = store::workers(dir, mode, 1)?.remove(0);
            assert!(writer.write(&stale).is_err());
            assert!(writer.write(&reused).is_err());
            assert!(!writer.write(&first)?);
            assert!(!writer.write(&second)?);
        }
        if mode == "log" {
            assert_eq!(sizes(dir)?, before);
        }
        audit(dir, mode, 1, 1, 2)?;
        tmp.close()?;
    }
    Ok(())
}

#[test]
fn log_discards_only_partial_tail_then_accepts_retry() -> Result<()> {
    for mode in ["log", "buffa", "lazy", "binary"] {
        check_tail(mode)?;
    }
    Ok(())
}

fn check_tail(mode: &str) -> Result<()> {
    let tmp = scratch()?;
    let path = tmp.path().join("shared");
    let (first, tip) = prepare(0, 0, 1, None, |p| Ok(contents(0, 0, p)))?;
    let (second, _) = prepare(0, 1, 1, Some(&tip), |p| Ok(contents(0, 1, p)))?;
    let mut log = Log::open(&path, mode, None)?;
    assert!(log.write(&first)?);
    let boundary = fs::metadata(&path)?.len() as usize;
    assert!(log.write(&second)?);
    drop(log);
    let mut full = fs::read(&path)?;
    let frame = full.len() - boundary;
    for cut in [1, 7, 8, 39, 40, frame / 2, frame - 1] {
        fs::write(&path, &full[..boundary + cut])?;
        audit(tmp.path(), mode, 1, 1, 1)?;
        assert_eq!(fs::metadata(&path)?.len(), boundary as u64);
        let mut reopened = Log::open(&path, mode, None)?;
        assert!(!reopened.write(&first)?);
        assert!(reopened.write(&second)?);
        drop(reopened);
        assert!(fs::read(&path)? == full);
    }
    *full.last_mut().unwrap() ^= 1;
    fs::write(&path, &full)?;
    assert!(Log::open(&path, mode, None).is_err());
    assert!(fs::read(&path)? == full);
    tmp.close()?;
    Ok(())
}
