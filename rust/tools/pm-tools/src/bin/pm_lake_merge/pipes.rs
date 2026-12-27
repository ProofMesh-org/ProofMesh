//! Drain both Lean pipes while the child runs. A retained-output limit must
//! never become a read limit: the writer needs space right up to EOF.
use super::ChildExt;
use std::collections::{BTreeSet, VecDeque};
use std::io::{self, Read};
use std::process::{Command, ExitStatus};
use std::sync::{Arc, LazyLock, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const HALF: usize = 128 * 1024;
const EOF_GRACE: Duration = Duration::from_millis(500);
type Deadline = Arc<OnceLock<Instant>>;
type Reader = thread::JoinHandle<io::Result<String>>;

pub(super) fn run(
    cmd: &mut Command,
    timeout: Duration,
) -> io::Result<Option<(ExitStatus, String, String)>> {
    let mut child = cmd.spawn()?;
    let deadline = Deadline::default();
    let mut readers = Vec::with_capacity(2);
    let status = (|| {
        let stdout = child.stdout.take().expect("piped Lean stdout");
        let stderr = child.stderr.take().expect("piped Lean stderr");
        let end = deadline.clone();
        readers.push(thread::Builder::new().spawn(move || drain(stdout, end))?);
        let end = deadline.clone();
        readers.push(thread::Builder::new().spawn(move || drain(stderr, end))?);
        child.wait_timeout(timeout)
    })();

    // Also reap on partial reader startup or wait failure. Preserve a real
    // compile timeout even if a descendant has inherited a pipe writer.
    if !matches!(status, Ok(Some(_))) {
        let _ = child.kill();
        let _ = child.wait();
    }
    let end = *deadline.get_or_init(|| Instant::now() + EOF_GRACE);
    let mut outputs = readers.into_iter().map(|reader| finish(reader, end));
    let stdout = outputs.next();
    let stderr = outputs.next();
    let Some(status) = status? else {
        return Ok(None);
    };
    Ok(Some((status, stdout.unwrap()?, stderr.unwrap()?)))
}

fn finish(reader: Reader, _end: Instant) -> io::Result<String> {
    // Outside Linux a blocking read may outlive the direct child. Detach
    // only a stuck reader, never classify incomplete output as a verdict.
    #[cfg(not(target_os = "linux"))]
    while !reader.is_finished() {
        if Instant::now() >= _end {
            return Err(io::ErrorKind::TimedOut.into());
        }
        thread::sleep(Duration::from_millis(5));
    }
    reader
        .join()
        .map_err(|_| io::Error::other("Lean pipe reader panicked"))?
}

#[cfg(target_os = "linux")]
fn drain(mut pipe: impl Read + std::os::fd::AsRawFd, end: Deadline) -> io::Result<String> {
    // Single consumer, so a readable pipe cannot be drained by another
    // thread between poll and read. HUP also wakes poll for the EOF read.
    let mut fd = libc::pollfd {
        fd: pipe.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    capture(|buf| loop {
        if end.get().is_some_and(|t| Instant::now() >= *t) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        // SAFETY: fd describes one live pipe owned by this reader.
        match unsafe { libc::poll(&mut fd, 1, 50) } {
            -1 => return Err(io::Error::last_os_error()),
            0 => continue,
            _ => return pipe.read(buf),
        }
    })
}

#[cfg(not(target_os = "linux"))]
fn drain(mut pipe: impl Read, end: Deadline) -> io::Result<String> {
    capture(|buf| {
        if end.get().is_some_and(|t| Instant::now() >= *t) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        pipe.read(buf)
    })
}

// Keep infrastructure signals even when a long warning stream pushes them
// out of both windows. Only fixed literals, one copy each, never whole lines.
static SIGNALS: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(concat!(
        "(?i-u)memory_exception|std::bad_alloc|out of memory|excessive memory consumption|",
        "resource temporarily unavailable|bwrap:|error while loading shared libraries|",
        "cannot open shared object file|unknown module prefix|not found in the lean_path|",
        "incompatible header|object file '|does not exist"
    ))
    .unwrap()
});

