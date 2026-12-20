//! Static Python import scanner and regression guard ensuring retired helper modules stay gone.
use std::{fs, iter::Peekable, path::Path, str::Chars};

const REMOVED: [&str; 5] = [
    "proofmesh.demo_task",
    "proofmesh.dispatch_pilot",
    "proofmesh.dispatch_replay",
    "proofmesh.dispatch_trial",
    "examples",
];

fn skip_string(chars: &mut Peekable<Chars<'_>>, quote: char) -> Result<(), String> {
    let triple = chars.clone().take(2).eq([quote, quote]);
    if triple {
        chars.next();
        chars.next();
    }
    while let Some(c) = chars.next() {
        if c == '\\' {
            chars.next();
        } else if c == quote && (!triple || chars.clone().take(2).eq([quote, quote])) {
            if triple {
                chars.next();
                chars.next();
            }
            return Ok(());
        } else if c == '\n' && !triple {
            break;
        }
    }
    Err("unterminated Python string".into())
}

#[derive(Default)]
struct Imports {
    references: Vec<(Option<String>, String)>,
}

impl Imports {
    fn statement(&mut self, tokens: &[String]) -> Result<(), String> {
        if !matches!(tokens.first().map(String::as_str), Some("from" | "import")) {
            return Ok(());
        }
        // A dotted name may contain spaces or an explicit line continuation.
        let mut paths: Vec<String> = Vec::new();
        for word in tokens {
            if let Some(previous) = paths.last_mut() {
                if word == "." && !matches!(previous.as_str(), "from" | "import" | ",")
                    || previous.ends_with('.') && word != "import"
                {
                    previous.push_str(word);
                    continue;
                }
            }
            paths.push(word.clone());
        }
        let mut words = paths.iter().map(String::as_str);
        let from = match words.next() {
            Some("import") => None,
            Some("from") => {
                let module = words.next().ok_or("missing from-module")?;
                if words.next() != Some("import") {
                    return Err("invalid from-import".into());
                }
                Some(module)
            }
            _ => return Ok(()),
        };
        let mut names = words.filter(|w| !matches!(*w, "(" | ")")).peekable();
        while let Some(name) = names.next() {
            if name != "*" && !name.starts_with(|c: char| c.is_alphabetic() || c == '_') {
                return Err("invalid import name".into());
            }
            self.references
                .push((from.map(str::to_owned), name.to_owned()));
            if names.peek() == Some(&"as") {
                names.next();
                names.next().ok_or("missing import alias")?;
            }
            if names.next().is_some_and(|separator| separator != ",") {
                return Err("invalid import list".into());
            }
        }
        Ok(())
    }
}

fn scan(source: &str) -> Result<Imports, String> {
    let mut imports = Imports::default();
    let mut chars = source.chars().peekable();
    let mut depth: usize = 0;
    let mut tokens = Vec::new();
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' => {
                skip_string(&mut chars, c)?;
                tokens.push("<string>".into());
            }
            '#' => while chars.next_if(|ch| *ch != '\n').is_some() {},
            '\\' if chars.peek() == Some(&'\n') => {
                chars.next();
            }
            '\n' | ';' | ':' if depth == 0 => {
                imports.statement(&tokens)?;
                tokens.clear();
            }
            '(' | '[' | '{' => {
                depth += 1;
                tokens.push(c.to_string());
            }
            ')' | ']' | '}' => {
                depth = depth.checked_sub(1).ok_or("unbalanced Python delimiters")?;
                tokens.push(c.to_string());
            }
            c if c.is_alphanumeric() || c == '_' || c == '.' => {
                let mut word = c.to_string();
                while let Some(next) =
                    chars.next_if(|ch| ch.is_alphanumeric() || *ch == '_' || *ch == '.')
                {
                    word.push(next);
                }
                tokens.push(word);
            }
            c if c.is_whitespace() => {}
            other => tokens.push(other.to_string()),
        }
    }
    if depth != 0 {
        return Err("unclosed Python delimiter".into());
    }
    imports.statement(&tokens)?;
    Ok(imports)
}

