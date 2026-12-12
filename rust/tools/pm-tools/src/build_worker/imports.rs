//! Static import statements, including nested suites and multiline imports. String
//! literals and comments never contribute edges to the Worker dependency graph.
use std::{collections::BTreeSet, iter::Peekable, str::Chars};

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
pub struct Imports {
    pub local: BTreeSet<String>,
    pub external: BTreeSet<String>,
    #[cfg(test)]
    references: Vec<(Option<String>, String)>,
}

impl Imports {
    fn absolute(&mut self, module: &str) {
        let mut parts = module.split('.');
        match parts.next() {
            Some("proofmesh") => {
                if let Some(child) = parts.next() {
                    self.local.insert(child.into());
                }
            }
            Some(root) => {
                self.external.insert(root.into());
            }
            None => {}
        }
    }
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
                if !module.starts_with('.') {
                    self.absolute(module);
                } else if let Some(child) = module
                    .strip_prefix('.')
                    .and_then(|s| s.split('.').next())
                    .filter(|s| !s.is_empty())
                {
                    self.local.insert(child.into());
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
            #[cfg(test)]
            self.references
                .push((from.map(str::to_owned), name.to_owned()));
            match from {
                None => self.absolute(name),
                Some("." | "proofmesh") if name != "*" => {
                    self.local.insert(name.into());
                }
                _ => {}
            }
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

pub fn scan(source: &str) -> Result<Imports, String> {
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

// Intersection of sys.stdlib_module_names from CPython 3.11, 3.12, 3.13 and
// 3.14, including platform-specific names. Compare across interpreters when
// advancing this offline table, since later releases also remove modules.
const STDLIB: &str = "__future__ _abc _aix_support _ast _asyncio _bisect _blake2 _bz2
_codecs _codecs_cn _codecs_hk _codecs_iso2022 _codecs_jp _codecs_kr _codecs_tw
_collections _collections_abc _compat_pickle _contextvars _csv _ctypes _curses
_curses_panel _datetime _dbm _decimal _elementtree _frozen_importlib
_frozen_importlib_external _functools _gdbm _hashlib _heapq _imp _io _json _locale
_lsprof _lzma _markupbase _md5 _multibytecodec _multiprocessing _opcode _operator
_osx_support _overlapped _pickle _posixshmem _posixsubprocess _py_abc _pydecimal
_pyio _queue _random _scproxy _sha1 _sha3 _signal _sitebuiltins _socket _sqlite3
_sre _ssl _stat _statistics _string _strptime _struct _symtable _thread
_threading_local _tkinter _tokenize _tracemalloc _typing _uuid _warnings _weakref
_weakrefset _winapi _zoneinfo abc antigravity argparse array ast asyncio atexit
base64 bdb binascii bisect builtins bz2 cProfile calendar cmath cmd code codecs
codeop collections colorsys compileall concurrent configparser contextlib
contextvars copy copyreg csv ctypes curses dataclasses datetime dbm decimal
difflib dis doctest email encodings ensurepip enum errno faulthandler fcntl
filecmp fileinput fnmatch fractions ftplib functools gc genericpath getopt getpass
gettext glob graphlib grp gzip hashlib heapq hmac html http idlelib imaplib
importlib inspect io ipaddress itertools json keyword linecache locale logging lzma
mailbox marshal math mimetypes mmap modulefinder msvcrt multiprocessing netrc nt
ntpath nturl2path numbers opcode operator optparse os pathlib pdb pickle
pickletools pkgutil platform plistlib poplib posix posixpath pprint profile pstats
pty pwd py_compile pyclbr pydoc pydoc_data pyexpat queue quopri random re readline
reprlib resource rlcompleter runpy sched secrets select selectors shelve shlex
shutil signal site smtplib socket socketserver sqlite3 sre_compile sre_constants
sre_parse ssl stat statistics string stringprep struct subprocess symtable sys
sysconfig syslog tabnanny tarfile tempfile termios textwrap this threading time
timeit tkinter token tokenize tomllib trace traceback tracemalloc tty turtle
turtledemo types typing unicodedata unittest urllib uuid venv warnings wave weakref
webbrowser winreg winsound wsgiref xml xmlrpc zipapp zipfile zipimport zlib
zoneinfo";
pub fn is_stdlib(root: &str) -> bool {
    STDLIB.split_ascii_whitespace().any(|module| module == root)
}

#[cfg(test)]
mod tests {
    use super::{is_stdlib, STDLIB};
    use std::{collections::BTreeSet, process::Command};

    #[test]
    fn stdlib_gate_rejects_both_new_and_removed_modules() {
        assert!(is_stdlib("tomllib"));
        assert!(is_stdlib("_statistics"));
        assert!(is_stdlib("_tokenize"));
        assert!(is_stdlib("_typing"));
        assert!(!is_stdlib("asyncore"));
        assert!(!is_stdlib("annotationlib"));
        assert!(!is_stdlib("compression"));
        assert!(!is_stdlib("_interpreters"));
        assert!(!is_stdlib("_sha2"));
    }

    #[test]
    #[ignore = "requires PROOFMESH_TEST_PYTHON or a Python 3.11+ interpreter"]
    fn stdlib_gate_is_a_subset_of_the_test_python() {
        let python = std::env::var_os("PROOFMESH_TEST_PYTHON").unwrap_or_else(|| "python3".into());
        let output = Command::new(&python)
            .args([
                "-I",
                "-c",
                "import sys; print('\\n'.join(sys.stdlib_module_names))",
            ])
            .output()
            .unwrap_or_else(|error| panic!("failed to run {python:?}: {error}"));
        assert!(
            output.status.success(),
            "{python:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let actual = String::from_utf8(output.stdout).expect("Python module names are UTF-8");
        let actual = actual.lines().collect::<BTreeSet<_>>();
        for module in STDLIB.split_ascii_whitespace() {
            assert!(
                actual.contains(module),
                "{module:?} is missing from {python:?}'s sys.stdlib_module_names"
            );
        }
    }
}

#[cfg(test)]
mod deleted_helpers {
    use super::scan;
    use std::{fs, path::Path};

    const REMOVED: [&str; 5] = [
        "proofmesh.demo_task",
        "proofmesh.dispatch_pilot",
        "proofmesh.dispatch_replay",
        "proofmesh.dispatch_trial",
        "examples",
    ];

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
}
