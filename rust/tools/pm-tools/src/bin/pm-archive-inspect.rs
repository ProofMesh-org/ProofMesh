use pm_tools::inspector::{
    options::{Options, HELP},
    scan::{expected, Scan},
};
use std::collections::BTreeSet;
fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if matches!(
        argv.first().map(String::as_str),
        Some("--help") | Some("-h")
    ) {
        println!("{HELP}");
        return;
    }
    let options = match Options::parse(argv.into_iter()) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("pm-archive-inspect: {e}\n{HELP}");
            std::process::exit(64)
        }
    };
    let expected = match options.expected.as_deref().map(expected).transpose() {
        Ok(Some(v)) => v,
        Ok(None) => BTreeSet::new(),
        Err(e) => {
            eprintln!("pm-archive-inspect: expected IDs: {e}");
            std::process::exit(4)
        }
    };
    let mut scan = Scan::new(&options);
    for (node, input) in &options.inputs {
        if let Err(e) = scan.input(node, input) {
            scan.findings.unreadable_input(node);
            eprintln!("pm-archive-inspect: {node}: {e}");
        }
    }
    let (status, result) = scan.report(&expected);
    if options.json {
        println!("{}", serde_json::to_string_pretty(&result).unwrap());
    } else {
        print_text(&result);
    }
    std::process::exit(status as i32);
}
fn print_text(v: &serde_json::Value) {
    println!("archive inspection {}", v["schema"]);
    println!(
        "matching rows={} unique IDs={} missing IDs={} duplicates={}",
        v["matched_rows"], v["unique_matching_ids"], v["missing_ids"], v["findings"]["duplicates"]
    );
    for (node, coverage) in v["nodes"].as_object().unwrap() {
        println!(
            "{} segments={} gaps={} matched={}",
            node, coverage["segments"], coverage["gaps"], coverage["matched"]
        );
    }
    if let Some(stages) = v.get("stage_stats").and_then(|s| s.as_object()) {
        println!("stage stats input={}", v["stage_stats_input"]);
        for (name, stats) in stages {
            println!("stage={name} {stats}");
        }
    }
    if let Some(flaps) = v.get("state_flaps").and_then(serde_json::Value::as_array) {
        println!("state flap input={}", v["state_flaps_input"]);
        for finding in flaps {
            println!("state flap={finding}");
        }
    }
    if let Some(anomalies) = v.get("anomalies") {
        println!("anomalies={anomalies}");
    }
    if let Some(groups) = v.get("waterfalls").and_then(serde_json::Value::as_array) {
        println!("waterfall input={}", v["waterfalls_input"]);
        for group in groups {
            println!("waterfall={group}");
        }
    }
    for row in v["rows"].as_array().into_iter().flatten() {
        let e = &row["event"];
        println!(
            "{} segment={} offset={} stored_ms={} source_ms={} id={} stage={}",
            row["location"]["node"],
            row["location"]["segment"],
            row["location"]["offset"],
            e["stored_ms"],
            e["source_ms"],
            e["event_id"],
            e["stage"]
        );
    }
    println!(
        "findings={} missing_sample={}",
        v["findings"], v["missing_id_sample"]
    );
}
