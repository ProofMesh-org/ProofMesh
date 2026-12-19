//! Private, single-writer Unix archive. Only normalized F1 rows reach either file.
pub mod capacity;
pub mod delivery;
pub mod replay;
use pm_domain::event_stream::{Reader, Record};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const DAY: u64 = 86_400_000;
const GRACE: u64 = 300_000;
const HOUR: u64 = 3_600_000;
const SLOT: usize = 2048;
const RESERVED_SLOTS: u64 = 1024;
const SEGMENT_BYTES: u64 = 16 << 20;
pub const DEFAULT_BUDGET: u64 = 4 << 30;

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}
fn full() -> io::Error {
    io::Error::from_raw_os_error(libc::ENOSPC)
}
fn no_space(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ENOSPC | libc::EDQUOT))
}
fn now_ms() -> io::Result<u64> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    u64::try_from(now.as_millis()).map_err(io::Error::other)
}
fn options() -> OpenOptions {
    let mut opts = OpenOptions::new();
    opts.read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW);
    opts
}
fn segment_name(seq: u64) -> String {
    format!("segment-{seq:020}.open")
}

#[derive(Debug, PartialEq)]
pub enum Receipt {
    Stored,
    Reserved,
    Dropped,
}

struct Sealed {
    path: PathBuf,
    seq: u64,
    newest: u64,
    bytes: u64,
}
struct Active {
    file: File,
    seq: u64,
    first: Option<u64>,
    newest: u64,
    bytes: u64,
}

struct WriterLock(File);

