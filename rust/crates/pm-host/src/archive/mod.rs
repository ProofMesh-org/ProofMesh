//! Private, single-writer Unix archive. Only normalized F1 rows reach either file.
pub mod capacity;
mod open;
mod segments;

use pm_domain::event_stream::{Reader, Record};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::PathBuf;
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
