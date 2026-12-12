use std::path::PathBuf;

pub fn staged_path(name: &str, fallback: &str) -> PathBuf {
    std::env::var_os("PM_NATIVE_TEST_DIR")
        .map(|dir| PathBuf::from(dir).join(name))
        .unwrap_or_else(|| PathBuf::from(fallback))
}

#[cfg(unix)]
pub fn fixture(name: &str) -> PathBuf {
    staged_path(
        "fixtures",
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures"),
    )
    .join(name)
}
