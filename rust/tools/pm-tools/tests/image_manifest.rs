use serde_json::Value;
use std::{fs, path::Path, process::Command};

fn command(dir: &Path) -> Command {
    let args: Vec<String> =
        serde_json::from_str(include_str!("fixtures/manifest/args.json")).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_image-manifest"));
    cmd.arg("--out-dir").arg(dir).args(args);
    cmd
}

#[test]
fn repeatable_python_compatible_artifacts() {
    let dir = std::env::temp_dir().join(format!("pm-image-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    for (key, value) in [
        ("--l1", "example.org:latest"),
        ("--probe", "std=Init"),
        ("--session-seconds", "59"),
        ("--digest", "x86=bad"),
        ("--project-revision", "deadbeef"),
    ] {
        let r = command(&dir).args([key, value]).output().unwrap();
        assert_eq!(r.status.code(), Some(2));
        assert!(r.stdout.is_empty() && r.stderr.starts_with(b"image-manifest:"));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    }
    for _ in 0..2 {
        let r = command(&dir).output().unwrap();
        assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
        let metadata: Value = serde_json::from_slice(&r.stdout).unwrap();
        for (key, name) in [
            ("runtime", "runtime.json"),
            ("policy", "admission-policy.json"),
            ("summary", "summary.md"),
        ] {
            let path = dir.join(name);
            assert_eq!(metadata[key], path.to_str().unwrap());
            let expected =
                fs::read_to_string(Path::new("tests/fixtures/manifest").join(name)).unwrap();
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                expected.replace("\r\n", "\n")
            );
            fs::remove_file(path).unwrap();
        }
    }
    fs::remove_dir(dir).unwrap();
}
