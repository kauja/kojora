//! Minimal, synchronous, headless command execution for trusted callers.
//! This is not an agent adapter, daemon, sandbox, or resource controller.

mod log_history;

use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use rustix::process::{kill_process_group, Pid, Signal};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::process::CommandExt;

const MAX_OUTPUT_LOG_BYTES: u64 = 8 * 1024 * 1024;
const RETAINED_OUTPUT_LOG_BYTES: u64 = MAX_OUTPUT_LOG_BYTES / 2;
const CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(40);

/// A thread-safe, cloneable cancellation request. No PID is exposed to the UI.
#[derive(Debug, Default, Clone)]
pub struct CancellationToken(Arc<AtomicBool>);

impl CancellationToken {
    /// A cancellation request is idempotent and safe from another thread.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    /// Only the owner coordinating a completed execution may clear this token.
    pub fn reset(&self) {
        self.0.store(false, Ordering::Release);
    }
}

fn check_launch_cancellation(cancellation: Option<&CancellationToken>) -> io::Result<()> {
    if cancellation.is_some_and(CancellationToken::is_cancelled) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "command cancelled before launch",
        ));
    }
    Ok(())
}

/// Run a trusted command with no standard input or output. On Unix,
/// cancellation terminates the command's dedicated process group.
pub fn quiet_status_cancellable(
    command: &mut Command,
    cancellation: &CancellationToken,
) -> io::Result<ExitStatus> {
    let interrupted = || io::Error::new(io::ErrorKind::Interrupted, "command cancelled");
    if cancellation.is_cancelled() {
        return Err(interrupted());
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn()?;
    let (status, cancelled) = wait_child(&mut child, Some(cancellation), || true)?;
    if cancelled && !status.success() {
        return Err(interrupted());
    }
    Ok(status)
}

/// Per-process Unix RLIMIT ceilings. These are not host-wide RSS or CPU
/// quotas: RLIMIT_AS caps virtual address space and RLIMIT_CPU caps CPU
/// seconds per process (not summed across descendants).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ProcessLimits {
    pub address_space_mib: Option<u64>,
    pub cpu_seconds: Option<u64>,
}

impl ProcessLimits {
    pub fn validate(self) -> io::Result<()> {
        if self.address_space_mib == Some(0) || self.cpu_seconds == Some(0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "resource limits must be positive",
            ));
        }
        #[cfg(not(unix))]
        if self.address_space_mib.is_some() || self.cpu_seconds.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "process limits require Unix",
            ));
        }
        // Reject values that would become the kernel's unlimited sentinel
        // or fall outside the platform's resource-limit representation.
        #[cfg(unix)]
        if let Some(mib) = self.address_space_mib {
            let bytes = mib.checked_mul(1024 * 1024).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "memory limit overflow")
            })?;
            if u128::from(bytes) >= u128::from(libc::RLIM_INFINITY) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "memory limit too large",
                ));
            }
        }
        #[cfg(unix)]
        if let Some(seconds) = self.cpu_seconds {
            if u128::from(seconds) >= u128::from(libc::RLIM_INFINITY) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "CPU limit too large",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct RunSpec {
    /// Executable chosen explicitly by a trusted caller. Never shell-expanded.
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    pub log_root: PathBuf,
}

#[derive(Debug)]
pub struct RunOutcome {
    pub run_dir: PathBuf,
    pub exit_code: Option<i32>,
    pub success: bool,
    /// Set only when the executor received a cancellation request while the child was alive.
    pub cancelled: bool,
    pub duration: Duration,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
}

/// Internal Rust extension point; not the stable external plugin ABI.
pub trait Executor {
    fn run(&self, spec: &RunSpec) -> io::Result<RunOutcome>;
}

#[derive(Debug, Default)]
pub struct LocalExecutor<'a> {
    log_history: Option<&'a Path>,
}

