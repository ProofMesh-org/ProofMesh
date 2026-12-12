//! Inspect a Dockerfile without starting a daemon or fetching any images.
use regex_automata::meta::Regex;
use serde_json::json;
use std::{env, fs, path::PathBuf, process::ExitCode};

struct Check(&'static str, bool, String);

fn instructions(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut pending = Vec::new();
    for line in text
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('#'))
    {
        if let Some(part) = line.strip_suffix('\\') {
            pending.push(part.trim());
        } else {
            pending.push(line);
            lines.push(pending.join(" "));
            pending.clear();
        }
    }
    if !pending.is_empty() {
        lines.push(pending.join(" "));
    }
    lines
}

fn capture<'a>(pattern: &Regex, line: &'a str) -> Option<&'a str> {
    let mut caps = pattern.create_captures();
    pattern.captures(line, &mut caps);
    Some(&line[caps.get_group(1)?.range()])
}

fn check(text: &str) -> Vec<Check> {
    let lines = instructions(text);
    let stage = Regex::new(r"(?i)^FROM\s+\S+\s+AS\s+([A-Za-z0-9_.-]+)$").unwrap();
    let stages: Vec<_> = lines.iter().filter_map(|s| capture(&stage, s)).collect();
    let useradd = Regex::new(r"^RUN\s+useradd\b.*?-u\s+1000\s+([A-Za-z_][A-Za-z0-9_.-]*)").unwrap();
    let user = Regex::new(r"(?i)^USER\s+(\S+)$").unwrap();
    let copy = Regex::new(r"(?i)^COPY\s+--from=([A-Za-z0-9_.-]+)").unwrap();
    let account = lines.iter().find_map(|s| capture(&useradd, s));
    let switched = account.and_then(|name| {
        lines
            .iter()
            .position(|line| capture(&user, line) == Some(name))
    });
    let build = lines
        .iter()
        .position(|s| s.to_ascii_uppercase().starts_with("RUN ") && s.contains("lake build"));
    let position = |index: Option<usize>| index.map_or_else(|| "None".into(), |n| n.to_string());
    let guards = ["LEAN_VERSION", "LEAN_SHA256", "LEAN_ARM64_SHA256"].map(|name| {
        let pattern = Regex::new(&format!(r"^ARG\s+{name}(?:=(.*))?$")).unwrap();
        let set = lines
            .iter()
            .find(|s| pattern.is_match(s.as_str()))
            .and_then(|s| capture(&pattern, s))
            .is_some_and(|s| !s.trim().is_empty());
        (name, set)
    });
    let mut results = vec![
        Check(
            "stages basic/heavy/verifier",
            ["basic", "heavy", "verifier"]
                .iter()
                .all(|s| stages.contains(s)),
            format!("found: {}", stages.join(", ")),
        ),
        Check(
            "non-root build user (uid 1000)",
            switched.is_some(),
            match account {
                None => "no 'useradd ... -u 1000' line".into(),
                Some(n) if switched.is_some() => format!("useradd -u 1000 {n}, USER {n}"),
                Some(n) => format!("useradd -u 1000 {n} but no matching USER"),
            },
        ),
        Check(
            "USER before the project build",
            switched.zip(build).is_some_and(|(a, b)| a < b),
            format!(
                "USER at instruction {}, first lake build RUN at {}",
                position(switched),
                position(build)
            ),
        ),
    ];
    let flag = |name, ok: bool, yes: &str, no: &str| {
        Check(name, ok, if ok { yes } else { no }.to_string())
    };
    results.extend([
        flag(
            "OCI revision label",
            text.contains("org.opencontainers.image.revision"),
            "LABEL org.opencontainers.image.revision present",
            "missing label",
        ),
        flag(
            "no Docker socket",
            !text.contains("docker.sock"),
            "no docker.sock reference",
            "Dockerfile references docker.sock",
        ),
        flag(
            "Lean asset checksum verification",
            text.contains("sha256sum -c"),
            "sha256sum -c present",
            "no sha256sum -c step",
        ),
        Check(
            "Lean build args keep names and defaults",
            guards.iter().all(|(_, set)| *set),
            guards
                .map(|(n, set)| format!("{n}={}", if set { "set" } else { "missing/empty" }))
                .join(", "),
        ),
        flag(
            "build asserts lean-toolchain matches LEAN_VERSION",
            text.contains("lean-toolchain") && text.contains("leanprover/lean4:v${LEAN_VERSION}"),
            "lean-toolchain compared with leanprover/lean4:v${LEAN_VERSION}",
            "no lean-toolchain equality check",
        ),
        flag(
            "heavy tier consumes the audited prewarmed context",
            lines.iter().any(|s| capture(&copy, s) == Some("prewarmed")),
            "COPY --from=prewarmed present",
            "heavy stage does not copy a prewarmed context",
        ),
        Check(
            "unprivileged Worker entrypoint",
            [
                r#"ENTRYPOINT ["python3", "-I", "/opt/proofmesh/worker.pyz"]"#,
                "COPY --from=worker_bundle worker.pyz /opt/proofmesh/worker.pyz",
                "chmod 0755 /opt/proofmesh && chmod 0444 /opt/proofmesh/worker.pyz",
                "python3 -I /opt/proofmesh/worker.pyz --version",
            ]
            .iter()
            .all(|s| text.contains(s)),
            "both image tiers inherit the readable Worker bundle and check it during build".into(),
        ),
    ]);
    results
}

