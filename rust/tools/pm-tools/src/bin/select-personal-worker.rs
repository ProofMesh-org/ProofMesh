//! Select an immutable, independently pinned native release without starting a node.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{env, fs, io, path::Path, process::Command};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn contract(version: &str, digest: &str, size: u64) -> Value {
    json!({
        "schema":2, "artifact":"pm-worker", "platform":"linux",
        "architecture":env::consts::ARCH, "worker_version":version,
        "protocol":{"min":1,"max":1},
        "runtime":{"backend":"lean","tier":"basic","only_own":true,
                   "kinds":["L1"],"classes":["SHORT"]},
        "argv":["{artifact}","--personal","--url","{host}","--token-file",
                "{token_file}","--backend","lean","--tier","basic"],
        "files":{"pm-worker":{"sha256":digest,"size":size}}
    })
}

fn report(binary: &Path, flag: &str) -> Result<String> {
    let output = Command::new(binary).arg(flag).env_clear().output()?;
    if !output.status.success() {
        return Err("Worker identity probe failed".into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn select(root: &Path, version: &str, pin: &str) -> Result<Value> {
    if !cfg!(target_os = "linux") || version.is_empty() || pin.len() != 64 {
        return Err("expected Linux, a Worker version and a trusted SHA-256".into());
    }
    let dir = root
        .canonicalize()?
        .join(format!("linux-{}", env::consts::ARCH));
    let binary = dir.join("pm-worker");
    let manifest = dir.join("worker-bundle.json");
    if !dir.symlink_metadata()?.is_dir()
        || !binary.symlink_metadata()?.is_file()
        || !manifest.symlink_metadata()?.is_file()
        || manifest.metadata()?.len() > 16384
    {
        return Err("invalid native release layout".into());
    }
    let mut hash = Sha256::new();
    let size = io::copy(&mut fs::File::open(&binary)?, &mut hash)?;
    if hex::encode(hash.finalize()) != pin {
        return Err("independent Worker digest mismatch".into());
    }
    let expected = contract(version, pin, size);
    let supplied: Value = serde_json::from_slice(&fs::read(manifest)?)?;
    if supplied != expected {
        return Err("unexpected personal Worker manifest".into());
    }
    if report(&binary, "--version")? != version
        || serde_json::from_str::<Value>(&report(&binary, "--bundle-info")?)? != expected
    {
        return Err("Worker identity disagrees with the release".into());
    }
    Ok(json!({"path":binary,"bundle":expected}))
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    let [root, version, pin] = args.as_slice() else {
        return Err(
            "usage: select-personal-worker RELEASE_ROOT WORKER_VERSION TRUSTED_SHA256".into(),
        );
    };
    println!("{}", select(Path::new(root), version, pin)?);
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn reject_before_execution_and_check_live_identity() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(format!("linux-{}", env::consts::ARCH));
        fs::create_dir(&dir).unwrap();
        let binary = dir.join("pm-worker");
        let manifest = dir.join("worker-bundle.json");
        let script = br#"#!/bin/sh
cd "${0%/*}" || exit 2
: > ran
case "$1" in
    --version) echo 0.1.0;;
    --bundle-info) /bin/cat report;;
    *) exit 2;;
esac
"#;
        fs::write(&binary, script).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let pin = hex::encode(Sha256::digest(script));
        let doc = contract("0.1.0", &pin, script.len() as u64);
        let check = || select(root.path(), "0.1.0", &pin);
        for (path, value) in [
            ("/schema", json!(1)),
            ("/architecture", json!("other")),
            ("/runtime/only_own", json!(false)),
            ("/runtime/kinds", json!(["L1", "L2"])),
            ("/protocol/max", json!(2)),
            ("/argv/1", json!("--probe-host")),
            ("/files/pm-worker/size", json!(0)),
        ] {
            let mut changed = doc.clone();
            *changed.pointer_mut(path).unwrap() = value;
            fs::write(&manifest, changed.to_string()).unwrap();
            assert!(check().is_err(), "{path}");
        }
        fs::write(&manifest, doc.to_string()).unwrap();
        assert!(select(root.path(), "0.1.0", &"0".repeat(64)).is_err());
        assert!(!dir.join("ran").exists());
        fs::write(dir.join("report"), "{}").unwrap();
        assert!(check().is_err());
        assert!(dir.join("ran").exists());
        fs::write(dir.join("report"), doc.to_string()).unwrap();
        assert_eq!(check().unwrap()["bundle"], doc);
        fs::rename(&binary, dir.join("other")).unwrap();
        symlink("other", binary).unwrap();
        assert!(check().is_err());
    }
}
