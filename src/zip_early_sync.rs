//! Experimental early synchronization of a staging ZIP file.
//!
//! This is only a performance hint: the caller must finish the ZIP writer,
//! join this helper, perform the final synchronous sync_all(), and only then
//! publish. ZIP writers can seek and backpatch data already flushed here.
use std::{
    fs::File,
    io,
    thread::{self, JoinHandle},
};

pub(crate) struct EarlySync {
    file: File,
    interval: u64,
    last_scheduled_len: u64,
    worker: Option<JoinHandle<io::Result<()>>>,
    finished: bool,
    failure: Option<SyncFailure>,
}

struct SyncFailure {
    kind: io::ErrorKind,
    os_code: Option<i32>,
    message: String,
}

impl SyncFailure {
    fn capture(error: io::Error) -> Self {
        Self {
            kind: error.kind(),
            os_code: error.raw_os_error(),
            message: error.to_string(),
        }
    }

    fn error(&self) -> io::Error {
        match self.os_code {
            Some(code) => io::Error::from_raw_os_error(code),
            None => io::Error::new(self.kind, self.message.clone()),
        }
    }
}

impl EarlySync {
    /// Create an opt-in helper over the same open staging file. No I/O worker
    /// is started until maybe_schedule detects enough newly written bytes.
    pub(crate) fn new(file: &File, interval: u64) -> io::Result<Self> {
        if interval == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "early-sync interval must be nonzero",
            ));
        }
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "early-sync requires a regular file",
            ));
        }
        Ok(Self {
            file: file.try_clone()?,
            interval,
            last_scheduled_len: metadata.len(),
            worker: None,
            finished: false,
            failure: None,
        })
    }

    /// Bookkeeping after completed ZIP merges. No waiting for a running worker,
    /// no overlapping sync tasks, and no writer flush/seek done here. File
    /// length is an approximation because the caller may buffer recent bytes.
    pub(crate) fn maybe_schedule(&mut self) -> io::Result<()> {
        self.reap(false)?;
        self.check_failure()?;
        if self.finished {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "early-sync already finished",
            ));
        }
        if self.worker.is_some() {
            return Ok(());
        }

        let len = self.file.metadata()?.len();
        if len.saturating_sub(self.last_scheduled_len) < self.interval {
            return Ok(());
        }

        // Windows duplicate file handles can share a cursor. sync_data()
        // does not use or modify that cursor and this worker never reads,
        // seeks, writes, publishes, or truncates the archive.
        let file = self.file.try_clone()?;
        match thread::Builder::new()
            .name("pinezip-early-sync".into())
            .spawn(move || file.sync_data())
        {
            Ok(worker) => {
                self.worker = Some(worker);
                self.last_scheduled_len = len;
                Ok(())
            }
            Err(error) => self.remember_failure(error),
        }
    }

    /// Join any outstanding sync and surface its failure. A successful return
    /// does NOT replace the caller's mandatory final sync_all().
    pub(crate) fn finish(&mut self) -> io::Result<()> {
        self.finished = true;
        self.reap(true)?;
        self.check_failure()
    }

    fn reap(&mut self, wait: bool) -> io::Result<()> {
        let Some(worker) = self.worker.as_ref() else {
            return Ok(());
        };
        if !wait && !worker.is_finished() {
            return Ok(());
        }
        // A join here is deliberate: the staging handle must never outlive
        // cleanup/publish because an auxiliary worker was detached.
        let worker = self.worker.take().expect("checked pending early sync");
        match worker.join() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => self.remember_failure(error),
            Err(_) => self.remember_failure(io::Error::other("early-sync worker panicked")),
        }
    }

    fn remember_failure(&mut self, error: io::Error) -> io::Result<()> {
        let failure = SyncFailure::capture(error);
        let result = failure.error();
        self.failure = Some(failure);
        Err(result)
    }

    fn check_failure(&self) -> io::Result<()> {
        match &self.failure {
            Some(failure) => Err(failure.error()),
            None => Ok(()),
        }
    }
}

impl Drop for EarlySync {
    fn drop(&mut self) {
        // Cancellation and error paths also wait for a scheduled sync; errors
        // already unwinding through the caller remain the primary error.
        let _ = self.reap(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom, Write};

    #[test]
    fn interval_schedules_at_most_one_task_and_preserves_writer_position() -> io::Result<()> {
        let mut fixture = tempfile::tempfile()?;
        let mut early = EarlySync::new(&fixture, 16)?;
        fixture.write_all(&[1; 8])?;
        early.maybe_schedule()?;
        assert!(early.worker.is_none());
        fixture.write_all(&[2; 8])?;
        early.maybe_schedule()?;
        assert!(early.worker.is_some());
        assert_eq!(early.last_scheduled_len, 16);
        early.maybe_schedule()?;
        assert_eq!(early.last_scheduled_len, 16);

        early.finish()?;
        assert!(early.worker.is_none());
        assert_eq!(fixture.stream_position()?, 16);
        assert!(early.maybe_schedule().is_err());

        // The caller must still finish, sync, and check its own writer.
        fixture.sync_all()?;
        fixture.seek(SeekFrom::Start(0))?;
        let mut bytes = [0; 16];
        fixture.read_exact(&mut bytes)?;
        assert_eq!(&bytes[..8], &[1; 8]);
        assert_eq!(&bytes[8..], &[2; 8]);
        Ok(())
    }

    #[test]
    fn zero_interval_is_rejected() -> io::Result<()> {
        let fixture = tempfile::tempfile()?;
        assert!(EarlySync::new(&fixture, 0).is_err());
        Ok(())
    }
}