impl<'a> LocalExecutor<'a> {
    /// Share a history budget across log roots directly beneath this directory.
    pub fn with_log_history(directory: &'a Path) -> Self {
        Self {
            log_history: Some(directory),
        }
    }
}

/// Executor variant that explicitly clears inherited environment variables.
pub trait IsolatedExecutor {
    fn run_isolated(
        &self,
        spec: &RunSpec,
        environment: &[(OsString, OsString)],
    ) -> io::Result<RunOutcome>;

    /// Fail closed if an executor cannot stop its process tree.
    /// Never silently run a non-cancellable agent under a cancellable API.
    fn run_isolated_cancellable(
        &self,
        _spec: &RunSpec,
        _environment: &[(OsString, OsString)],
        _token: &CancellationToken,
    ) -> io::Result<RunOutcome> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "executor does not implement cancellable process execution",
        ))
    }

    /// A worker with explicit resource ceilings must reject executors that
    /// cannot enforce them instead of silently running without limits.
    fn run_isolated_limited(
        &self,
        _spec: &RunSpec,
        _environment: &[(OsString, OsString)],
        _token: &CancellationToken,
        _limits: ProcessLimits,
    ) -> io::Result<RunOutcome> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "executor does not enforce resource limits",
        ))
    }
}

impl LocalExecutor<'_> {
    fn execute(
        &self,
        spec: &RunSpec,
        environment: Option<&[(OsString, OsString)]>,
        cancellation: Option<&CancellationToken>,
        limits: ProcessLimits,
    ) -> io::Result<RunOutcome> {
        limits.validate()?;
        check_launch_cancellation(cancellation)?;
        let history = self.log_history.unwrap_or(&spec.log_root);
        let (run_dir, mut events, _reservation) =
            log_history::reserve_run(history, &spec.log_root, cancellation)?;
        let stdout_log = OutputLog::create(run_dir.join("stdout.log"))?;
        let stderr_log = OutputLog::create(run_dir.join("stderr.log"))?;
        let timestamp = unix_ms()?;
        let started = Instant::now();
        let mut command = Command::new(&spec.program);
        command
            .args(&spec.args)
            .current_dir(&spec.cwd)
            .stdin(if environment.is_some() {
                Stdio::null()
            } else {
                Stdio::inherit()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        if cancellation.is_some() {
            // A new process group lets cancellation reach descendants too.
            command.process_group(0);
        }
        #[cfg(unix)]
        rune_rlimits::apply(
            &mut command,
            &rune_rlimits::Limits {
                memory_mb: limits.address_space_mib,
                cpu_seconds: limits.cpu_seconds,
                ..Default::default()
            },
        );
        if let Some(variables) = environment {
            command.env_clear();
            command.envs(variables.iter().cloned());
        }
        thread::scope(|scope| {
            let (stdout_tx, stdout_rx) = mpsc::sync_channel(1);
            let (stderr_tx, stderr_rx) = mpsc::sync_channel(1);
            // The channels are created inside the scope so an early return closes
            // them before the scope joins any drain that was already started.
            let spawned = (|| {
                let stdout_thread = thread::Builder::new()
                    .name("kojora-stdout".into())
                    .spawn_scoped(scope, move || drain_when_ready(stdout_rx, stdout_log))?;
                let stderr_thread = thread::Builder::new()
                    .name("kojora-stderr".into())
                    .spawn_scoped(scope, move || drain_when_ready(stderr_rx, stderr_log))?;
                // Log admission and drain setup can take time after the initial check.
                check_launch_cancellation(cancellation)?;
                let child = command.spawn()?;
                Ok((child, stdout_thread, stderr_thread))
            })();
            let (mut child, stdout_thread, stderr_thread) = match spawned {
                Ok(result) => result,
                Err(mut error) => {
                    let recorded = writeln!(
                        events,
                        "{{\"schema_version\":1,\"event\":\"spawn_failed\",\"time_unix_ms\":{timestamp}}}"
                    )
                    .and_then(|()| events.sync_all());
                    record_cleanup_error(&mut error, recorded, "could not record failed start");
                    return Err(error);
                }
            };

            let pid = child.id();
            let attached = (|| -> io::Result<()> {
                writeln!(
                    events,
                    "{{\"schema_version\":1,\"event\":\"started\",\"pid\":{pid},\"time_unix_ms\":{timestamp}}}"
                )?;
                events.sync_all()?;
                let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take())
                else {
                    return Err(io::Error::other(
                        "child process output pipes are unavailable",
                    ));
                };
                let stdout_attached = stdout_tx.send(stdout).is_ok();
                let stderr_attached = stderr_tx.send(stderr).is_ok();
                if stdout_attached && stderr_attached {
                    Ok(())
                } else {
                    Err(io::Error::other(
                        "log drain thread stopped before receiving output",
                    ))
                }
            })();
            drop(stdout_tx);
            drop(stderr_tx);

            let output_closed = || stdout_thread.is_finished() && stderr_thread.is_finished();
            let (status, cancelled) = match attached
                .and_then(|()| wait_child(&mut child, cancellation, output_closed))
            {
                Ok(result) => result,
                Err(mut error) => {
                    #[cfg(unix)]
                    if cancellation.is_some() {
                        record_cleanup_error(
                            &mut error,
                            kill_child_group(&child),
                            "could not stop process group",
                        );
                    }
                    record_cleanup_error(&mut error, child.kill(), "could not stop child process");
                    record_cleanup_error(
                        &mut error,
                        child.wait().map(drop),
                        "could not reap child process",
                    );
                    record_cleanup_error(
                        &mut error,
                        join_drain(stdout_thread).map(drop),
                        "could not drain stdout",
                    );
                    record_cleanup_error(
                        &mut error,
                        join_drain(stderr_thread).map(drop),
                        "could not drain stderr",
                    );
                    return Err(error);
                }
            };
            let stdout_result = join_drain(stdout_thread);
            let stderr_result = join_drain(stderr_thread);
            let duration = started.elapsed();
            let exit_code = status
                .code()
                .map_or_else(|| "null".to_owned(), |code| code.to_string());
            let truncated = |bytes: &io::Result<u64>| match bytes {
                Ok(bytes) if *bytes > MAX_OUTPUT_LOG_BYTES => "true",
                Ok(_) => "false",
                Err(_) => "null",
            };
            let stdout_truncated = truncated(&stdout_result);
            let stderr_truncated = truncated(&stderr_result);
            writeln!(
                events,
                "{{\"schema_version\":1,\"event\":\"finished\",\"exit_code\":{exit_code},\"success\":{},\"cancelled\":{cancelled},\"duration_ms\":{},\"stdout_truncated\":{stdout_truncated},\"stderr_truncated\":{stderr_truncated}}}",
                status.success() && !cancelled,
                duration.as_millis()
            )?;
            events.sync_all()?;

            Ok(RunOutcome {
                run_dir,
                exit_code: status.code(),
                success: status.success() && !cancelled,
                cancelled,
                duration,
                stdout_bytes: stdout_result?,
                stderr_bytes: stderr_result?,
            })
        })
    }
}