fn offenders(path: &Path, source: &str) -> Vec<String> {
    let package: Vec<_> = path
        .parent()
        .unwrap()
        .iter()
        .map(|s| s.to_str().unwrap())
        .collect();
    let mut found = Vec::new();
    let parsed = scan(&source.replace("\r\n", "\n"))
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    for (from, name) in parsed.references {
        let mut parts = Vec::new();
        if let Some(from) = from.as_deref() {
            let module = from.trim_start_matches('.');
            let level = from.len() - module.len();
            if level > 0 {
                let Some(keep) = package.len().checked_sub(level - 1) else {
                    continue;
                };
                parts.extend_from_slice(&package[..keep]);
            }
            if !module.is_empty() {
                parts.push(module);
            }
            if parts.is_empty() {
                continue;
            }
        }
        if name != "*" {
            parts.push(&name);
        }
        let module = parts.join(".");
        if REMOVED.iter().any(|root| {
            module == *root
                || module
                    .strip_prefix(root)
                    .is_some_and(|tail| tail.starts_with('.'))
        }) {
            found.push(format!("{}: {module}", path.display()));
        }
    }
    found
}

fn walk(root: &Path, dir: &Path, found: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            walk(root, &path, found);
        } else if path.extension().is_some_and(|s| s == "py") {
            found.extend(offenders(
                path.strip_prefix(root).unwrap(),
                &fs::read_to_string(&path).unwrap(),
            ));
        }
    }
}

#[test]
fn repository_has_no_imports_of_removed_helpers() {
    let root = std::env::var_os("PM_NATIVE_TEST_DIR")
        .map(|dir| Path::new(&dir).join("sources"))
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.."));
    let mut found = Vec::new();
    for dir in ["proofmesh", "scripts", "tests"] {
        let path = root.join(dir);
        if path.try_exists().unwrap() {
            walk(&root, &path, &mut found);
        }
    }
    assert!(
        root.is_dir(),
        "missing import scan root: {}",
        root.display()
    );
    found.sort();
    assert!(found.is_empty(), "{}", found.join("\n"));
}

#[test]
fn nested_source_reports_the_relative_path_and_module() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("proofmesh").join("nested");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("fixture.py");
    fs::write(&path, "from .. import dispatch_trial as old\n").unwrap();
    let mut found = Vec::new();
    walk(root.path(), root.path(), &mut found);
    assert_eq!(
        found,
        [format!(
            "{}: proofmesh.dispatch_trial",
            path.strip_prefix(root.path()).unwrap().display()
        )]
    );
    fs::write(&path, "from .. import dispatch_trial_v2\n").unwrap();
    found.clear();
    walk(root.path(), root.path(), &mut found);
    assert!(found.is_empty());
}

#[test]
fn resolves_relative_alias_and_submodule_imports() {
    for (file, source) in [
        ("proofmesh/a.py", "from . import demo_task"),
        ("proofmesh/b.py", "from .demo_task import x"),
        ("scripts/c.py", "from proofmesh import demo_task"),
        ("scripts/d.py", "import proofmesh.demo_task.sub"),
        ("scripts/e.py", "from ..proofmesh import demo_task"),
        ("tests/f.py", "import examples.run_demo"),
        ("tests/g.py", "import examples"),
        (
            "proofmesh/h.py",
            "if True: from . import (worker,\n dispatch_pilot as pilot)",
        ),
        (
            "proofmesh/i.py",
            "import ast, proofmesh.dispatch_replay as r",
        ),
        ("proofmesh/j.py", "from .dispatch_trial import *"),
    ] {
        let hits = offenders(Path::new(file), source);
        assert_eq!(hits.len(), 1, "{source}");
        assert!(hits[0].starts_with(file));
    }
}

#[test]
fn live_names_similar_prefixes_and_literals_are_allowed() {
    for source in [
        "from proofmesh import worker",
        "from proofmesh.worker import main",
        "from proofmesh import demo_task_v2",
        "from proofmesh.demo_task_v2 import x",
        "import proofmesh.demo_task_v2.sub",
        "import examples_extra.run_demo",
        "import ast",
        "from pathlib import Path",
        "# import examples\ntext = 'from proofmesh import demo_task'",
        "from ...proofmesh import demo_task",
    ] {
        assert!(
            offenders(Path::new("scripts/live.py"), source).is_empty(),
            "{source}"
        );
    }
}
