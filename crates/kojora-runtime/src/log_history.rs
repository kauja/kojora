use super::{
    check_launch_cancellation, create_private_file, create_run_dir, ensure_private_log_root,
    CancellationToken, CANCELLATION_POLL_INTERVAL, MAX_OUTPUT_LOG_BYTES, RETAINED_OUTPUT_LOG_BYTES,
};
use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::thread;

const MAX_HISTORY_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_HISTORY_ENTRIES: usize = 16 * 1024;
const MAX_HISTORY_DEPTH: u8 = 8;
// Two full logs, two replacement files, and space for appended chunks and events.
const RUN_BYTES: u64 = 2 * (MAX_OUTPUT_LOG_BYTES + RETAINED_OUTPUT_LOG_BYTES) + 1024 * 1024;
const RUN_ENTRIES: usize = 8;

pub(super) struct LogDirectoryLock(File);

impl LogDirectoryLock {
    fn acquire(path: &Path, cancellation: Option<&CancellationToken>) -> io::Result<Self> {
        let file = open_directory_lock(path, true)?;
        if cancellation.is_some() {
            loop {
                check_launch_cancellation(cancellation)?;
                match file.try_lock() {
                    Ok(()) => break,
                    Err(TryLockError::WouldBlock) => thread::sleep(CANCELLATION_POLL_INTERVAL),
                    Err(TryLockError::Error(error)) => return Err(error),
                }
            }
        } else {
            file.lock()?;
        }
        Ok(Self(file))
    }
}

impl Drop for LogDirectoryLock {
    fn drop(&mut self) {
        // A concurrent fork can keep the file description open until exec.
        if let Err(error) = self.0.unlock() {
            eprintln!("could not release log directory lock ({error})");
        }
    }
}

pub(super) fn reserve_run(
    history: &Path,
    log_root: &Path,
    cancellation: Option<&CancellationToken>,
) -> io::Result<(PathBuf, File, LogDirectoryLock)> {
    let relative = log_root
        .strip_prefix(history)
        .map_err(|_| invalid_history_path())?;
    let mut components = relative.components();
    if !matches!(components.next(), None | Some(Component::Normal(_)))
        || components.next().is_some()
    {
        return Err(invalid_history_path());
    }

    ensure_private_log_root(history)?;
    let _admission = LogDirectoryLock::acquire(history, cancellation)?;
    let mut budget = HistoryBudget {
        bytes: MAX_HISTORY_BYTES - RUN_BYTES,
        entries: MAX_HISTORY_ENTRIES - RUN_ENTRIES,
    };
    budget.scan(history, 0)?;

    check_launch_cancellation(cancellation)?;
    ensure_private_log_root(log_root)?;
    let run_dir = create_run_dir(log_root)?;
    let events = create_private_file(&run_dir.join("events.jsonl"))?;
    let reservation = LogDirectoryLock::acquire(&run_dir, None)?;
    Ok((run_dir, events, reservation))
}

fn invalid_history_path() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "run log directory must be the history directory or its immediate child",
    )
}

struct HistoryBudget {
    bytes: u64,
    entries: usize,
}

impl HistoryBudget {
    fn charge(&mut self, bytes: u64, entries: usize) -> io::Result<()> {
        self.bytes = self.bytes.checked_sub(bytes).ok_or_else(history_full)?;
        self.entries = self.entries.checked_sub(entries).ok_or_else(history_full)?;
        Ok(())
    }

    fn scan(&mut self, directory: &Path, depth: u8) -> io::Result<()> {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            self.charge(0, 1)?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                let path = entry.path();
                if run_is_active(&path)? {
                    // An active run can still grow or have an unpublished replacement.
                    self.charge(RUN_BYTES, RUN_ENTRIES - 1)?;
                } else if depth == MAX_HISTORY_DEPTH {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "run log history directory is nested too deeply",
                    ));
                } else {
                    self.scan(&path, depth + 1)?;
                }
            } else if kind.is_file() {
                self.charge(entry.metadata()?.len(), 0)?;
            }
        }
        Ok(())
    }
}

fn history_full() -> io::Error {
    io::Error::new(
        io::ErrorKind::StorageFull,
        "run log history has no space for a new run (1 GiB or 16384 entries)",
    )
}