impl Executor for LocalExecutor<'_> {
    fn run(&self, spec: &RunSpec) -> io::Result<RunOutcome> {
        self.execute(spec, None, None, ProcessLimits::default())
    }
}

impl IsolatedExecutor for LocalExecutor<'_> {
    fn run_isolated(
        &self,
        spec: &RunSpec,
        environment: &[(OsString, OsString)],
    ) -> io::Result<RunOutcome> {
        self.execute(spec, Some(environment), None, ProcessLimits::default())
    }

    fn run_isolated_cancellable(
        &self,
        spec: &RunSpec,
        environment: &[(OsString, OsString)],
        token: &CancellationToken,
    ) -> io::Result<RunOutcome> {
        self.execute(
            spec,
            Some(environment),
            Some(token),
            ProcessLimits::default(),
        )
    }

    fn run_isolated_limited(
        &self,
        spec: &RunSpec,
        environment: &[(OsString, OsString)],
        token: &CancellationToken,
        limits: ProcessLimits,
    ) -> io::Result<RunOutcome> {
        self.execute(spec, Some(environment), Some(token), limits)
    }
}

/// Wait without blocking cancellation. On Unix, the child is started in its
/// own process group. TERM offers a brief cleanup window; KILL then ensures
/// children that ignore TERM cannot keep stdout/stderr pipes open.
fn wait_child(
    child: &mut Child,
    cancellation: Option<&CancellationToken>,
    output_closed: impl Fn() -> bool,
) -> io::Result<(ExitStatus, bool)> {
    let Some(token) = cancellation else {
        return child.wait().map(|status| (status, false));
    };
    loop {
        if token.is_cancelled() {
            #[cfg(unix)]
            {
                // Do not reap the leader between TERM and KILL: its PID cannot
                // be reused while the zombie remains un-waited, avoiding
                // accidentally signalling a different process group.
                signal_group(child, Signal::TERM)?;
                thread::sleep(Duration::from_millis(200));
                kill_child_group(child)?;
            }
            #[cfg(not(unix))]
            {
                // Windows currently stops the direct child only. The native
                // Studio build is supported on Unix desktop platforms.
                let _ = child.kill();
            }
            return child.wait().map(|status| (status, true));
        }
        // A descendant can still own a pipe after the leader exits. Keep the
        // group ID reserved and continue polling cancellation until output closes.
        if output_closed() {
            if let Some(status) = child.try_wait()? {
                return Ok((status, false));
            }
        }
        thread::sleep(CANCELLATION_POLL_INTERVAL);
    }
}

