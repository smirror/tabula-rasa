use super::*;
use crate::{Change, File};

#[test]
fn push_deadline_before_and_after_admission() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let source = Repo::init(tmp.path().join("source"))?;
    let base = source.tip("work")?.head;
    let file = File::plain(vec![42]);
    let plan = source.confirm("work", vec![Change::Put("x".into(), file.clone())])?;
    let head = source
        .record(&plan, &[], "one", "one", |_| Ok(file.clone()))?
        .head;

    for admitted in [false, true] {
        let path = tmp.path().join(if admitted { "after" } else { "before" });
        let hub = Repo::init(&path)?;
        let tip = hub.tip("work")?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut client = Meter::new(TcpStream::connect(listener.local_addr()?)?)?;
        let mut server = Meter::new(listener.accept()?.0)?;

        // Gate the framed blob read or the final receipt write, without sleeps.
        let result = hub.receive_series(
            Delivery {
                sender: &source.actor,
                base: &base,
                head: &head,
                request: "push",
                max_blobs: None,
            },
            || source.describe_series(&base, &head),
            |id| {
                send(&mut server, id.as_bytes())?;
                assert_eq!(recv(&mut client, 64)?, id.as_bytes());
                send(&mut client, &source.get(BLOB, id)?)?;
                if !admitted {
                    server.deadline = Some(Instant::now());
                }
                recv(&mut server, MAX_BYTES)
            },
        );
        let error = if admitted {
            let report = result?;
            assert!(report.complete && !report.replay);
            send(&mut server, &[])?;
            server.deadline = Some(Instant::now());
            put(&mut server, &report).unwrap_err()
        } else {
            result.unwrap_err()
        };
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::TimedOut
        );
        drop(hub);

        let hub = Repo::open(&path)?;
        assert_eq!(hub.tip("work")?, tip);
        assert_eq!(hub.commit(&head).is_ok(), admitted);
        let retry = hub.sync_since(&source, &base, &head, "push", None)?;
        assert!(retry.complete);
        assert_eq!(retry.replay, admitted);
        assert_eq!(retry.blobs, usize::from(!admitted));
        assert_eq!(hub.tip("work")?, tip);
        hub.audit_full(&head)?;
    }
    Ok(())
}
