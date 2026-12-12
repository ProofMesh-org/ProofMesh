//! Read-only capacity diagnostics for a stopped writer or a consistent local snapshot.
use super::{invalid, segment_name, RESERVED_SLOTS, SEGMENT_BYTES, SLOT};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

const MAX_ENTRIES: usize = 4096;
const RESERVE_BYTES: u64 = RESERVED_SLOTS * SLOT as u64;

/// Logical lengths include any incomplete active tail. Volume availability is
/// for an unprivileged writer and can also reflect unrelated filesystem use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapacityReport {
    pub budget_bytes: u64,
    pub sealed_segments: usize,
    pub sealed_bytes: u64,
    /// An empty active file and an absent one are distinct.
    pub active_bytes: Option<u64>,
    /// Zero if the archive has yet to publish its emergency reserve.
    pub reserve_bytes: u64,
    /// Sum of the observed segment and reserve lengths.
    pub used_bytes: u64,
    /// Room for ordinary records after setting aside the full emergency reserve.
    pub logical_headroom_bytes: u64,
    pub volume_total_bytes: u64,
    pub volume_available_bytes: u64,
    /// Smaller of logical headroom and available space after any pending reserve.
    pub headroom_bytes: u64,
    /// At least 90% of the ordinary segment budget is in use.
    pub budget_warning: bool,
    /// At most 10% of the volume's blocks are available to the writer.
    pub volume_warning: bool,
}

/// Inspect an existing private archive directory without opening any of its
/// files, acquiring the writer lock or running recovery. Pass the same total
/// budget as to [`super::Archive::open`] (normally [`super::DEFAULT_BUDGET`]).
///
/// Only the first directory level is inspected. More than 4,096 entries
/// (including unrelated names) or ambiguous archive metadata fail the scan.
/// This estimate assumes a stable directory under a trusted parent. Quotas,
/// filesystem overhead and concurrent writes can reduce actual headroom.
pub fn inspect(dir: &Path, budget_bytes: u64) -> io::Result<CapacityReport> {
    if budget_bytes <= RESERVE_BYTES + SEGMENT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "archive budget must exceed active segment and reserve",
        ));
    }
    // Strip trailing separators so O_NOFOLLOW applies to the directory itself.
    let dir = dir.components().as_path();
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)?;
    if directory.metadata()?.permissions().mode() & 0o077 != 0 {
        return Err(invalid("archive directory must be private (0700)"));
    }
    let usage = scan(dir, MAX_ENTRIES)?;
    let (total, available) = volume_bytes(&directory)?;
    usage.report(budget_bytes, total, available)
}

#[derive(Default)]
struct Usage {
    sealed: BTreeSet<u64>,
    sealed_bytes: u64,
    active: Option<(u64, u64)>,
    reserve_bytes: u64,
}

fn add_bytes(a: u64, b: u64) -> io::Result<u64> {
    a.checked_add(b)
        .ok_or_else(|| invalid("archive size overflow"))
}

impl Usage {
    fn report(self, budget_bytes: u64, total: u64, available: u64) -> io::Result<CapacityReport> {
        if total == 0 || available > total {
            return Err(invalid("invalid archive volume capacity"));
        }
        let active_bytes = self.active.map(|(_, len)| len);
        let segments = add_bytes(self.sealed_bytes, active_bytes.unwrap_or(0))?;
        let segment_budget = budget_bytes - RESERVE_BYTES;
        let logical_headroom_bytes = segment_budget.saturating_sub(segments);
        // The filesystem already accounts for a published reserve.
        let available_for_segments = available.saturating_sub(RESERVE_BYTES - self.reserve_bytes);
        Ok(CapacityReport {
            budget_bytes,
            sealed_segments: self.sealed.len(),
            sealed_bytes: self.sealed_bytes,
            active_bytes,
            reserve_bytes: self.reserve_bytes,
            used_bytes: add_bytes(segments, self.reserve_bytes)?,
            logical_headroom_bytes,
            volume_total_bytes: total,
            volume_available_bytes: available,
            headroom_bytes: logical_headroom_bytes.min(available_for_segments),
            budget_warning: segments >= segment_budget - segment_budget / 10,
            volume_warning: available <= total / 10,
        })
    }
}

