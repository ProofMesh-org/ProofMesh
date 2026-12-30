/// #1032: every third-party Action is pinned to a full commit SHA with a version comment.
#[test]
fn workflow_actions_are_pinned_to_commit_sha() {
    let dir = root().join(".github/workflows");
    let mut checked = 0;
    let mut errors = Vec::new();
    for entry in fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if !matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("yml" | "yaml")
        ) {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            let trimmed = line.trim_start();
            let Some(value) = trimmed
                .strip_prefix("- uses:")
                .or_else(|| trimmed.strip_prefix("uses:"))
            else {
                continue;
            };
            let value = value.trim();
            if value.starts_with("./") {
                continue;
            }
            checked += 1;
            let (reference, comment) = value.split_once(" #").unwrap_or((value, ""));
            let sha = reference.trim().rsplit_once('@').map_or("", |(_, r)| r);
            if sha.len() != 40 || !sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                errors.push(format!(
                    "{name}:{}: not pinned to a 40-hex SHA: {value}",
                    i + 1
                ));
            }
            if comment.trim().is_empty() {
                errors.push(format!(
                    "{name}:{}: missing version comment: {value}",
                    i + 1
                ));
            }
            if reference.starts_with("dtolnay/rust-toolchain@") {
                let indent = line.len() - trimmed.len();
                let step_indent = if trimmed.starts_with('-') {
                    indent
                } else {
                    indent.saturating_sub(2)
                };
                let has_toolchain = lines[i + 1..]
                    .iter()
                    .take_while(|l| {
                        l.trim().is_empty() || l.len() - l.trim_start().len() > step_indent
                    })
                    .any(|l| l.trim_start().starts_with("toolchain:"));
                if !has_toolchain {
                    errors.push(format!(
                        "{name}:{}: SHA-pinned dtolnay/rust-toolchain needs an explicit with: toolchain",
                        i + 1
                    ));
                }
            }
        }
    }
    assert!(checked > 0, "no third-party actions found");
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}

/// PR-W4-04 & DEC-29: zero orphan SHAs, zero floating @main/@dev refs, cargo --locked
/// across all workflows, and retired :participant-v1 promotion stays absent.
#[test]
fn workflows_and_bom_have_no_orphan_shas_floating_refs_or_unlocked_cargo() {
    let orphan_shas = ["7a5f0137", "35a56586", "ff7e0eb2", "595b83ec", "120c92f0"];
    let mut errors = Vec::new();

    for rel in [
        "deploy/production/release.json",
        "tests/cross_repo/workbenches-v1.json",
    ] {
        let text = fs::read_to_string(root().join(rel)).unwrap();
        for sha in orphan_shas {
            if text.contains(sha) {
                errors.push(format!("{rel}: contains orphan SHA prefix {sha}"));
            }
        }
    }

    let wf_dir = root().join(".github/workflows");
    for entry in fs::read_dir(&wf_dir).unwrap() {
        let path = entry.unwrap().path();
        if !matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("yml" | "yaml")
        ) {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let text = fs::read_to_string(&path).unwrap();
        for sha in orphan_shas {
            if text.contains(sha) {
                errors.push(format!("{name}: contains orphan SHA prefix {sha}"));
            }
        }
        for (idx, line) in text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with('#') {
                continue;
            }
            if trimmed.contains("@main")
                || trimmed.contains("@dev")
                || trimmed == "ref: main"
                || trimmed == "ref: dev"
            {
                errors.push(format!(
                    "{name}:{}: floating branch ref: {trimmed}",
                    idx + 1
                ));
            }
            for subcmd in [
                "cargo build ",
                "cargo test ",
                "cargo check ",
                "cargo clippy ",
                "cargo run ",
                "cargo metadata ",
            ] {
                if trimmed.contains(subcmd) && !trimmed.contains("--locked") {
                    errors.push(format!(
                        "{name}:{}: cargo invocation missing --locked: {trimmed}",
                        idx + 1
                    ));
                }
            }
            if name == "participant-image.yml" && trimmed.contains(":participant-v1") {
                errors.push(format!(
                    "{name}:{}: retired :participant-v1 alias promotion must stay removed (DEC-29)",
                    idx + 1
                ));
            }
        }
    }

    assert!(
        errors.is_empty(),
        "workflow/BOM hygiene violations:\n{}",
        errors.join("\n")
    );
}