fn main() -> ExitCode {
    let mut machine = false;
    let mut file = None;
    for arg in env::args().skip(1) {
        match arg.as_str() {
            "--json" => machine = true,
            "--help" | "-h" => {
                println!("check-verifier-image [--json] [DOCKERFILE]");
                return ExitCode::SUCCESS;
            }
            name if !name.starts_with('-') && file.is_none() => file = Some(PathBuf::from(name)),
            _ => {
                eprintln!("check-verifier-image: unexpected argument {arg}");
                return ExitCode::from(2);
            }
        }
    }
    let path = file.unwrap_or_else(|| PathBuf::from("deploy/Dockerfile.verifier"));
    let text = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("check-verifier-image: cannot read {}: {e}", path.display());
            return ExitCode::from(2);
        }
    };
    let checks = check(&text);
    let passed = checks.iter().filter(|c| c.1).count();
    let ok = passed == checks.len();
    if machine {
        let rows = checks
            .iter()
            .map(|Check(name, ok, detail)| json!({"name":name,"ok":ok,"detail":detail}))
            .collect::<Vec<_>>();
        println!("{}", json!({"dockerfile":path,"ok":ok,"checks":rows}));
    } else {
        let width = checks.iter().map(|c| c.0.len()).max().unwrap_or(0);
        for Check(name, pass, detail) in &checks {
            println!(
                "{}  {name:width$}  {detail}",
                if *pass { "PASS" } else { "FAIL" }
            );
        }
        println!("\n{passed}/{} checks passed", checks.len());
    }
    ExitCode::from(u8::from(!ok))
}

#[cfg(test)]
mod tests {
    use super::*;
    const IMAGE: &str = include_str!("../../../../../deploy/Dockerfile.verifier");

    #[test]
    fn every_rule_detects_a_broken_fixture() {
        let good = check(IMAGE);
        assert!(good.iter().all(|c| c.1));
        let cases = [
            (" AS heavy", " AS alternate"),
            ("-u 1000", "-u 2000"),
            ("lake build", "lake clean"),
            ("org.opencontainers.image.revision", "missing.revision"),
            ("USER verifier", "USER verifier\n# docker.sock"),
            ("sha256sum -c", "echo"),
            ("ARG LEAN_VERSION=", "ARG OTHER_VERSION="),
            ("leanprover/lean4:v${LEAN_VERSION}", "unverified"),
            ("--from=prewarmed", "--from=other"),
            ("ENTRYPOINT [", "CMD ["),
        ];
        assert_eq!(good.len(), cases.len());
        for (i, (before, after)) in cases.iter().enumerate() {
            let changed = IMAGE.replace(before, after);
            assert!(
                !check(&changed)[i].1,
                "{} did not reject {before}",
                good[i].0
            );
        }
    }
}
