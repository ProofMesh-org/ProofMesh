//! One-shot local inspection. Only numeric aggregates may cross the CLI boundary.
use pm_host::archive::capacity::inspect;
use std::error::Error;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::Path;

const USAGE: &str = "usage: pm-host --archive-capacity DIR BUDGET_BYTES";

pub(super) fn run(mut args: impl Iterator<Item = OsString>) -> Result<(), Box<dyn Error>> {
    let (Some(dir), Some(budget), None) = (args.next(), args.next(), args.next()) else {
        return Err(USAGE.into());
    };
    if dir.is_empty() {
        return Err(USAGE.into());
    }
    let budget = budget
        .to_str()
        .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or(USAGE)?;
    let report = inspect(Path::new(&dir), budget).map_err(|error| match error.kind() {
        io::ErrorKind::InvalidInput => USAGE,
        _ => "archive capacity inspection failed",
    })?;

    // An absent active segment and an empty one both have zero bytes.
    let counters = serde_json::json!({
        "budget_bytes": report.budget_bytes,
        "sealed_segments": report.sealed_segments,
        "sealed_bytes": report.sealed_bytes,
        "active_segments": u8::from(report.active_bytes.is_some()),
        "active_bytes": report.active_bytes.unwrap_or(0),
        "reserve_bytes": report.reserve_bytes,
        "used_bytes": report.used_bytes,
        "logical_headroom_bytes": report.logical_headroom_bytes,
        "volume_total_bytes": report.volume_total_bytes,
        "volume_available_bytes": report.volume_available_bytes,
        "headroom_bytes": report.headroom_bytes,
        "budget_warning": u8::from(report.budget_warning),
        "volume_warning": u8::from(report.volume_warning),
    });
    writeln!(io::stdout().lock(), "{counters}").map_err(|_| "archive capacity output failed")?;
    Ok(())
}
