use super::{
    invalid, options, segment_name, Active, Archive, Sealed, WriterLock, RESERVED_SLOTS,
    SEGMENT_BYTES, SLOT,
};
use pm_domain::event_stream::Reader;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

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
}