impl Drop for WriterLock {
    fn drop(&mut self) {
        // A child between fork and exec may still hold a duplicate file
        // description. Release the lock when the writer goes away.
        // SAFETY: the file owns a valid, successfully locked descriptor.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

pub struct Archive {
    dir: PathBuf,
    directory: File,
    _lock: WriterLock,
    active: Option<Active>,
    next_seq: u64,
    newest: u64,
    sealed: Vec<Sealed>,
    sealed_bytes: u64,
    budget: u64,
    segment_size: u64,
    reserve: File,
    slots: usize,
    pending: Vec<(usize, Record)>,
    drops: Option<(u64, u64, u64)>,
    warned: bool,
    // After an uncertain append or rotation only reopening may reconcile disk and memory.
    faulted: bool,
}

impl Archive {
    pub fn open(dir: &Path, budget: u64) -> io::Result<Self> {
        Self::open_with(dir, budget, SEGMENT_BYTES, RESERVED_SLOTS)
    }
    fn open_with(dir: &Path, budget: u64, segment_size: u64, slots: u64) -> io::Result<Self> {
        if budget <= slots * SLOT as u64 + segment_size {
            return Err(invalid(
                "archive budget must exceed active segment and reserve",
            ));
        }
        let dir = dir.components().as_path();
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(dir)?;
        let md = directory.metadata()?;
        if !md.is_dir() || md.permissions().mode() & 0o077 != 0 {
            return Err(invalid("archive directory must be private (0700)"));
        }
        let lock = options().create(true).open(dir.join("writer.lock"))?;
        // SAFETY: flock borrows a valid fd owned by lock.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let lock = WriterLock(lock);
        let mut sealed = Vec::new();
        let mut open_seq = None;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Some(suffix) = name.strip_prefix("segment-") else {
                continue;
            };
            if !entry.file_type()?.is_file() {
                return Err(invalid("archive segment is not a regular file"));
            }
            if let Some(s) = suffix.strip_suffix(".open") {
                let seq = s.parse::<u64>().map_err(io::Error::other)?;
                if name != segment_name(seq) || open_seq.replace(seq).is_some() {
                    return Err(invalid("ambiguous active segment"));
                }
            } else {
                let fields: Vec<u64> = suffix
                    .strip_suffix(".jsonl")
                    .ok_or_else(|| invalid("unexpected segment name"))?
                    .split('-')
                    .map(str::parse)
                    .collect::<Result<_, _>>()
                    .map_err(io::Error::other)?;
                let [seq, first, newest] = fields[..] else {
                    return Err(invalid("invalid sealed segment"));
                };
                if first > newest {
                    return Err(invalid("invalid segment time range"));
                }
                sealed.push(Sealed {
                    seq,
                    newest,
                    bytes: entry.metadata()?.len(),
                    path: entry.path(),
                });
            }
        }
        sealed.sort_by_key(|s| s.seq);
        if sealed.windows(2).any(|ss| ss[0].seq == ss[1].seq) {
            return Err(invalid("duplicate segment sequence"));
        }
        let (last, newest) = sealed.last().map(|s| (s.seq, s.newest)).unwrap_or_default();
        let active = match open_seq {
            Some(seq) if seq > last => Active::recover(dir, seq, newest)?,
            Some(_) => return Err(invalid("active sequence precedes sealed segment")),
            None => Active::new(
                dir,
                last.checked_add(1)
                    .ok_or_else(|| invalid("sequence exhausted"))?,
                newest,
            )?,
        };
        let reserve_path = dir.join("state.reserve");
        // Publish the reserve only after allocating real blocks and syncing every slot.
        if !reserve_path.try_exists()? {
            let tmp = dir.join("reserve.allocating");
            let mut file = options().create(true).truncate(true).open(&tmp)?;
            for _ in 0..slots {
                file.write_all(&[0; SLOT])?;
            }
            file.sync_all()?;
            fs::rename(tmp, &reserve_path)?;
        }
        let reserve = options().open(&reserve_path)?;
        if reserve.metadata()?.len() != slots * SLOT as u64 {
            return Err(invalid("unexpected reserve size"));
        }
        directory.sync_all()?;
        let mut pending = Vec::new();
        for slot in 0..slots as usize {
            let mut data = [0; SLOT];
            reserve.read_exact_at(&mut data, (slot * SLOT) as u64)?;
            match data[0] {
                0 => (),
                1 => {
                    let end = data[1..]
                        .iter()
                        .position(|b| *b == b'\n')
                        .ok_or_else(|| invalid("incomplete committed reserve slot"))?;
                    let record = Reader::default()
                        .read(&data[1..1 + end], None)
                        .ok_or_else(|| invalid("invalid committed reserve slot"))?;
                    pending.push((slot, record));
                }
                _ => return Err(invalid("invalid reserve commit marker")),
            }
        }
        pending.sort_by_key(|(slot, record)| {
            (record.fields()["stored_ms"].as_u64().unwrap_or(0), *slot)
        });
        let sealed_bytes = sealed.iter().map(|s| s.bytes).sum();
        let next_seq = active
            .seq
            .checked_add(1)
            .ok_or_else(|| invalid("sequence exhausted"))?;
        let newest = active.newest;
        Ok(Self {
            dir: dir.into(),
            directory,
            _lock: lock,
            active: Some(active),
            next_seq,
            newest,
            sealed,
            sealed_bytes,
            budget: budget - slots * SLOT as u64,
            segment_size,
            reserve,
            slots: slots as usize,
            pending,
            drops: None,
            warned: false,
            faulted: false,
        })
    }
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
    fn active_bytes(&self) -> u64 {
        self.active.as_ref().map_or(0, |a| a.bytes)
    }
    fn rotate(&mut self) -> io::Result<()> {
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
    fn store(&mut self, record: &Record, now: u64) -> io::Result<()> {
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
    /// Acknowledge only after syncing the local segment or the emergency state slot.
    pub fn append(&mut self, raw: &[u8]) -> io::Result<Receipt> {
        self.append_at(raw, now_ms()?)
    }

    fn append_at(&mut self, raw: &[u8], now: u64) -> io::Result<Receipt> {
        let record = Reader::default()
            .read(raw, Some(now))
            .ok_or_else(|| invalid("unsupported or malformed event"))?;
        let high_water = self
            .pending
            .iter()
            .filter_map(|(_, row)| row.fields()["stored_ms"].as_u64())
            .fold(self.newest, u64::max);
        let now = now.max(high_water);
        let record = record.with_stored_ms(now);
        match self.store(&record, now) {
            Ok(()) => Ok(Receipt::Stored),
            Err(e) if no_space(&e) && record.fields()["stream"] == "state" => {
                let slot = (0..self.slots)
                    .find(|n| !self.pending.iter().any(|(s, _)| s == n))
                    .ok_or_else(full)?;
                let line = record.json_line();
                if line.len() + 2 > SLOT {
                    return Err(invalid("state exceeds reserve slot"));
                }
                let pos = (slot * SLOT) as u64;
                let mut payload = line.into_bytes();
                payload.push(b'\n');
                self.reserve.write_all_at(&payload, pos + 1)?;
                self.reserve.sync_data()?;
                // Uncertain marker durability requires a rescan before reusing this slot.
                let previously_faulted = self.faulted;
                self.faulted = true;
                self.reserve.write_all_at(&[1], pos)?;
                self.reserve.sync_data()?;
                self.pending.push((slot, record));
                self.faulted = previously_faulted;
                eprintln!("pm_archive state_reserved slot={slot} stored_ms={now}");
                Ok(Receipt::Reserved)
            }
            Err(e) if no_space(&e) => {
                let (first, last, count) = self.drops.get_or_insert((now, now, 0));
                *last = now;
                *count = count.saturating_add(1);
                eprintln!("pm_archive dropped count={count} first_ms={first} last_ms={last}");
                Ok(Receipt::Dropped)
            }
            Err(e) => Err(e),
        }
    }
    /// Run at least once per minute while the producer is active.
    pub fn maintain(&mut self) -> io::Result<()> {
        self.maintain_at(now_ms()?)
    }

    fn maintain_at(&mut self, now: u64) -> io::Result<()> {
        if self.faulted {
            return Err(io::Error::other("archive requires reopen"));
        }
        // Volume pressure may precede the archive's logical quota (other files or reserved blocks).
        let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: the directory fd is live; fstatvfs initializes the structure on success.
        if unsafe { libc::fstatvfs(self.directory.as_raw_fd(), stats.as_mut_ptr()) } == 0 {
            let stats = unsafe { stats.assume_init() };
            if stats.f_bavail <= stats.f_blocks / 10 {
                eprintln!(
                    "pm_archive volume_capacity_warning available_blocks={} total_blocks={}",
                    stats.f_bavail, stats.f_blocks
                );
            }
        }
        let mut i = 0;
        while i < self.sealed.len() {
            let seg = &self.sealed[i];
            if now
                .checked_sub(seg.newest)
                .is_some_and(|age| age >= DAY + GRACE)
            {
                fs::remove_file(&seg.path)?;
                self.sealed_bytes -= seg.bytes;
                self.sealed.remove(i);
                self.directory.sync_all()?;
            } else {
                i += 1;
            }
        }
        if self
            .active
            .as_ref()
            .and_then(|a| a.first)
            .is_some_and(|t| now / HOUR > t / HOUR)
        {
            self.rotate()?;
        }
        while let Some((slot, record)) = self.pending.first().cloned() {
            let record_ms = record.fields()["stored_ms"].as_u64().unwrap_or(now);
            self.store(&record, record_ms)?;
            self.reserve.write_all_at(&[0], (slot * SLOT) as u64)?;
            self.reserve.sync_data()?;
            self.pending.remove(0);
        }
        if self
            .active
            .as_ref()
            .and_then(|a| a.first)
            .is_some_and(|t| now / HOUR > t / HOUR)
        {
            self.rotate()?;
        }
        if self.sealed_bytes + self.active_bytes() < self.budget - self.budget / 10 {
            self.warned = false;
            if let Some((first, last, count)) = self.drops.take() {
                eprintln!("pm_archive recovered dropped={count} first_ms={first} last_ms={last}");
            }
        }
        Ok(())
    }
}

impl Active {
    fn new(dir: &Path, seq: u64, newest: u64) -> io::Result<Self> {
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
    fn recover(dir: &Path, seq: u64, mut newest: u64) -> io::Result<Self> {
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

#[cfg(test)]
mod tests;