#[cfg(unix)]
/// Stop the dedicated process group of an unreaped child. The caller must reap the child.
pub fn kill_child_group(child: &Child) -> io::Result<()> {
    signal_group(child, Signal::KILL)
}

#[cfg(unix)]
fn signal_group(child: &Child, signal: Signal) -> io::Result<()> {
    let group = Pid::from_child(child);
    match kill_process_group(group, signal) {
        Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
        #[cfg(target_os = "macos")]
        Err(rustix::io::Errno::PERM) if macos_group_has_no_live_process(group) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(target_os = "macos")]
fn macos_group_has_no_live_process(group: Pid) -> bool {
    // Darwin can return EPERM if only zombies remain in a process group.
    // Check every member while the unreaped child still reserves the group ID.
    let Ok(output) = Command::new("/bin/ps")
        .args(["-A", "-o", "pgid=", "-o", "state="])
        .env_clear()
        .output()
    else {
        return false;
    };
    output.status.success()
        && !output.stdout.is_empty()
        && String::from_utf8_lossy(&output.stdout).lines().all(|line| {
            let mut fields = line.split_ascii_whitespace();
            let id = fields.next().and_then(|value| value.parse::<i32>().ok());
            match (id, fields.next()) {
                (Some(id), Some(state)) => id != group.as_raw_pid() || state.starts_with('Z'),
                _ => false,
            }
        })
}

struct OutputLog {
    file: File,
    path: PathBuf,
    retained: u64,
}

impl OutputLog {
    fn create(path: PathBuf) -> io::Result<Self> {
        let file = create_private_file(&path)?;
        Ok(Self {
            file,
            path,
            retained: 0,
        })
    }

    fn append(&mut self, chunk: &[u8]) -> io::Result<()> {
        let size = chunk.len() as u64;
        if self.retained + size <= MAX_OUTPUT_LOG_BYTES {
            self.file.write_all(chunk)?;
            self.retained += size;
            return Ok(());
        }

        // Keep an ordered suffix and give subsequent chunks room to append.
        // Existing readers keep their open file while new readers see the replacement.
        let mut source = File::open(&self.path)?;
        source.seek(SeekFrom::Start(self.retained - RETAINED_OUTPUT_LOG_BYTES))?;
        let staging = self.path.with_extension("log.next");
        let mut replacement = create_private_file(&staging)?;
        let update = (|| {
            let retained = io::copy(
                &mut source.take(RETAINED_OUTPUT_LOG_BYTES),
                &mut replacement,
            )?;
            if retained != RETAINED_OUTPUT_LOG_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "output log was shortened during rotation",
                ));
            }
            replacement.write_all(chunk)?;
            fs::rename(&staging, &self.path)
        })();
        if let Err(error) = update {
            drop(replacement);
            if let Err(cleanup) = fs::remove_file(&staging) {
                return Err(io::Error::new(
                    error.kind(),
                    format!("could not rotate output log ({error}) or remove its replacement ({cleanup})"),
                ));
            }
            return Err(error);
        }
        self.file = replacement;
        self.retained = RETAINED_OUTPUT_LOG_BYTES + size;
        Ok(())
    }
}

