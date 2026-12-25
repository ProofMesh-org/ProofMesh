//! Export an immutable snapshot into a fresh private directory. No live archive writer.
use pm_domain::event_stream::ReplayRange;
use pm_service::EventOutboxService;
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, BufWriter, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
};

pub async fn export(
    outbox: &EventOutboxService,
    range: ReplayRange,
    dir: &Path,
) -> io::Result<u64> {
    let failed = |_| io::Error::other("event snapshot unavailable or invalid");
    let mut replay = outbox.open_replay(range).await.map_err(failed)?;
    DirBuilder::new().mode(0o700).create(dir)?;
    let pending = dir.join("events.partial");
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&pending)?;
    let mut output = BufWriter::new(file);
    let (mut count, mut min, mut max) = (0, u64::MAX, 0);
    loop {
        let page = replay.next_page().await.map_err(failed)?;
        if page.is_empty() {
            break;
        }
        for (_, record) in page {
            let ms = record.fields()["source_ms"]
                .as_u64()
                .ok_or_else(|| io::Error::other("invalid event time"))?;
            min = min.min(ms);
            max = max.max(ms);
            writeln!(output, "{}", record.json_line())?;
            count += 1;
        }
    }
    replay.close().await.map_err(failed)?;
    output.flush()?;
    output.get_ref().sync_all()?;
    if count == 0 {
        min = 0;
    }
    let segment = dir.join(format!("segment-{:020}-{min}-{max}.jsonl", 1));
    fs::hard_link(&pending, segment)?;
    fs::remove_file(pending)?;
    File::open(dir)?.sync_all()?;
    Ok(count)
}