fn run_is_active(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path.join("events.jsonl")) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    let reservation = match open_directory_lock(path, false) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    match reservation.try_lock() {
        Ok(()) => {
            reservation.unlock()?;
            Ok(false)
        }
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

#[cfg(unix)]
fn open_directory_lock(path: &Path, _create: bool) -> io::Result<File> {
    File::open(path)
}

#[cfg(not(unix))]
fn open_directory_lock(path: &Path, create: bool) -> io::Result<File> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .open(path.join(".kojora-log-lock"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{tests::test_root, Executor, IsolatedExecutor, LocalExecutor, RunSpec};
    use std::sync::{mpsc, Barrier};
    use std::time::Duration;

    #[test]
    fn full_history_preserves_old_logs_and_refuses_to_start_the_child() -> io::Result<()> {
        let history = test_root("full-log-history")?;
        let previous = history.join("legacy");
        ensure_private_log_root(&previous)?;
        let previous_log = previous.join("stdout.log");
        let original_size = MAX_HISTORY_BYTES - RUN_BYTES + 1;
        create_private_file(&previous_log)?.set_len(original_size)?;
        let spec = RunSpec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), ": > started".into()],
            cwd: history.clone(),
            log_root: history.clone(),
        };

        let result = LocalExecutor::default().run(&spec);
        assert_eq!(
            result.err().map(|error| error.kind()),
            Some(io::ErrorKind::StorageFull)
        );
        assert!(!history.join("started").exists());
        assert_eq!(fs::metadata(&previous_log)?.len(), original_size);
        assert_eq!(
            fs::read_dir(&history)?
                .collect::<io::Result<Vec<_>>>()?
                .len(),
            1
        );

        fs::remove_dir_all(previous)?;
        let outcome = LocalExecutor::default().run(&spec)?;
        assert!(outcome.success);
        assert!(history.join("started").exists());
        fs::remove_dir_all(history)
    }

    #[test]
    fn cancellation_returns_while_another_run_holds_the_history_lock() -> io::Result<()> {
        let history = test_root("cancel-log-admission")?;
        ensure_private_log_root(&history)?;
        let held = LogDirectoryLock::acquire(&history, None)?;
        let spec = RunSpec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), ": > launched".into()],
            cwd: history.clone(),
            log_root: history.clone(),
        };
        let token = CancellationToken::default();
        let (starting, ready) = mpsc::channel();
        let (finished, result) = mpsc::channel();

        let (started, before_cancel, after_cancel) = thread::scope(|scope| -> io::Result<_> {
            let run = scope.spawn(|| -> io::Result<()> {
                starting.send(()).map_err(io::Error::other)?;
                let outcome = LocalExecutor::default().run_isolated_cancellable(&spec, &[], &token);
                finished.send(outcome).map_err(io::Error::other)
            });

            let started = ready.recv_timeout(Duration::from_secs(2));
            let before_cancel = result.recv_timeout(Duration::from_millis(100));
            token.cancel();
            let after_cancel = result.recv_timeout(Duration::from_secs(1));
            drop(held);
            run.join()
                .map_err(|_| io::Error::other("reservation thread panicked"))??;
            Ok((started, before_cancel, after_cancel))
        })?;
        let history_was_empty = fs::read_dir(&history)?.next().transpose()?.is_none();
        let retry = LocalExecutor::default().run(&spec);
        let retry_launched = history.join("launched").is_file();
        fs::remove_dir_all(history)?;

        started.map_err(io::Error::other)?;
        assert!(matches!(
            before_cancel,
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        assert_eq!(
            after_cancel
                .map_err(io::Error::other)?
                .err()
                .map(|error| error.kind()),
            Some(io::ErrorKind::Interrupted)
        );
        assert!(history_was_empty);
        assert!(retry?.success && retry_launched);
        Ok(())
    }

    #[test]
    fn sibling_roots_share_capacity_until_a_run_releases_its_reservation() -> io::Result<()> {
        let history = test_root("log-history-reservations")?;
        ensure_private_log_root(&history)?;
        create_private_file(&history.join("old-output"))?.set_len(MAX_HISTORY_BYTES - RUN_BYTES)?;
        let barrier = Barrier::new(2);
        let attempt = |name| {
            barrier.wait();
            let result = reserve_run(&history, &history.join(name), None);
            barrier.wait();
            result
        };
        let (first, second) = thread::scope(|scope| -> io::Result<_> {
            let first = scope.spawn(|| attempt("task-1"));
            let second = scope.spawn(|| attempt("task-2"));
            Ok((
                first
                    .join()
                    .map_err(|_| io::Error::other("first reservation thread panicked"))?,
                second
                    .join()
                    .map_err(|_| io::Error::other("second reservation thread panicked"))?,
            ))
        })?;
        let (active, refused) = match (first, second) {
            (Ok(active), Err(refused)) | (Err(refused), Ok(active)) => (active, refused),
            _ => return Err(io::Error::other("exactly one reservation should succeed")),
        };
        assert_eq!(refused.kind(), io::ErrorKind::StorageFull);
        assert_eq!(
            fs::read_dir(&history)?
                .collect::<io::Result<Vec<_>>>()?
                .len(),
            2
        );
        let inherited = active.2 .0.try_clone()?;
        drop(active);
        let retried = reserve_run(&history, &history.join("task-3"), None)?;
        drop(retried);
        drop(inherited);
        fs::remove_dir_all(history)
    }

    #[test]
    fn history_scan_rejects_too_many_entries_without_following_symlinks() -> io::Result<()> {
        let history = test_root("log-history-entries")?;
        let outside = test_root("log-history-outside")?;
        ensure_private_log_root(&history)?;
        ensure_private_log_root(&outside)?;
        create_private_file(&outside.join("large-log"))?.set_len(MAX_HISTORY_BYTES)?;
        std::os::unix::fs::symlink(&outside, history.join("linked"))?;
        create_private_file(&history.join("log"))?;
        let mut budget = HistoryBudget {
            bytes: 0,
            entries: 2,
        };
        budget.scan(&history, 0)?;
        assert_eq!(budget.entries, 0);

        create_private_file(&history.join("extra"))?;
        let mut budget = HistoryBudget {
            bytes: 0,
            entries: 2,
        };
        assert_eq!(
            budget.scan(&history, 0).err().map(|error| error.kind()),
            Some(io::ErrorKind::StorageFull)
        );
        fs::remove_dir_all(history)?;
        fs::remove_dir_all(outside)
    }
}