fn sealed_sequence(suffix: &str) -> Option<u64> {
    let mut fields = suffix.strip_suffix(".jsonl")?.split('-');
    let sequence = fields.next()?.parse().ok()?;
    let first = fields.next()?.parse::<u64>().ok()?;
    let newest = fields.next()?.parse::<u64>().ok()?;
    (first <= newest && fields.next().is_none()).then_some(sequence)
}

fn scan(dir: &Path, limit: usize) -> io::Result<Usage> {
    let mut usage = Usage::default();
    for (index, entry) in fs::read_dir(dir)?.enumerate() {
        if index == limit {
            return Err(invalid("archive directory entry limit exceeded"));
        }
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name != "state.reserve" && !name.starts_with("segment-") {
            continue;
        }
        // DirEntry::metadata does not follow symlinks.
        let metadata = entry.metadata()?;
        if !metadata.is_file() {
            return Err(invalid("archive entry is not a regular file"));
        }
        let bytes = metadata.len();
        let Some(suffix) = name.strip_prefix("segment-") else {
            if bytes != RESERVE_BYTES {
                return Err(invalid("unexpected reserve size"));
            }
            usage.reserve_bytes = bytes;
            continue;
        };
        if let Some(s) = suffix.strip_suffix(".open") {
            let seq = s.parse().map_err(|_| invalid("invalid active sequence"))?;
            if name != segment_name(seq) || usage.active.replace((seq, bytes)).is_some() {
                return Err(invalid("ambiguous active segment"));
            }
        } else {
            let seq = sealed_sequence(suffix).ok_or_else(|| invalid("invalid sealed segment"))?;
            if !usage.sealed.insert(seq) {
                return Err(invalid("duplicate segment sequence"));
            }
            usage.sealed_bytes = add_bytes(usage.sealed_bytes, bytes)?;
        }
    }
    if let Some((seq, _)) = usage.active {
        if seq <= usage.sealed.last().copied().unwrap_or_default() {
            return Err(invalid("active sequence precedes sealed segment"));
        }
    }
    Ok(usage)
}

