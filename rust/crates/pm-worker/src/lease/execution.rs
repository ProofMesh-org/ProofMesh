//! Coordinate a blocking executor with a separately timed lease watchdog.
use super::{Error, Lease, State};
use crate::transport::Host;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

impl Host {
    /// Run a trusted local operation under an existing personal lease. The
    /// operation must honor the flag (as pm_executor does). No job source is
    /// executed automatically and no completion is sent here.
    pub fn supervise<T: Send>(
        &self,
        lease: &mut Lease,
        stop: &AtomicBool,
        execute: impl FnOnce(&AtomicBool) -> T + Send,
    ) -> Result<T, Error> {
        self.restore_completion(lease)?;
        supervise(lease, stop, execute, |l| self.renew(l))
    }
}

pub(super) fn supervise<T: Send>(
    lease: &mut Lease,
    stop: &AtomicBool,
    execute: impl FnOnce(&AtomicBool) -> T + Send,
    mut renew: impl FnMut(&mut Lease) -> Result<(), Error>,
) -> Result<T, Error> {
    let now = Instant::now();
    if stop.load(Ordering::Acquire) {
        lease.cancel();
    }
    if lease.state(now) != State::Running {
        return Err(Error::NotReady);
    }
    let mut wait = (lease.deadline.duration_since(now) / 3).max(Duration::from_millis(10));
    let deadline = Mutex::new(lease.deadline);
    let cancel = AtomicBool::new(false);
    let (done_tx, done_rx) = mpsc::channel();
    thread::scope(|scope| {
        let (exit_tx, exit_rx) = mpsc::channel();
        // A transport timeout may exceed the lease. This thread never waits for HTTP.
        let watchdog = scope.spawn(|| {
            let exit_rx = exit_rx;
            loop {
                let left = deadline
                    .lock()
                    .unwrap()
                    .saturating_duration_since(Instant::now());
                if left.is_zero() || stop.load(Ordering::Acquire) {
                    cancel.store(true, Ordering::Release);
                    break;
                }
                match exit_rx.recv_timeout(left.min(Duration::from_millis(20))) {
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        cancel.store(true, Ordering::Release);
                        break;
                    }
                    Ok(()) => break,
                }
            }
        });
        let flag = &cancel;
        let worker = scope.spawn(move || {
            let value = execute(flag);
            let _ = done_tx.send(());
            value
        });
        while let Err(mpsc::RecvTimeoutError::Timeout) = done_rx.recv_timeout(wait) {
            if cancel.load(Ordering::Acquire) || lease.state(Instant::now()) != State::Running {
                break;
            }
            let result = renew(lease);
            if result.is_ok() {
                *deadline.lock().unwrap() = lease.deadline;
            }
            let now = Instant::now();
            if lease.state(now) != State::Running || cancel.load(Ordering::Acquire) {
                cancel.store(true, Ordering::Release);
                break;
            }
            let remaining = lease.deadline.saturating_duration_since(now);
            wait = if result.is_ok() {
                (remaining / 3).max(Duration::from_millis(10))
            } else {
                (remaining / 2)
                    .min(Duration::from_secs(1))
                    .max(Duration::from_millis(10))
            };
        }
        let value = worker.join();
        let _ = exit_tx.send(());
        watchdog.join().unwrap();
        if stop.load(Ordering::Acquire)
            || cancel.load(Ordering::Acquire)
            || lease.state(Instant::now()) != State::Running
        {
            lease.cancel();
            return Err(Error::NotReady);
        }
        value.map_err(|_| {
            lease.cancel();
            Error::NotReady
        })
    })
}
