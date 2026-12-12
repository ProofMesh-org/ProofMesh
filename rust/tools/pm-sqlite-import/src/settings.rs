//! Optional, local-only legacy pool and policy settings. SQLite rows win.
use crate::{Failure, Result};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    io::{ErrorKind, Read},
    path::Path,
};

pub type Settings = BTreeMap<&'static str, String>;
const LIMIT: u64 = 16 * 1024 * 1024;

pub fn discover(snapshot: &Path, directory: Option<&Path>) -> Result<Settings> {
    let mut found = Settings::new();
    let Some(directory) = directory else {
        return Ok(found);
    };
    if !directory.is_dir() {
        return Err(Failure("legacy settings directory missing"));
    }
    let filename = snapshot
        .file_name()
        .ok_or(Failure("missing snapshot name"))?;
    for key in ["pool", "policy"] {
        for prefix in [filename, std::ffi::OsStr::new("proofmesh.state")] {
            let mut name = prefix.to_owned();
            name.push(format!(".goldbach-{key}.json"));
            let path = directory.join(name);
            let mut options = OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
            }
            let file = match options.open(&path) {
                Ok(file) => file,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(_) => return Err(Failure("cannot open legacy settings")),
            };
            if !file
                .metadata()
                .is_ok_and(|m| m.is_file() && m.len() <= LIMIT)
            {
                return Err(Failure("invalid legacy settings file"));
            }
            let mut bytes = Vec::new();
            file.take(LIMIT + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| Failure("cannot read legacy settings"))?;
            if bytes.len() as u64 > LIMIT {
                return Err(Failure("legacy settings too large"));
            }
            let value = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .filter(Value::is_object)
                .ok_or(Failure("legacy settings must contain a JSON object"))?;
            found.insert(key, value.to_string());
            break;
        }
    }
    Ok(found)
}