/// Fixed-size buffers keep log capture independent of total output volume.
/// A failed log write must not stop draining a pipe while the child is running.
fn drain_to_log(mut pipe: impl Read, mut log: OutputLog) -> io::Result<u64> {
    let mut buffer = [0_u8; 16 * 1024];
    let mut total = 0_u64;
    let mut log_error = None;
    loop {
        let count = match pipe.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        total = total.saturating_add(count as u64);
        if log_error.is_none() {
            if let Err(error) = log.append(&buffer[..count]) {
                log_error = Some(error);
            }
        }
    }
    match log_error {
        Some(error) => Err(error),
        None => Ok(total),
    }
}

fn drain_when_ready(pipe: mpsc::Receiver<impl Read>, log: OutputLog) -> io::Result<u64> {
    match pipe.recv() {
        Ok(pipe) => drain_to_log(pipe, log),
        Err(_) => Ok(0),
    }
}

fn record_cleanup_error(error: &mut io::Error, cleanup: io::Result<()>, action: &str) {
    if let Err(cleanup) = cleanup {
        *error = io::Error::new(error.kind(), format!("{error}. {action} ({cleanup})"));
    }
}

fn join_drain(handle: thread::ScopedJoinHandle<'_, io::Result<u64>>) -> io::Result<u64> {
    handle
        .join()
        .map_err(|_| io::Error::other("log drain thread panicked"))?
}

fn unix_ms() -> io::Result<u128> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_millis())
        .map_err(|_| io::Error::other("system clock is before the Unix epoch"))
}

fn create_run_dir(root: &Path) -> io::Result<PathBuf> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| io::Error::other("system clock is before the Unix epoch"))?
        .as_nanos();
    for number in 0..16 {
        let dir = root.join(format!("{now}-{}-{number}", std::process::id()));
        #[cfg(unix)]
        let created = DirBuilder::new().mode(0o700).create(&dir);
        #[cfg(not(unix))]
        let created = fs::create_dir(&dir);
        match created {
            Ok(()) => return Ok(dir),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique run directory",
    ))
}

fn ensure_private_log_root(root: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(root)?;

    #[cfg(unix)]
    {
        let metadata = fs::symlink_metadata(root)?;
        if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "run log root must be a private directory (mode 0700)",
            ));
        }
    }
    Ok(())
}