fn volume_bytes(directory: &File) -> io::Result<(u64, u64)> {
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the directory fd remains live and fstatvfs initializes stats on success.
    if unsafe { libc::fstatvfs(directory.as_raw_fd(), stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstatvfs succeeded.
    let stats = unsafe { stats.assume_init() };
    block_totals(&stats)
}

fn block_totals(stats: &libc::statvfs) -> io::Result<(u64, u64)> {
    let unit = if stats.f_frsize == 0 {
        stats.f_bsize
    } else {
        stats.f_frsize
    };
    let bytes = |blocks| {
        u64::try_from(u128::from(blocks) * u128::from(unit))
            .map_err(|_| invalid("archive volume size overflow"))
    };
    Ok((bytes(stats.f_blocks)?, bytes(stats.f_bavail)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::DEFAULT_BUDGET;
    use std::collections::BTreeMap;
    use std::os::unix::fs::{symlink, DirBuilderExt, MetadataExt};
    use std::path::PathBuf;

    // Keep the synthetic files with the ignored test artifacts. Never reuse a directory.
    fn fixture(label: &str) -> PathBuf {
        let dir = std::env::current_exe().unwrap().with_file_name(format!(
            "capacity-{label}-{}-{}",
            std::process::id(),
            crate::archive::now_ms().unwrap()
        ));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        dir
    }

    #[test]
    fn read_only_inspection_preserves_all_files_including_torn_tail() {
        let dir = fixture("snapshot");
        let sealed = b"synthetic sealed row\n";
        let tail = b"unfinished synthetic row";
        fs::write(dir.join("segment-00000000000000000001-0-1.jsonl"), sealed).unwrap();
        fs::write(dir.join("segment-00000000000000000002-2-2.jsonl"), sealed).unwrap();
        fs::write(dir.join(segment_name(3)), tail).unwrap();
        fs::write(dir.join("unrelated"), b"not archive data").unwrap();
        File::create_new(dir.join("state.reserve"))
            .unwrap()
            .set_len(RESERVE_BYTES)
            .unwrap();
        for entry in fs::read_dir(&dir).unwrap() {
            fs::set_permissions(entry.unwrap().path(), fs::Permissions::from_mode(0o400)).unwrap();
        }
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        let snapshot = || {
            // Exclude access time, which the filesystem may update on reads.
            let stamp = |md: fs::Metadata| {
                (
                    md.ino(),
                    md.mode(),
                    md.modified().unwrap(),
                    md.ctime(),
                    md.ctime_nsec(),
                )
            };
            let mut files = BTreeMap::new();
            for entry in fs::read_dir(&dir).unwrap() {
                let entry = entry.unwrap();
                files.insert(
                    entry.file_name(),
                    (
                        stamp(entry.metadata().unwrap()),
                        fs::read(entry.path()).unwrap(),
                    ),
                );
            }
            (stamp(fs::metadata(&dir).unwrap()), files)
        };
        let before = snapshot();
        let result = inspect(&dir, DEFAULT_BUDGET);
        let unchanged = before == snapshot();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(unchanged, "inspection modified the archive");
        let report = result.unwrap();
        assert_eq!(report.sealed_segments, 2);
        assert_eq!(report.sealed_bytes, 2 * sealed.len() as u64);
        assert_eq!(report.active_bytes, Some(tail.len() as u64));
        assert_eq!(report.reserve_bytes, RESERVE_BYTES);
        let used = RESERVE_BYTES + (2 * sealed.len() + tail.len()) as u64;
        assert_eq!(report.used_bytes, used);
        assert_eq!(report.logical_headroom_bytes, DEFAULT_BUDGET - used);
        assert!(report.volume_total_bytes >= report.volume_available_bytes);
        assert_eq!(
            report.headroom_bytes,
            (DEFAULT_BUDGET - used).min(report.volume_available_bytes)
        );
    }

    #[test]
    fn all_entries_count_toward_the_limit_without_descending() {
        let dir = fixture("bounded");
        let nested = dir.join("nested");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join(segment_name(1)), b"ignored").unwrap();
        fs::write(dir.join("writer.lock"), b"ignored").unwrap();
        assert!(scan(&dir, 1).is_err());
        assert!(scan(&dir, 2).unwrap().active.is_none());
        assert_eq!(inspect(&dir, DEFAULT_BUDGET).unwrap().used_bytes, 0);
        assert!(!dir.join("state.reserve").exists());
        assert!(!dir.join(segment_name(1)).exists());
    }

    #[test]
    fn requires_an_existing_private_directory_and_valid_budget() {
        let dir = fixture("input");
        let missing = dir.join("missing");
        assert_eq!(
            inspect(&missing, DEFAULT_BUDGET).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(!missing.exists());
        for budget in [0, RESERVE_BYTES + SEGMENT_BYTES] {
            assert_eq!(
                inspect(&dir, budget).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        let alias = dir.join("alias");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(dir.join("private"))
            .unwrap();
        symlink("private", &alias).unwrap();
        assert!(inspect(&alias, DEFAULT_BUDGET).is_err());
        assert!(inspect(&alias.join(""), DEFAULT_BUDGET).is_err());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(inspect(&dir, DEFAULT_BUDGET).is_err());
    }

    #[test]
    fn rejects_non_regular_archive_entries_without_following_links() {
        let dir = fixture("link");
        fs::write(dir.join("unrelated"), b"unrelated").unwrap();
        symlink("unrelated", dir.join(segment_name(1))).unwrap();
        assert!(inspect(&dir, DEFAULT_BUDGET).is_err());
        let dir = fixture("directory");
        fs::create_dir(dir.join("state.reserve")).unwrap();
        assert!(inspect(&dir, DEFAULT_BUDGET).is_err());
    }

    #[test]
    fn rejects_inconsistent_metadata_instead_of_reporting_partial_usage() {
        let sealed = "segment-00000000000000000002-1-2.jsonl";
        let first = segment_name(1);
        let second = segment_name(2);
        for (index, names) in [
            &["state.reserve"][..],
            &["segment-1.open"],
            &["segment-00000000000000000001-2-1.jsonl"],
            &["segment-malformed.jsonl"],
            &[&first, &second],
            &[sealed, &first],
            &[sealed, "segment-00000000000000000002-3-4.jsonl"],
        ]
        .iter()
        .enumerate()
        {
            let dir = fixture(&format!("invalid-{index}"));
            for name in *names {
                fs::write(dir.join(name), b"synthetic").unwrap();
            }
            assert_eq!(
                inspect(&dir, DEFAULT_BUDGET).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn available_blocks_exclude_privileged_space_and_use_fragment_units() {
        // SAFETY: the synthetic statvfs contains only integer fields and padding.
        let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
        stats.f_blocks = 100;
        stats.f_bfree = 30;
        stats.f_bavail = 10;
        stats.f_frsize = 1024;
        stats.f_bsize = 4096;
        assert_eq!(block_totals(&stats).unwrap(), (102_400, 10_240));
        stats.f_frsize = 0;
        assert_eq!(block_totals(&stats).unwrap(), (409_600, 40_960));
    }

    #[test]
    fn warning_boundaries_and_the_tighter_limit_match_the_writer() {
        // An odd budget exercises the writer's rounding at 90%.
        let data_budget = 20_000_001;
        let budget = RESERVE_BYTES + data_budget;
        let report = |used, available| {
            Usage {
                sealed_bytes: used,
                reserve_bytes: RESERVE_BYTES,
                ..Usage::default()
            }
            .report(budget, 40_000_000, available)
            .unwrap()
        };
        let below = report(18_000_000, 4_000_001);
        assert!(!below.budget_warning && !below.volume_warning);
        assert_eq!(below.headroom_bytes, 2_000_001);

        let at = report(18_000_001, 4_000_001);
        assert!(at.budget_warning && !at.volume_warning);
        assert_eq!(at.logical_headroom_bytes, 2_000_000);
        let tight = report(0, 4_000_000);
        assert!(!tight.budget_warning && tight.volume_warning);
        assert_eq!(tight.headroom_bytes, 4_000_000);
        assert_eq!(report(0, 0).headroom_bytes, 0);
        let over = report(data_budget + 1, 5_000_000);
        assert!(over.budget_warning);
        assert_eq!(over.logical_headroom_bytes, 0);
        assert_eq!(over.headroom_bytes, 0);
    }

    #[test]
    fn unpublished_reserve_is_still_set_aside() {
        let report = |available| {
            Usage::default()
                .report(DEFAULT_BUDGET, DEFAULT_BUDGET, available)
                .unwrap()
        };
        let empty = report(RESERVE_BYTES + 42);
        assert_eq!(empty.used_bytes, 0);
        assert_eq!(empty.active_bytes, None);
        assert_eq!(empty.reserve_bytes, 0);
        assert_eq!(empty.logical_headroom_bytes, DEFAULT_BUDGET - RESERVE_BYTES);
        assert_eq!(empty.headroom_bytes, 42);
        assert_eq!(report(RESERVE_BYTES - 1).headroom_bytes, 0);
    }

    #[test]
    fn impossible_sizes_cannot_wrap_into_free_space() {
        let overflow = Usage {
            sealed_bytes: u64::MAX,
            active: Some((2, 1)),
            ..Usage::default()
        };
        assert!(overflow.report(DEFAULT_BUDGET, 100, 100).is_err());
        assert!(Usage::default().report(DEFAULT_BUDGET, 0, 0).is_err());
        assert!(Usage::default().report(DEFAULT_BUDGET, 100, 101).is_err());
    }
}
