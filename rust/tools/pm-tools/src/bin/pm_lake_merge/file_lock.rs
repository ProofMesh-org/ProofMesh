//! Shared lifetime management for the build directory and cache locks.
use std::fs::File;

#[cfg(not(unix))]
pub type ExclusiveLock = File;

#[cfg(unix)]
pub struct ExclusiveLock(File);

#[cfg(unix)]
impl ExclusiveLock {
    pub fn acquire(file: File) -> std::io::Result<Self> {
        flock(&file, libc::LOCK_EX)?;
        Ok(Self(file))
    }

    pub fn try_acquire(file: File) -> std::io::Result<Self> {
        flock(&file, libc::LOCK_EX | libc::LOCK_NB)?;
        Ok(Self(file))
    }
}

#[cfg(unix)]
fn flock(file: &File, operation: libc::c_int) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    loop {
        // SAFETY: the borrowed file owns the descriptor throughout the call.
        if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

#[cfg(unix)]
impl Drop for ExclusiveLock {
    fn drop(&mut self) {
        // A concurrent fork can retain the open file description until exec,
        // even with CLOEXEC. Closing just our descriptor may leave it locked.
        if let Err(err) = flock(&self.0, libc::LOCK_UN) {
            eprintln!("[pm-lake-merge] warning: failed to release file lock: {err}");
        }
    }
}

#[cfg(all(test, unix))]
#[test]
fn releases_even_with_an_inherited_descriptor() {
    let dir = tempfile::tempdir().unwrap();
    let open = || File::open(dir.path()).unwrap();
    let guard = ExclusiveLock::try_acquire(open()).unwrap();
    // Like a fork before exec, dup keeps the same open file description alive.
    let inherited = guard.0.try_clone().unwrap();
    drop(guard);
    let _next = ExclusiveLock::try_acquire(open()).unwrap();
    drop(inherited);
}
