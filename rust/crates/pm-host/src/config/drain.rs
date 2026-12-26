//! Optional local admission control. Keep the marker in an operator-owned
//! local directory (e.g. /run/proofmesh/production-drain) on each Host.

use pm_domain::ClaimDrain;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DrainFile(PathBuf);

impl DrainFile {
    pub(super) fn parse(raw: String) -> Result<Self, String> {
        let path = PathBuf::from(&raw);
        if !path.is_absolute()
            || path.file_name().is_none()
            || raw.chars().any(char::is_control)
            || raw.ends_with(std::path::is_separator)
            || raw.ends_with("/.")
        {
            return Err("PROOFMESH_DRAIN_FILE must be an absolute file path".into());
        }
        Ok(Self(path))
    }
}

impl ClaimDrain for DrainFile {
    fn active(&self) -> bool {
        // Never open the marker or follow the final component, even if it is
        // a dangling symlink. ENOENT also covers a missing parent directory.
        match std::fs::symlink_metadata(&self.0) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                !self.0.parent().is_some_and(|parent| parent.is_dir())
            }
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::HostConfig;

    #[test]
    fn drain_is_opt_in_and_requires_an_absolute_file() {
        let parse = |marker: Option<&str>| {
            HostConfig::from_lookup(|key| match key {
                "PROOFMESH_DATABASE_URL" => Some("postgres://localhost/unused".into()),
                "PROOFMESH_DRAIN_FILE" => marker.map(str::to_owned),
                _ => None,
            })
        };
        assert!(parse(None).unwrap().drain_file.is_none());
        for path in [
            "",
            "production-drain",
            "./drain",
            "/",
            "/run/marker/",
            "/run/marker\n",
        ] {
            assert!(parse(Some(path))
                .unwrap_err()
                .contains("PROOFMESH_DRAIN_FILE"));
        }
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("production-drain");
        let marker = parse(path.to_str()).unwrap().drain_file.unwrap();
        assert!(!marker.active());
        std::fs::write(&path, []).unwrap();
        assert!(marker.active());
        std::fs::remove_file(&path).unwrap();
        assert!(!marker.active());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("missing", &path).unwrap();
            assert!(marker.active());
            std::fs::remove_file(&path).unwrap();
        }
        temp.close().unwrap();
        assert!(marker.active(), "missing parent must fail closed");
    }
}
