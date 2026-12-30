use super::{full, invalid, options, segment_name, Active, Archive, Sealed, HOUR};
use pm_domain::event_stream::{Reader, Record};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

impl Archive {
    fn ensure_active(&mut self) -> io::Result<&mut Active> {
        if self.active.is_none() {
            let active = Active::new(&self.dir, self.next_seq, self.newest)?;
            self.faulted = true;
            self.directory.sync_all()?;
            self.active = Some(active);
            self.faulted = false;
        }
        Ok(self.active.as_mut().expect("active segment initialized"))
    }
    pub(super) fn active_bytes(&self) -> u64 {
        self.active.as_ref().map_or(0, |a| a.bytes)
    }
    pub(super) fn rotate(&mut self) -> io::Result<()> {
        let Some(first) = self.active.as_ref().and_then(|a| a.first) else {
            return Ok(());
        };
        let active = self.active.as_mut().expect("active present");
        let seq = active.seq;
        let next = seq
            .checked_add(1)
            .ok_or_else(|| invalid("sequence exhausted"))?;
        let newest = active.newest;
        let sealed_size = active.bytes;
        let path = self
            .dir
            .join(format!("segment-{seq:020}-{first}-{newest}.jsonl"));
        if path.try_exists()? {
            return Err(invalid("sealed segment already exists"));
        }
        active.file.sync_all()?;
        fs::rename(self.dir.join(segment_name(seq)), &path)?;
        self.faulted = true;
        self.directory.sync_all()?;
        self.sealed.push(Sealed {
            path,
            seq,
            newest,
            bytes: sealed_size,
        });
        self.sealed_bytes += sealed_size;
        self.active = None;
        self.next_seq = next;
        self.newest = newest;
        self.faulted = false;
        self.ensure_active()?;
        Ok(())
    }
    pub(super) fn store(&mut self, record: &Record, now: u64) -> io::Result<()> {
        if self.faulted {
            return Err(io::Error::other(
                "archive requires reopen after uncertain I/O",
            ));
        }
        let line = record.json_line();
        let bytes = (line.len() + 1) as u64;
        if self.sealed_bytes + self.active_bytes() + bytes > self.budget {
            return Err(full());
        }
        if self.active.as_ref().is_some_and(|a| {
            a.first.is_some_and(|first| first / HOUR < now / HOUR)
                || a.bytes + bytes > self.segment_size
        }) {
            self.rotate()?;
        }
        let active = self.ensure_active()?;
        let file = &mut active.file;
        let prior_bytes = active.bytes;
        if let Err(error) = file
            .write_all(line.as_bytes())
            .and_then(|()| file.write_all(b"\n"))
            .and_then(|()| file.sync_data())
        {
            // No later row may follow a partial write. A failed rollback forces recovery.
            if file
                .set_len(prior_bytes)
                .and_then(|()| file.sync_all())
                .and_then(|()| file.seek(SeekFrom::End(0)))
                .is_err()
            {
                self.faulted = true;
            }
            return Err(error);
        }
        let stored = record.fields()["stored_ms"]
            .as_u64()
            .ok_or_else(|| invalid("missing stored_ms"))?;
        active.first = Some(active.first.map_or(stored, |first| first.min(stored)));
        active.newest = active.newest.max(stored);
        active.bytes += bytes;
        let active_newest = active.newest;
        self.newest = self.newest.max(active_newest);
        if !self.warned && self.sealed_bytes + self.active_bytes() >= self.budget - self.budget / 10
        {
            eprintln!(
                "pm_archive capacity_warning used={} budget={}",
                self.sealed_bytes + self.active_bytes(),
                self.budget
            );
            self.warned = true;
        }
        Ok(())
    }
}

impl Active {
    pub(super) fn new(dir: &Path, seq: u64, newest: u64) -> io::Result<Self> {
        Ok(Self {
            file: options()
                .create_new(true)
                .open(dir.join(segment_name(seq)))?,
            seq,
            first: None,
            newest,
            bytes: 0,
        })
    }
    pub(super) fn recover(dir: &Path, seq: u64, mut newest: u64) -> io::Result<Self> {
        let mut file = options().open(dir.join(segment_name(seq)))?;
        let mut first = None;
        let mut bytes = 0;
        let mut line = Vec::new();
        let mut reader = BufReader::new(&file);
        loop {
            line.clear();
            let n = (&mut reader).take(65_538).read_until(b'\n', &mut line)?;
            if n == 0 {
                break;
            }
            if line.last() != Some(&b'\n') {
                if n >= 65_538 {
                    return Err(invalid("oversized archive row"));
                }
                // Quarantine by offset/length only. Untrusted tail text must not be copied.
                eprintln!("pm_archive incomplete_tail sequence={seq} offset={bytes} bytes={n}");
                file.set_len(bytes)?;
                file.sync_all()?;
                break;
            }
            let record = Reader::default()
                .read(&line[..n - 1], None)
                .ok_or_else(|| invalid("invalid complete archive row"))?;
            let stored = record.fields()["stored_ms"]
                .as_u64()
                .ok_or_else(|| invalid("missing archive timestamp"))?;
            first = Some(first.map_or(stored, |start: u64| start.min(stored)));
            newest = newest.max(stored);
            bytes += n as u64;
        }
        file.seek(SeekFrom::End(0))?;
        Ok(Self {
            file,
            seq,
            first,
            newest,
            bytes,
        })
    }
}
