use super::anomalies::Anomalies;
use super::flaps::StateFlaps;
use super::options::{hex_id, Input, Options};
use super::stage_stats::StageStats;
use super::waterfalls::Waterfalls;
use pm_domain::event_stream::Reader;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;

const MAX: usize = 65536;
const SLOT: usize = 2048;
const SAMPLE: usize = 100;

#[derive(Default, Serialize)]
pub struct Coverage {
    pub valid: u64,
    pub matched: u64,
    files: u64,
    segments: Vec<(u64, u64)>,
    gaps: Vec<(u64, u64)>,
    source_clock_matches: u64,
}
#[derive(Serialize, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Location {
    node: String,
    segment: Option<u64>,
    kind: &'static str,
    offset: u64,
}
#[derive(Default, Serialize)]
pub struct Findings {
    io_errors: u64,
    bad_rows: u64,
    torn_tails: u64,
    unsupported: u64,
    segment_errors: u64,
    pub duplicates: u64,
    samples: Vec<Value>,
}
impl Findings {
    pub fn unreadable_input(&mut self, node: &str) {
        self.note("io", node, "input", None, 0);
    }
    fn note(&mut self, kind: &str, node: &str, source: &str, seq: Option<u64>, offset: u64) {
        match kind {
            "io" => self.io_errors += 1,
            "torn_tail" => self.torn_tails += 1,
            "unsupported" => self.unsupported += 1,
            "segment_error" => self.segment_errors += 1,
            _ => self.bad_rows += 1,
        }
        if self.samples.len() < SAMPLE {
            self.samples.push(
                json!({"kind":kind,"node":node,"source":source,"segment":seq,"offset":offset}),
            );
        }
    }
}
pub struct Scan<'a> {
    pub options: &'a Options,
    pub nodes: BTreeMap<String, Coverage>,
    pub findings: Findings,
    pub seen: BTreeSet<String>,
    rows: BTreeMap<(u64, Location), Value>,
    duplicates: Vec<Value>,
    stage_stats: Option<StageStats>,
    flaps: Option<StateFlaps>,
    waterfalls: Option<Waterfalls>,
    anomalies: Option<Anomalies>,
}
impl<'a> Scan<'a> {
    pub fn new(options: &'a Options) -> Self {
        Self {
            options,
            nodes: BTreeMap::new(),
            findings: Findings::default(),
            seen: BTreeSet::new(),
            rows: BTreeMap::new(),
            duplicates: Vec::new(),
            stage_stats: options.stage_stats.then(StageStats::default),
            anomalies: options.anomalies.then(Anomalies::default),
            flaps: options.state_flaps.then(StateFlaps::default),
            waterfalls: options
                .waterfall_by
                .as_ref()
                .map(|key| Waterfalls::new(key.clone())),
        }
    }
    fn accept(&mut self, loc: Location, buf: &[u8]) {
        let mut reader = Reader::default();
        let Some(record) = reader.read(buf, None) else {
            self.findings.note(
                if reader.unsupported > 0 {
                    "unsupported"
                } else {
                    "bad_row"
                },
                &loc.node,
                loc.kind,
                loc.segment,
                loc.offset,
            );
            return;
        };
        let v = record.fields();
        let coverage = self.nodes.get_mut(&loc.node).unwrap();
        coverage.valid += 1;
        let stored = v["stored_ms"].as_u64();
        let t = stored.unwrap_or_else(|| v["source_ms"].as_u64().unwrap());
        if t < self.options.from
            || self.options.until.is_some_and(|end| t >= end)
            || self
                .options
                .filters
                .iter()
                .any(|(k, w)| v[k].as_str() != Some(w.as_str()))
        {
            return;
        }
        if self.stage_stats.is_some()
            || self.flaps.is_some()
            || self.waterfalls.is_some()
            || self.anomalies.is_some()
        {
            let source: Value = serde_json::from_slice(buf).expect("Reader accepted this JSON");
            if let Some(anomalies) = &mut self.anomalies {
                anomalies.observe(&source, v);
            }
            if let Some(waterfalls) = &mut self.waterfalls {
                waterfalls.observe(&source, v);
            }
            if let Some(stats) = &mut self.stage_stats {
                stats.observe(&source, v);
            }
            if let Some(flaps) = &mut self.flaps {
                flaps.observe(&source, v);
            }
        }
        coverage.matched += 1;
        coverage.source_clock_matches += u64::from(stored.is_none());
        let id = v["event_id"].as_str().unwrap();
        if !self.seen.insert(id.to_owned()) {
            self.findings.duplicates += 1;
            if self.duplicates.len() < SAMPLE {
                self.duplicates.push(json!({"event_id":id,"location":loc}));
            }
        }
        if self.options.limit == 0 {
            return;
        }
        let key = (t, loc.clone());
        if self.rows.len() >= self.options.limit
            && self
                .rows
                .last_key_value()
                .is_some_and(|(last, _)| key >= *last)
        {
            return;
        }
        self.rows.insert(key,json!({"location":loc,"time_basis":if stored.is_some(){"stored_ms"}else{"source_ms"},"event":v}));
        if self.rows.len() > self.options.limit {
            self.rows.pop_last();
        }
    }
    fn file(
        &mut self,
        node: &str,
        path: &Path,
        kind: &'static str,
        seq: Option<u64>,
    ) -> io::Result<()> {
        let file = open_regular(path)?;
        let len = file.metadata()?.len();
        self.nodes.get_mut(node).unwrap().files += 1;
        let mut input = BufReader::new(file.take(len));
        let mut offset = 0;
        if kind == "reserve" {
            let mut slot = [0; SLOT];
            while offset < len {
                if len - offset < SLOT as u64 {
                    self.findings.note("torn_tail", node, kind, seq, offset);
                    break;
                }
                input.read_exact(&mut slot)?;
                match slot[0] {
                    0 => (),
                    1 => match slot[1..].iter().position(|b| *b == b'\n') {
                        Some(end) => self.accept(
                            Location {
                                node: node.into(),
                                kind,
                                segment: seq,
                                offset,
                            },
                            &slot[1..1 + end],
                        ),
                        None => self.findings.note("bad_row", node, kind, seq, offset),
                    },
                    _ => self.findings.note("bad_row", node, kind, seq, offset),
                }
                offset += SLOT as u64;
            }
        } else {
            let mut line = Vec::new();
            while offset < len {
                line.clear();
                let n = (&mut input)
                    .take((MAX + 2) as u64)
                    .read_until(b'\n', &mut line)?;
                if n == 0 {
                    return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
                }
                let start = offset;
                offset += n as u64;
                if n > MAX + 1 {
                    if line.last() != Some(&b'\n') {
                        offset += input.skip_until(b'\n')? as u64;
                    }
                    self.findings.note("bad_row", node, kind, seq, start);
                } else if line.last() != Some(&b'\n') {
                    self.findings.note("torn_tail", node, kind, seq, start);
                } else {
                    self.accept(
                        Location {
                            node: node.into(),
                            segment: seq,
                            kind,
                            offset: start,
                        },
                        &line[..n - 1],
                    );
                }
            }
        }
        Ok(())
    }
    pub fn input(&mut self, node: &str, input: &Input) -> io::Result<()> {
        self.nodes.insert(node.into(), Coverage::default());
        if !input.directory {
            return self.file(node, &input.path, "file", None);
        }
        if !fs::symlink_metadata(&input.path)?.is_dir() {
            return Err(io::Error::from(io::ErrorKind::NotADirectory));
        }
        let mut files = Vec::new();
        let mut sequences = BTreeSet::new();
        let mut active_count = 0;
        for e in fs::read_dir(&input.path)? {
            let entry = e?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == "state.reserve" {
                files.push((None, "reserve", entry.path()));
                continue;
            }
            if let Some(rest) = name.strip_prefix("segment-") {
                let Some((seq, kind)) = segment(rest) else {
                    self.findings
                        .note("segment_error", node, "directory", None, 0);
                    continue;
                };
                if !sequences.insert(seq) {
                    self.findings
                        .note("segment_error", node, kind, Some(seq), 0);
                }
                if kind == "active" {
                    active_count += 1;
                    if active_count > 1 {
                        self.findings
                            .note("segment_error", node, kind, Some(seq), 0);
                    }
                }
                files.push((Some(seq), kind, entry.path()));
            }
        }
        if files.is_empty() {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        let cov = self.nodes.get_mut(node).unwrap();
        for seq in sequences {
            if let Some((_, end)) = cov.segments.last_mut() {
                if end.checked_add(1) == Some(seq) {
                    *end = seq;
                    continue;
                }
                cov.gaps.push((*end + 1, seq - 1));
            }
            cov.segments.push((seq, seq));
        }
        files.sort();
        for (seq, kind, path) in files {
            if self.file(node, &path, kind, seq).is_err() {
                self.findings.note("io", node, kind, seq, 0);
            }
        }
        Ok(())
    }
    pub fn report(self, expected: &BTreeSet<String>) -> (u8, Value) {
        let missing_count = expected.difference(&self.seen).count();
        let missing: Vec<_> = expected.difference(&self.seen).take(SAMPLE).collect();
        let mut status = if self.findings.io_errors > 0 {
            4
        } else if missing_count > 0
            || self.findings.bad_rows
                + self.findings.unsupported
                + self.findings.torn_tails
                + self.findings.segment_errors
                > 0
            || self.nodes.values().any(|v| !v.gaps.is_empty())
        {
            3
        } else if self.seen.is_empty() {
            1
        } else {
            0
        };
        let mut result = json!({"schema":"pm.archive.inspection.v1","exit_code":status,"from_ms":self.options.from,"until_ms":self.options.until,"nodes":self.nodes,"findings":self.findings,"duplicate_samples":self.duplicates,"unique_matching_ids":self.seen.len(),"matched_rows":self.nodes.values().map(|c|c.matched).sum::<u64>(),"expected_ids":expected.len(),"missing_ids":missing_count,"missing_id_sample":missing,"rows":self.rows.into_values().collect::<Vec<_>>()});
        if let Some(stats) = self.stage_stats {
            let (stages, samples) = stats.finish();
            result["stage_stats"] = stages;
            result["stage_stats_input"] = samples;
        }
        if let Some(flaps) = self.flaps {
            let (findings, coverage) = flaps.finish();
            result["state_flaps"] = findings;
            result["state_flaps_input"] = coverage;
        }
        if let Some(anomalies) = self.anomalies {
            let report = anomalies.finish(!matches!(status, 3 | 4));
            // Preserve missing-input, integrity and I/O statuses even if a
            // readable subset already contains positive evidence.
            if self.options.fail_on_critical && status == 0 {
                status = match report["has_critical"].as_bool() {
                    Some(false) => 0,
                    Some(true) => 2,
                    None => 3,
                };
                result["exit_code"] = json!(status);
            }
            result["anomalies"] = report;
        }
        if let Some(waterfalls) = self.waterfalls {
            let (groups, input) = waterfalls.finish(self.options.only_anomalies);
            result["waterfalls"] = groups;
            result["waterfalls_input"] = input;
        }
        (status, result)
    }
}
fn open_regular(path: &Path) -> io::Result<File> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    File::open(path)
}
fn segment(name: &str) -> Option<(u64, &'static str)> {
    let (number, kind) = if let Some(n) = name.strip_suffix(".open") {
        (n, "active")
    } else {
        let mut f = name.strip_suffix(".jsonl")?.split('-');
        let n = f.next()?;
        let start = f.next()?.parse::<u64>().ok()?;
        let last = f.next()?.parse::<u64>().ok()?;
        if start > last || f.next().is_some() {
            return None;
        }
        (n, "sealed")
    };
    if number.len() != 20 || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((number.parse().ok()?, kind))
}
pub fn expected(path: &Path) -> io::Result<BTreeSet<String>> {
    let mut input = BufReader::new(open_regular(path)?);
    let mut result = BTreeSet::new();
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if (&mut input).take(67).read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        let id = std::str::from_utf8(&buf)
            .ok()
            .map(|v| v.trim_end_matches(['\r', '\n']))
            .filter(|v| hex_id(v))
            .ok_or(io::ErrorKind::InvalidData)?;
        if !result.insert(id.into()) {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    Ok(result)
}
