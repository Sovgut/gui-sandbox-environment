//! Copying in bulk without getting in the way: paced, at low priority, with
//! progress and a way to stop.

use std::fs::File;
use std::io::{self, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};

/// A send that [`Request::CancelTransfer`](gse_protocol::Request) stopped,
/// with how many of its files went in whole.
#[derive(Debug)]
pub struct Stopped {
    pub copied: usize,
}

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "stopped after {} file(s)", self.copied)
    }
}

impl std::error::Error for Stopped {}

/// What a stopping [`Counted`] reads fail with.
#[derive(Debug)]
struct StopRead;

impl std::fmt::Display for StopRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("stopped")
    }
}

impl std::error::Error for StopRead {}

/// Whether `error` is a read that a stop ended.
pub fn is_stopped(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.downcast_ref::<StopRead>().is_some())
}

/// How much a copy writes before it waits for that part to be on disk.
pub const PACE: u64 = 32 << 20;

/// Copies `from` into `to` without piling up unwritten data: every
/// [`PACE`] it waits until what it wrote is on disk. A bulk copy into the
/// page cache otherwise leaves gigabytes for the kernel to flush at once,
/// and on btrfs every program that touches the disk waits for that flush.
pub fn paced_copy(from: &mut impl io::Read, to: &mut File) -> io::Result<u64> {
    let mut buffer = vec![0; 1 << 20];
    let mut written = 0_u64;
    let mut paced = 0_u64;
    loop {
        let read = match from.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        to.write_all(&buffer[..read])?;
        written += read as u64;
        if written - paced >= PACE {
            to.sync_data()?;
            paced = written;
        }
    }
    Ok(written)
}

/// Lowers the calling thread's I/O and CPU priority, so a bulk copy waits
/// for everything else on the machine: the best-effort I/O class at its
/// lowest level (through `ionice`, since `ioprio_set` has no safe binding),
/// and nice 10. The thread of a connection ends with it. Failing to only
/// costs the courtesy.
pub fn yield_to_others() {
    let thread = rustix::thread::gettid();
    rustix::process::setpriority_process(Some(thread), 10).ok();
    std::process::Command::new("ionice")
        .args([
            "-c",
            "2",
            "-n",
            "7",
            "-p",
            &thread.as_raw_nonzero().to_string(),
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .ok();
}

/// A reader that tells `copied` how many bytes each read gave, and fails
/// with a stop once its `stop` flag is up.
pub struct Counted<'a, R> {
    inner: R,
    copied: &'a mut dyn FnMut(u64),
    stop: Option<&'a AtomicBool>,
}

impl<'a, R> Counted<'a, R> {
    pub fn new(inner: R, copied: &'a mut dyn FnMut(u64)) -> Self {
        Self {
            inner,
            copied,
            stop: None,
        }
    }

    /// Fails the next read once `stop` is up.
    pub fn stopping(mut self, stop: &'a AtomicBool) -> Self {
        self.stop = Some(stop);
        self
    }
}

impl<R: io::Read> io::Read for Counted<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.stop.is_some_and(|stop| stop.load(Ordering::SeqCst)) {
            return Err(io::Error::other(StopRead));
        }
        let read = self.inner.read(buffer)?;
        (self.copied)(read as u64);
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paced_copy_copies_everything() {
        let dir = tempfile::tempdir().unwrap();
        let size = usize::try_from(PACE * 2).unwrap() + 12345;
        let data: Vec<u8> = (0..size).map(|i| u8::try_from(i % 251).unwrap()).collect();
        let to = dir.path().join("copy");
        let mut out = File::create(&to).unwrap();
        assert_eq!(
            paced_copy(&mut data.as_slice(), &mut out).unwrap(),
            data.len() as u64
        );
        assert_eq!(std::fs::read(&to).unwrap(), data);
    }
}