fn create_private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    pub(super) fn test_root(name: &str) -> io::Result<PathBuf> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        Ok(std::env::temp_dir().join(format!("kojora-test-{name}-{now}-{}", std::process::id())))
    }

    fn request(root: &Path, script: &str) -> io::Result<RunSpec> {
        Ok(RunSpec {
            program: OsString::from("sh"),
            args: vec![OsString::from("-c"), OsString::from(script)],
            cwd: std::env::current_dir()?,
            log_root: root.to_owned(),
        })
    }

    #[test]
    fn captures_output_and_exit_status() -> io::Result<()> {
        let root = test_root("output")?;
        let outcome = LocalExecutor::default().run(&request(
            &root,
            "printf 'hello'; printf 'error' >&2; exit 7",
        )?)?;
        assert_eq!(outcome.exit_code, Some(7));
        assert!(!outcome.success);
        assert_eq!(outcome.stdout_bytes, 5);
        assert_eq!(outcome.stderr_bytes, 5);
        assert_eq!(fs::read(outcome.run_dir.join("stdout.log"))?, b"hello");
        assert_eq!(fs::read(outcome.run_dir.join("stderr.log"))?, b"error");
        let events = fs::read_to_string(outcome.run_dir.join("events.jsonl"))?;
        assert!(events.contains("\"event\":\"started\""));
        assert!(events.contains("\"event\":\"finished\""));
        assert!(events.contains("\"exit_code\":7"));
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn caps_output_logs_without_losing_recent_bytes_or_exit_status() -> io::Result<()> {
        let root = test_root("bounded-output")?;
        let limit = MAX_OUTPUT_LOG_BYTES;
        let script = format!(
            "head -c {limit} /dev/zero && printf x && \
             head -c {limit} /dev/zero >&2 && exit 7"
        );
        let outcome = LocalExecutor::default().run(&request(&root, &script)?)?;
        let stdout = fs::read(outcome.run_dir.join("stdout.log"))?;
        let stderr = fs::read(outcome.run_dir.join("stderr.log"))?;
        let events = fs::read_to_string(outcome.run_dir.join("events.jsonl"))?;
        let run_entries = fs::read_dir(&outcome.run_dir)?.collect::<io::Result<Vec<_>>>()?;
        fs::remove_dir_all(root)?;

        assert_eq!(outcome.exit_code, Some(7));
        assert_eq!(outcome.stdout_bytes, limit + 1);
        assert_eq!(outcome.stderr_bytes, limit);
        assert!(stdout.len() as u64 <= limit, "stdout exceeded its cap");
        assert!(stdout.ends_with(b"x"));
        assert_eq!(stderr.len() as u64, limit);
        assert!(events.contains("\"stdout_truncated\":true"));
        assert!(events.contains("\"stderr_truncated\":false"));
        assert_eq!(run_entries.len(), 3, "temporary log files must be removed");
        Ok(())
    }

    #[test]
    fn rotating_a_log_keeps_open_readers_on_their_original_file() -> io::Result<()> {
        let root = test_root("rotating-log")?;
        ensure_private_log_root(&root)?;
        let path = root.join("stdout.log");
        let mut log = OutputLog::create(path.clone())?;
        let chunk = [b'a'; 16 * 1024];
        for _ in 0..(MAX_OUTPUT_LOG_BYTES / chunk.len() as u64) {
            log.append(&chunk)?;
        }
        let mut original = File::open(&path)?;
        original.seek(SeekFrom::End(-1))?;
        log.append(b"b")?;

        let mut previous_tail = [0];
        original.read_exact(&mut previous_tail)?;
        assert_eq!(&previous_tail, b"a");
        assert_eq!(original.metadata()?.len(), MAX_OUTPUT_LOG_BYTES);
        let current = fs::read(&path)?;
        assert_eq!(current.len() as u64, RETAINED_OUTPUT_LOG_BYTES + 1);
        assert!(current.ends_with(b"ab"));
        drop(original);
        drop(log);
        fs::remove_dir_all(root)
    }

    #[test]
    fn rotation_error_still_drains_input_and_preserves_the_existing_files() -> io::Result<()> {
        let root = test_root("rotation-error")?;
        ensure_private_log_root(&root)?;
        let path = root.join("stdout.log");
        let log = OutputLog::create(path.clone())?;
        let staging = path.with_extension("log.next");
        create_private_file(&staging)?.write_all(b"existing")?;
        let mut pipe = io::repeat(b'a').take(MAX_OUTPUT_LOG_BYTES + 32 * 1024);
        let result = drain_to_log(&mut pipe, log);

        assert_eq!(
            result.err().map(|error| error.kind()),
            Some(io::ErrorKind::AlreadyExists)
        );
        assert_eq!(pipe.limit(), 0);
        assert_eq!(fs::metadata(path)?.len(), MAX_OUTPUT_LOG_BYTES);
        assert_eq!(fs::read(staging)?, b"existing");
        fs::remove_dir_all(root)
    }

    #[test]
    fn forwards_arguments_as_literals() -> io::Result<()> {
        let root = test_root("literal")?;
        let mut spec = request(&root, "printf '%s' \"$1\"")?;
        spec.args.push(OsString::from("ignored-zero"));
        spec.args
            .push(OsStr::new("one; echo INJECTED").to_os_string());
        let outcome = LocalExecutor::default().run(&spec)?;
        assert!(outcome.success);
        assert_eq!(
            fs::read(outcome.run_dir.join("stdout.log"))?,
            b"one; echo INJECTED"
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn rejects_public_log_root() -> io::Result<()> {
        let root = test_root("mode")?;
        fs::create_dir(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755))?;
        let result = LocalExecutor::default().run(&request(&root, "true")?);
        assert_eq!(
            result.err().map(|error| error.kind()),
            Some(io::ErrorKind::PermissionDenied)
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn isolated_runner_does_not_inherit_environment() -> io::Result<()> {
        let root = test_root("isolated")?;
        let mut spec = request(
            &root,
            "printf '%s' \"${HOME:-missing}:${KOJORA_TEST_VALUE:-missing}\"",
        )?;
        spec.program = OsString::from("/bin/sh");
        let outcome = LocalExecutor::default().run_isolated(
            &spec,
            &[(
                OsString::from("KOJORA_TEST_VALUE"),
                OsString::from("present"),
            )],
        )?;
        assert!(outcome.success);
        assert_eq!(
            fs::read(outcome.run_dir.join("stdout.log"))?,
            b"missing:present"
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn pre_cancelled_run_does_not_create_logs_or_try_to_launch() -> io::Result<()> {
        let root = test_root("cancel-before-launch")?;
        let mut request = request(&root, "")?;
        request.program = root.join("never-started").into_os_string();
        let token = CancellationToken::default();
        token.cancel();

        let result = LocalExecutor::default().run_isolated_cancellable(&request, &[], &token);
        let logs_created = root.exists();
        if logs_created {
            fs::remove_dir_all(root)?;
        }
        assert_eq!(
            result.err().map(|error| error.kind()),
            Some(io::ErrorKind::Interrupted)
        );
        assert!(!logs_created);
        Ok(())
    }

    #[test]
    fn cancellation_terminates_process_group_and_journals_outcome() -> io::Result<()> {
        let root = test_root("cancellation")?;
        let token = CancellationToken::default();
        let request = request(&root, "trap '' TERM; sleep 15 & wait")?;
        let copy = token.clone();
        let start = Instant::now();
        let worker = thread::spawn(move || {
            LocalExecutor::default().run_isolated_cancellable(&request, &[], &copy)
        });
        thread::sleep(Duration::from_millis(250));
        token.cancel();
        let outcome = worker
            .join()
            .map_err(|_| io::Error::other("cancellation worker panicked"))??;
        assert!(outcome.cancelled);
        assert!(!outcome.success);
        assert!(start.elapsed() < Duration::from_secs(5));
        let events = fs::read_to_string(outcome.run_dir.join("events.jsonl"))?;
        assert!(events.contains("\"cancelled\":true"));
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn cancellation_stops_descendants_after_the_leader_exits() -> io::Result<()> {
        let root = test_root("cancel-after-leader-exit")?;
        let ready = root.join("ready");
        let mut request = request(&root, "/bin/sleep 5 & : > \"$1\"; exit 0")?;
        request
            .args
            .extend([OsString::from("test"), ready.clone().into_os_string()]);
        let token = CancellationToken::default();
        let copy = token.clone();
        let worker = thread::spawn(move || {
            LocalExecutor::default().run_isolated_cancellable(&request, &[], &copy)
        });
        let startup = Instant::now();
        while !ready.exists() && startup.elapsed() < Duration::from_secs(3) {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(ready.exists());
        thread::sleep(Duration::from_millis(250));
        token.cancel();
        let outcome = worker
            .join()
            .map_err(|_| io::Error::other("cancellation worker panicked"))??;
        fs::remove_dir_all(root)?;
        assert_eq!(outcome.exit_code, Some(0));
        assert!(outcome.cancelled);
        assert!(!outcome.success);
        Ok(())
    }

    #[test]
    fn finished_process_is_not_marked_cancelled() -> io::Result<()> {
        let root = test_root("not-cancelled")?;
        let token = CancellationToken::default();
        let outcome = LocalExecutor::default().run_isolated_cancellable(
            &request(&root, "printf ok")?,
            &[],
            &token,
        )?;
        assert!(outcome.success);
        assert!(!outcome.cancelled);
        assert_eq!(fs::read(outcome.run_dir.join("stdout.log"))?, b"ok");
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn resource_limits_validate_without_executing_untrusted_code() {
        assert!(ProcessLimits {
            address_space_mib: Some(0),
            cpu_seconds: None
        }
        .validate()
        .is_err());
        assert!(ProcessLimits {
            address_space_mib: Some(u64::MAX),
            cpu_seconds: None
        }
        .validate()
        .is_err());
        assert!(ProcessLimits {
            address_space_mib: None,
            cpu_seconds: Some(u64::MAX),
        }
        .validate()
        .is_err());
        assert!(ProcessLimits {
            address_space_mib: Some(512),
            cpu_seconds: Some(10)
        }
        .validate()
        .is_ok());
    }

    #[test]
    fn limited_executor_still_captures_output() -> io::Result<()> {
        let root = test_root("limit")?;
        let token = CancellationToken::default();
        let script = if cfg!(target_os = "linux") {
            r#"test "$(ulimit -Sv)" = 262144 && test "$(ulimit -Hv)" = 262144 &&
               test "$(ulimit -St)" = 10 && test "$(ulimit -Ht)" = 10 && printf bounded"#
        } else {
            r#"test "$(ulimit -St)" = 10 && test "$(ulimit -Ht)" = 10 && printf bounded"#
        };
        let outcome = LocalExecutor::default().run_isolated_limited(
            &request(&root, script)?,
            &[],
            &token,
            ProcessLimits {
                address_space_mib: cfg!(target_os = "linux").then_some(256),
                cpu_seconds: Some(10),
            },
        )?;
        assert!(outcome.success);
        assert_eq!(fs::read(outcome.run_dir.join("stdout.log"))?, b"bounded");
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn missing_command_is_recorded() -> io::Result<()> {
        let root = test_root("missing")?;
        let spec = RunSpec {
            program: OsString::from("kojora-nonexistent-program-xyz"),
            args: vec![],
            cwd: std::env::current_dir()?,
            log_root: root.clone(),
        };
        let result = LocalExecutor::default().run(&spec);
        assert_eq!(
            result.err().map(|error| error.kind()),
            Some(io::ErrorKind::NotFound)
        );
        let run_dir = fs::read_dir(&root)?
            .next()
            .ok_or_else(|| io::Error::other("failed run directory is missing"))??
            .path();
        let events = fs::read_to_string(run_dir.join("events.jsonl"))?;
        assert!(events.contains("\"event\":\"spawn_failed\""));
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