fn capture(mut read: impl FnMut(&mut [u8]) -> io::Result<usize>) -> io::Result<String> {
    const OVERLAP: usize = 64; // Longer than every literal, including across short reads.
    let mut buf = [0u8; 8192 + OVERLAP];
    let mut prev = 0;
    let mut head = Vec::new();
    let mut tail = VecDeque::<u8>::new();
    let mut signals = BTreeSet::new();
    let mut truncated = false;
    loop {
        let n = match read(&mut buf[prev..]) {
            Ok(0) => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        let window = &buf[..prev + n];
        for hit in SIGNALS.find_iter(window) {
            signals.insert(hit.as_bytes().to_ascii_lowercase());
        }
        let chunk = &window[prev..];
        let split = (HALF - head.len()).min(n);
        head.extend_from_slice(&chunk[..split]);
        let rest = &chunk[split..];
        let discard = (tail.len() + rest.len()).saturating_sub(HALF);
        if discard > 0 {
            truncated = true;
            tail.drain(..discard);
        }
        tail.extend(rest);
        let len = window.len();
        prev = len.min(OVERLAP);
        buf.copy_within(len - prev..len, 0);
    }
    if truncated {
        // Don't splice fragments into an apparent source error or audit line.
        head.extend_from_slice(b" [output truncated]\n");
        for signal in signals {
            head.extend(signal);
            head.push(b'\n');
        }
        head.extend_from_slice(b"[...] ");
    }
    head.extend(tail);
    Ok(String::from_utf8_lossy(&head).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::{classify_compile_failure, AuditLine, AUDIT_MARKER};
    use std::io::Write;
    use std::path::Path;
    use std::process::Stdio;

    const MODE: &str = "PM_LAKE_PIPE_TEST_CHILD";

    fn child(mode: &str) -> Command {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "builder::pipes::tests::pipe_child",
            "--nocapture",
        ])
        .env(MODE, mode)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        cmd
    }

    // Re-enter the test binary without a shell, Lean or platform utilities.
    #[test]
    fn pipe_child() {
        let Ok(mode) = std::env::var(MODE) else {
            return;
        };
        if mode == "sleep" {
            thread::sleep(Duration::from_secs(10));
            return;
        }
        let mut out = io::stdout().lock();
        let mut err = io::stderr().lock();
        writeln!(out, "stdout start").unwrap();
        writeln!(err, "stderr start").unwrap();
        for _ in 0..128 {
            out.write_all(&[b'x'; 8192]).unwrap();
            err.write_all(&[b'y'; 8192]).unwrap();
        }
        writeln!(
            out,
            "\n{AUDIT_MARKER}{{\"target\":\"demo\",\"axioms\":[\"propext\"]}}"
        )
        .unwrap();
        writeln!(err, "\nDemo.lean:42:7: error: type mismatch").unwrap();
        out.flush().unwrap();
        err.flush().unwrap();
        std::process::exit(1);
    }

    #[test]
    fn drains_both_pipes_and_keeps_final_error_and_audit() {
        let (status, out, err) = run(&mut child("flood"), Duration::from_secs(10))
            .unwrap()
            .expect("child blocked writing to a pipe");
        assert_eq!(status.code(), Some(1));
        for stream in [&out, &err] {
            assert!(stream.len() <= 2 * HALF + 1024);
            assert!(stream.contains("[output truncated]"));
        }
        assert!(out.contains("stdout start"));
        assert!(err.contains("stderr start"));
        let audit: AuditLine = serde_json::from_str(
            out.lines()
                .find_map(|line| line.strip_prefix(AUDIT_MARKER))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(audit.target, "demo");
        assert_eq!(audit.axioms, ["propext"]);
        let classify = |stderr: &str| {
            classify_compile_failure(
                status,
                "Demo",
                Path::new("Demo.lean"),
                "Demo.lean",
                &out,
                stderr,
            )
            .1
        };
        assert_eq!(classify(&err), "proof_rejected");

        // An environment error straddling two reads and later evicted from
        // both windows must still override a source diagnostic.
        let input = format!("{}unknown module prefix\n{}", "x".repeat(2 * HALF - 5), err);
        let mut bytes = input.as_bytes();
        let captured = capture(|buf| bytes.read(&mut buf[..8192])).unwrap();
        assert_eq!(classify(&captured), "environment");
    }

    #[test]
    fn untruncated_output_is_exact_even_across_utf8_boundaries() {
        for input in [
            String::new(),
            "a\r\n公理\n".into(),
            format!("{}∀{}", "x".repeat(HALF - 1), "y".repeat(HALF - 2)),
        ] {
            let mut bytes = input.as_bytes();
            assert_eq!(capture(|buf| bytes.read(buf)).unwrap(), input);
        }
    }

    #[test]
    fn reader_retries_interrupts_and_propagates_io_failures() {
        let mut interrupted = true;
        let mut bytes = &b"\xff\nDemo.lean:1:1: error: mismatch"[..];
        let output = capture(|buf| {
            if std::mem::take(&mut interrupted) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            bytes.read(buf)
        })
        .unwrap();
        assert!(output.ends_with("\nDemo.lean:1:1: error: mismatch"));
        let error = capture(|_| Err(io::ErrorKind::BrokenPipe.into())).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn compile_timeout_still_kills_and_reaps_child() {
        assert!(run(&mut child("sleep"), Duration::from_millis(200))
            .unwrap()
            .is_none());
    }

    #[test]
    fn inherited_writer_cannot_hold_up_cleanup() {
        let (pipe, writer) = io::pipe().unwrap();
        let deadline = Deadline::default();
        let end = *deadline.get_or_init(|| Instant::now() + EOF_GRACE);
        let reader = thread::spawn(move || drain(pipe, deadline));
        // Model an inherited writer, with a finite failsafe even on regression.
        let (release, held) = std::sync::mpsc::channel();
        let holder = thread::spawn(move || {
            let _ = held.recv_timeout(Duration::from_secs(5));
            drop(writer);
        });
        let result = finish(reader, end);
        let _ = release.send(());
        holder.join().unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }
}
