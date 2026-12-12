use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub const HELP: &str = "pm-archive-inspect (--node LABEL=DIR | --file LABEL=JSONL)... [--from UTC] [--until UTC]\n  [--task-id ID] [--request-id ID] [--trace-id ID] [--job-id ID] [--node-id ID] [--submission-id ID] [--outbox-key ID] [--event-id HEX] [--expected-ids FILE]\n  [--format json|text] [--limit N] [--stage-stats] [--state-flaps] [--anomalies] [--fail-on-critical] [--waterfall-by request_id|job_id|node_id|task_id|submission_id|outbox_key] [--only-anomalies]\n--fail-on-critical enables anomaly checks. Exit 2 for critical findings, 3 for an unknown verdict on matching input.\nUTC: Unix milliseconds or YYYY-MM-DDTHH:MM:SS[.sss]Z, inclusive from / exclusive until.\nCorrelation IDs: raw ID or sha256:<archived digest>. --limit affects displayed rows only (default 100).";

pub struct Input {
    pub path: PathBuf,
    pub directory: bool,
}
pub struct Options {
    pub inputs: BTreeMap<String, Input>,
    pub filters: BTreeMap<&'static str, String>,
    pub from: u64,
    pub until: Option<u64>,
    pub expected: Option<PathBuf>,
    pub json: bool,
    pub limit: usize,
    pub stage_stats: bool,
    pub state_flaps: bool,
    pub anomalies: bool,
    pub fail_on_critical: bool,
    pub waterfall_by: Option<String>,
    pub only_anomalies: bool,
}
pub fn hex_id(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn leap(y: u64) -> bool {
    y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400))
}
fn utc(s: &str) -> Option<u64> {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        return s.parse().ok();
    }
    let value = s.strip_suffix('Z')?;
    if !value.is_ascii() || value.len() < 19 {
        return None;
    }
    let (date, frac) = value.split_at(19);
    let ms = match frac.strip_prefix('.') {
        Some(f) if (1..=3).contains(&f.len()) && f.bytes().all(|b| b.is_ascii_digit()) => {
            f.parse::<u64>().ok()? * 10u64.pow(3 - f.len() as u32)
        }
        None if frac.is_empty() => 0,
        _ => return None,
    };
    let bytes = date.as_bytes();
    if [bytes[4], bytes[7], bytes[10], bytes[13], bytes[16]] != *b"--T::" {
        return None;
    }
    let num = |v: &str| {
        v.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| v.parse::<u64>().ok())
            .flatten()
    };
    let y = num(&date[..4])?;
    let m = num(&date[5..7])?;
    let d = num(&date[8..10])?;
    let h = num(&date[11..13])?;
    let min = num(&date[14..16])?;
    let sec = num(&date[17..19])?;
    let months = [
        31,
        28 + u64::from(leap(y)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if y < 1970
        || !(1..=12).contains(&m)
        || d == 0
        || d > months[m as usize - 1]
        || h >= 24
        || min >= 60
        || sec >= 60
    {
        return None;
    }
    let before = |year: u64| {
        let n = year - 1;
        365 * n + n / 4 - n / 100 + n / 400
    };
    let days = before(y) - before(1970) + months[..m as usize - 1].iter().sum::<u64>() + d - 1;
    Some((((days * 24 + h) * 60 + min) * 60 + sec) * 1000 + ms)
}
impl Options {
    pub fn parse(mut args: impl Iterator<Item = String>) -> Result<Self, &'static str> {
        let mut opt = Self {
            inputs: BTreeMap::new(),
            filters: BTreeMap::new(),
            from: 0,
            until: None,
            expected: None,
            json: true,
            limit: 100,
            stage_stats: false,
            state_flaps: false,
            anomalies: false,
            fail_on_critical: false,
            waterfall_by: None,
            only_anomalies: false,
        };
        let mut flags = std::collections::BTreeSet::new();
        while let Some(flag) = args.next() {
            if !matches!(flag.as_str(), "--node" | "--file") && !flags.insert(flag.clone()) {
                return Err("duplicate option");
            }
            if flag == "--fail-on-critical" {
                opt.fail_on_critical = true;
                opt.anomalies = true;
                continue;
            }
            if flag == "--anomalies" {
                opt.anomalies = true;
                continue;
            }
            if flag == "--only-anomalies" {
                opt.only_anomalies = true;
                continue;
            }
            if flag == "--state-flaps" {
                opt.state_flaps = true;
                continue;
            }
            if flag == "--stage-stats" {
                opt.stage_stats = true;
                continue;
            }
            let v = args.next().ok_or("missing option value")?;
            match flag.as_str() {
                "--node" | "--file" => {
                    let (label, path) = v.split_once('=').ok_or("input requires LABEL=PATH")?;
                    if label.is_empty()
                        || label.len() > 40
                        || !label
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
                        || path.is_empty()
                    {
                        return Err("invalid node label or empty path");
                    }
                    if opt
                        .inputs
                        .insert(
                            label.into(),
                            Input {
                                path: path.into(),
                                directory: flag == "--node",
                            },
                        )
                        .is_some()
                    {
                        return Err("duplicate node label");
                    }
                }
                "--waterfall-by" => {
                    if !matches!(
                        v.as_str(),
                        "request_id"
                            | "job_id"
                            | "node_id"
                            | "task_id"
                            | "submission_id"
                            | "outbox_key"
                    ) {
                        return Err("unsupported waterfall key");
                    }
                    opt.waterfall_by = Some(v);
                }
                "--from" => opt.from = utc(&v).ok_or("invalid UTC start")?,
                "--until" => opt.until = Some(utc(&v).ok_or("invalid UTC end")?),
                "--limit" => {
                    opt.limit = v.parse().map_err(|_| "invalid row limit")?;
                    if opt.limit > 100_000 {
                        return Err("maximum displayed row limit is 100000");
                    }
                }
                "--format" => {
                    opt.json = match v.as_str() {
                        "text" => false,
                        "json" => true,
                        _ => return Err("format must be json or text"),
                    }
                }
                "--expected-ids" => opt.expected = Some(v.into()),
                "--event-id" => {
                    if !hex_id(&v) {
                        return Err("invalid event ID");
                    }
                    opt.filters.insert("event_id", v);
                }
                "--task-id" | "--trace-id" | "--request-id" | "--job-id" | "--node-id"
                | "--submission-id" | "--outbox-key" => {
                    let key = match flag.as_str() {
                        "--task-id" => "task_id",
                        "--trace-id" => "trace_id",
                        "--job-id" => "job_id",
                        "--node-id" => "node_id",
                        "--submission-id" => "submission_id",
                        "--outbox-key" => "outbox_key",
                        _ => "request_id",
                    };
                    let id = if let Some(hex) = v.strip_prefix("sha256:") {
                        if !hex_id(hex) {
                            return Err("invalid correlation digest");
                        }
                        hex.to_string()
                    } else {
                        if v.trim().is_empty() {
                            return Err("empty correlation ID");
                        }
                        format!("{:x}", Sha256::digest(v.as_bytes()))
                    };
                    opt.filters.insert(key, id);
                }
                _ => return Err("unknown option"),
            }
        }
        if opt.only_anomalies && opt.waterfall_by.is_none() {
            return Err("--only-anomalies requires --waterfall-by");
        }
        if opt.inputs.is_empty() || opt.until.is_some_and(|end| end <= opt.from) {
            return Err("provide input and a nonempty UTC interval");
        }
        Ok(opt)
    }
}
