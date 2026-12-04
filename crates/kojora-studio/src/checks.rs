//! Worker-owned, bounded, durable, shared queue for trusted local checks.
//! Provider agents never choose raw shell commands or set their own limits.

use kojora_runtime::{
    CancellationToken, IsolatedExecutor, LocalExecutor, ProcessLimits, RunOutcome, RunSpec,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

const MAX_JOURNAL_BYTES: u64 = 1024 * 1024;
const MAX_RECORDS: usize = 256;
// Room for a finished timestamp, terminal status, and a short diagnostic.
const CHECK_COMPLETION_FIELDS_BYTES: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookPhase {
    Manual,
    PostEdit,
    PreMerge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckKind {
    RustFmt,
    RustClippy,
    RustTest,
    Ruff,
    Biome,
}

impl CheckKind {
    /// No shell, npx, eval, arbitrary arguments, workspace-provided scripts,
    /// or provider-selected executable paths.
    fn command(self) -> (&'static str, &'static [&'static str]) {
        match self {
            Self::RustFmt => ("cargo", &["fmt", "--all", "--", "--check"]),
            Self::RustClippy => (
                "cargo",
                &[
                    "clippy",
                    "--workspace",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                ],
            ),
            Self::RustTest => ("cargo", &["test", "--workspace"]),
            Self::Ruff => ("ruff", &["check", "."]),
            Self::Biome => ("biome", &["check", "."]),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Interrupted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckRecord {
    pub id: u64,
    pub task_id: u64,
    pub hook: HookPhase,
    pub kind: CheckKind,
    pub status: CheckStatus,
    pub created_ms: u64,
    pub finished_ms: Option<u64>,
    pub run_dir: Option<PathBuf>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CheckJournal {
    next_id: u64,
    records: Vec<CheckRecord>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    queued_worktrees: BTreeMap<u64, WorktreeIdentity>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    next_post_edit: BTreeMap<CheckKind, u64>,
}

impl Default for CheckJournal {
    fn default() -> Self {
        Self {
            next_id: 1,
            records: Vec::new(),
            queued_worktrees: BTreeMap::new(),
            next_post_edit: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CheckPolicy {
    pub enabled: bool,
    pub max_pending: usize,
    pub timeout_secs: u64,
    /// These are per-process ceilings, not aggregate RSS/CPU budgets.
    pub limits: ProcessLimits,
    /// Post-edit hooks are opt-in, configured by the trusted Worker operator.
    pub post_edit: Vec<CheckKind>,
    pub pre_merge: Vec<CheckKind>,
}

impl Default for CheckPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            max_pending: 16,
            timeout_secs: 300,
            limits: ProcessLimits::default(),
            post_edit: Vec::new(),
            pre_merge: Vec::new(),
        }
    }
}

impl CheckPolicy {
    pub fn validate(&self) -> io::Result<()> {
        if self.max_pending == 0
            || self.max_pending > 64
            || self.timeout_secs == 0
            || self.timeout_secs > 3600
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "check queue needs max_pending 1..64 and timeout 1..3600 seconds",
            ));
        }
        self.limits.validate()?;
        if !self.enabled && (!self.post_edit.is_empty() || !self.pre_merge.is_empty()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "hook recipes require explicit check enablement",
            ));
        }
        if self.enabled
            && (self.limits.address_space_mib.is_none() || self.limits.cpu_seconds.is_none())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "enabled checks require explicit virtual-memory and CPU-time ceilings",
            ));
        }
        Ok(())
    }

    fn permits(&self, hook: HookPhase, kind: CheckKind) -> bool {
        self.enabled
            && match hook {
                HookPhase::Manual => true,
                HookPhase::PostEdit => self.post_edit.contains(&kind),
                HookPhase::PreMerge => self.pre_merge.contains(&kind),
            }
    }
}

pub type CheckAdmission =
    dyn Fn() -> io::Result<Option<crate::CheckPermit>> + Send + Sync + 'static;

type CheckRunner = dyn Fn(&Path, &Path, CheckKind, &CancellationToken, &CheckPolicy) -> io::Result<RunOutcome>
    + Send
    + Sync
    + 'static;

struct Job {
    id: u64,
    workspace: PathBuf,
    #[cfg(unix)]
    opened_workspace: File,
    token: CancellationToken,
}

#[derive(PartialEq, Eq, Serialize, Deserialize, Clone, Debug)]
struct WorktreeIdentity {
    path: PathBuf,
    device: u64,
    inode: u64,
    created: SystemTime,
}

impl WorktreeIdentity {
    #[cfg(unix)]
    fn from_metadata(path: PathBuf, metadata: fs::Metadata) -> Option<Self> {
        if !metadata.is_dir() {
            return None;
        }
        Some(Self {
            path,
            device: metadata.dev(),
            inode: metadata.ino(),
            created: metadata.created().ok()?,
        })
    }
}

/// The automatic checks opted in for this run and the checkout they may use.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostEditChecks {
    kinds: Vec<CheckKind>,
    identity: Option<WorktreeIdentity>,
}

impl PostEditChecks {
    pub(crate) fn planned(kinds: &[CheckKind]) -> Option<Self> {
        (!kinds.is_empty()).then(|| Self {
            kinds: kinds.to_vec(),
            identity: None,
        })
    }

    pub(crate) fn identify_worktree(&mut self, path: &Path) {
        #[cfg(unix)]
        {
            self.identity = (|| {
                let path = fs::canonicalize(path).ok()?;
                let metadata = fs::symlink_metadata(&path).ok()?;
                WorktreeIdentity::from_metadata(path, metadata)
            })();
        }
        #[cfg(not(unix))]
        let _ = path;
    }
}

impl Job {
    fn open(id: u64, workspace: PathBuf) -> io::Result<Self> {
        let job = Self {
            id,
            #[cfg(unix)]
            opened_workspace: File::open(&workspace)?,
            workspace,
            token: CancellationToken::default(),
        };
        job.verify_workspace()?;
        Ok(job)
    }

    fn identity(&self) -> Option<WorktreeIdentity> {
        #[cfg(unix)]
        {
            WorktreeIdentity::from_metadata(
                self.workspace.clone(),
                self.opened_workspace.metadata().ok()?,
            )
        }
        #[cfg(not(unix))]
        None
    }

    fn verify_workspace(&self) -> io::Result<()> {
        let metadata = fs::symlink_metadata(&self.workspace).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("check worktree is unavailable: {error}"),
            )
        })?;
        if !metadata.file_type().is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "check worktree is no longer a real directory",
            ));
        }
        #[cfg(unix)]
        {
            let opened = self.opened_workspace.metadata()?;
            if metadata.dev() != opened.dev() || metadata.ino() != opened.ino() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "check worktree was replaced after queueing",
                ));
            }
        }
        Ok(())
    }
}

fn validate_worktree(root: &Path, task_id: u64, workspace: &Path) -> io::Result<PathBuf> {
    let worktrees = root
        .parent()
        .ok_or_else(|| io::Error::other("check root has no parent"))?
        .join("worktrees");
    crate::validate_task_worktree(&worktrees, task_id, workspace)
}

fn restore_queued_job(
    root: &Path,
    record: &CheckRecord,
    identity: &WorktreeIdentity,
    state: Option<&crate::StudioState>,
) -> Option<Job> {
    let recorded = state?.completed_edit_worktree(record.task_id).ok()?;
    let workspace = validate_worktree(root, record.task_id, recorded).ok()?;
    let job = Job::open(record.id, workspace).ok()?;
    (job.identity().as_ref()? == identity).then_some(job)
}

#[derive(Clone)]
pub struct CheckQueue {
    root: PathBuf,
    policy: CheckPolicy,
    activated_ms: u64,
    journal: Arc<Mutex<CheckJournal>>,
    observer: Arc<Mutex<()>>,
    started_at_task: Option<u64>,
    // Drop this before the job sender so a closed queue cannot start buffered work.
    _shutdown_sender: mpsc::SyncSender<()>,
    sender: mpsc::Sender<Job>,
}

struct WorkerStartup<'a> {
    state: &'a crate::StudioState,
    recovered_incomplete_runs: bool,
}

#[derive(Clone, Copy)]
struct PostEditObservation<'a> {
    next_task: u64,
    identity: Option<&'a WorktreeIdentity>,
}

impl CheckQueue {
    pub fn open(root: impl Into<PathBuf>, policy: CheckPolicy) -> io::Result<Self> {
        Self::open_with_runner(root, policy, Arc::new(execute_builtin))
    }

    /// Coordinate check execution with agent admission: a check holds an
    /// exclusive scheduler slot until its process has fully exited.
    pub fn open_with_admission(
        root: impl Into<PathBuf>,
        policy: CheckPolicy,
        admission: Arc<CheckAdmission>,
    ) -> io::Result<Self> {
        Self::open_with_runner_and_admission(
            root,
            policy,
            Arc::new(execute_builtin),
            Some(admission),
            None,
        )
    }

    #[cfg(unix)]
    pub(crate) fn open_for_worker(
        root: impl Into<PathBuf>,
        policy: CheckPolicy,
        admission: Arc<CheckAdmission>,
        state: &crate::StudioState,
        recovered_incomplete_runs: bool,
    ) -> io::Result<Self> {
        Self::open_with_runner_and_admission(
            root,
            policy,
            Arc::new(execute_builtin),
            Some(admission),
            Some(WorkerStartup {
                state,
                recovered_incomplete_runs,
            }),
        )
    }

    fn open_with_runner(
        root: impl Into<PathBuf>,
        policy: CheckPolicy,
        runner: Arc<CheckRunner>,
    ) -> io::Result<Self> {
        Self::open_with_runner_and_admission(root, policy, runner, None, None)
    }

    fn open_with_runner_and_admission(
        root: impl Into<PathBuf>,
        policy: CheckPolicy,
        runner: Arc<CheckRunner>,
        admission: Option<Arc<CheckAdmission>>,
        startup: Option<WorkerStartup<'_>>,
    ) -> io::Result<Self> {
        policy.validate()?;
        let root = root.into();
        if !root.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "check data root must be absolute",
            ));
        }
        // Do not follow an attacker-supplied symlink or change an existing
        // directory's permissions. The parent is the Studio-owned 0700 root.
        #[cfg(unix)]
        let created = fs::DirBuilder::new().mode(0o700).create(&root);
        #[cfg(not(unix))]
        let created = fs::create_dir(&root);
        match created {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let metadata = fs::symlink_metadata(&root)?;
        if !metadata.file_type().is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "checks directory must be a real private directory",
            ));
        }
        #[cfg(unix)]
        let owner = rustix::process::geteuid().as_raw();
        #[cfg(unix)]
        if metadata.uid() != owner || metadata.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "checks directory must belong to the current user (mode 0700)",
            ));
        }
        let path = root.join("checks.json");
        let mut journal: CheckJournal = match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                if !metadata.file_type().is_file() || metadata.len() > MAX_JOURNAL_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "checks journal must be a bounded regular file, not a symlink",
                    ));
                }
                #[cfg(unix)]
                if metadata.uid() != owner || metadata.permissions().mode() & 0o077 != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "checks journal must belong to the current user (mode 0600)",
                    ));
                }
                crate::metadata_file::read_json(File::open(&path)?, MAX_JOURNAL_BYTES)?
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => CheckJournal::default(),
            Err(error) => return Err(error),
        };
        crate::metadata_file::validate_ids(
            "check journal",
            journal.next_id,
            journal.records.iter().map(|record| record.id),
        )?;
        // A previously started check could still be alive after a Worker crash.
        let recovery_state = startup
            .as_ref()
            .filter(|startup| {
                !startup.recovered_incomplete_runs
                    && !journal
                        .records
                        .iter()
                        .any(|record| record.status == CheckStatus::Running)
            })
            .map(|startup| startup.state);
        let mut identities = std::mem::take(&mut journal.queued_worktrees);
        let mut recovered = !identities.is_empty();
        let mut ready = Vec::new();
        for record in &mut journal.records {
            if record.status == CheckStatus::Queued
                && policy.permits(record.hook, record.kind)
                && ready.len() < policy.max_pending
            {
                if let Some(identity) = identities.remove(&record.id) {
                    if let Some(job) = restore_queued_job(&root, record, &identity, recovery_state)
                    {
                        journal.queued_worktrees.insert(record.id, identity);
                        ready.push(job);
                        continue;
                    }
                }
            }
            let reason = match record.status {
                CheckStatus::Queued => "Queued check could not be verified after restart",
                CheckStatus::Running => "Worker restarted before check finished",
                _ => continue,
            };
            record.status = CheckStatus::Interrupted;
            record.error = Some(reason.into());
            record.finished_ms = Some(now_ms());
            recovered = true;
        }
        let started_at_task = startup.map(|startup| startup.state.next_id);
        if let Some(next_id) = started_at_task {
            let next_post_edit = policy
                .post_edit
                .iter()
                .copied()
                .map(|kind| {
                    let next = if recovery_state.is_some() {
                        journal
                            .next_post_edit
                            .get(&kind)
                            .copied()
                            .unwrap_or(next_id)
                            .min(next_id)
                    } else {
                        next_id
                    };
                    (kind, next)
                })
                .collect();
            recovered |= journal.next_post_edit != next_post_edit;
            journal.next_post_edit = next_post_edit;
        }
        if recovered {
            persist(&root, &journal)?;
        }
        let journal = Arc::new(Mutex::new(journal));
        let activated_ms = now_ms();
        let (shutdown_sender, shutdown) = mpsc::sync_channel(0);
        let (sender, receiver) = mpsc::channel::<Job>();
        for job in ready {
            sender
                .send(job)
                .map_err(|_| io::Error::other("check queue is unavailable"))?;
        }
        let shared = Arc::clone(&journal);
        let worker_root = root.clone();
        let worker_policy = policy.clone();
        thread::Builder::new()
            .name("kojora-check-queue".to_owned())
            .spawn(move || {
                while let Ok(job) = receiver.recv() {
                    if queue_is_closed(&shutdown) {
                        break;
                    }
                    execute_job(
                        &worker_root,
                        &worker_policy,
                        &shared,
                        &*runner,
                        admission.as_deref(),
                        &shutdown,
                        job,
                    );
                }
            })?;
        Ok(Self {
            root,
            policy,
            activated_ms,
            journal,
            observer: Arc::new(Mutex::new(())),
            started_at_task,
            _shutdown_sender: shutdown_sender,
            sender,
        })
    }

    /// Return a bounded tail of a check log, never the entire compiler output.
    pub fn read_log_tail(&self, check_id: u64, stderr: bool) -> io::Result<String> {
        let (status, recorded) = {
            let journal = self.journal.lock().map_err(lock_error)?;
            let record = journal
                .records
                .iter()
                .find(|r| r.id == check_id)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "check not found"))?;
            (record.status, record.run_dir.clone())
        };
        let log_root = check_log_root(&self.root, check_id);
        let run_dir = match recorded {
            Some(path) if !path.starts_with(&log_root) => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "check log location is outside its private run directory",
                ));
            }
            Some(path) => Some(path),
            None if status == CheckStatus::Queued => None,
            // A running or interrupted check can have output before saving a run directory.
            None => crate::latest_log_directory(&log_root)?,
        };
        let Some(run_dir) = run_dir else {
            return Ok(String::new());
        };
        let name = if stderr { "stderr.log" } else { "stdout.log" };
        crate::tail_file(&run_dir.join(name), crate::MAX_LOG_TAIL_BYTES)
    }

    pub fn snapshot(&self) -> io::Result<Vec<CheckRecord>> {
        Ok(self.journal.lock().map_err(lock_error)?.records.clone())
    }

    pub fn is_enabled(&self) -> bool {
        self.policy.enabled
    }

    pub fn has_post_edit_hooks(&self) -> bool {
        !self.policy.post_edit.is_empty()
    }

    #[cfg(unix)]
    pub(crate) fn post_edit_kinds(&self) -> &[CheckKind] {
        &self.policy.post_edit
    }

    pub fn pending_count(&self) -> usize {
        self.journal.lock().map_or(0, |journal| {
            journal
                .records
                .iter()
                .filter(|r| matches!(r.status, CheckStatus::Queued | CheckStatus::Running))
                .count()
        })
    }

    /// A request must reference an existing detached worktree belonging to
    /// exactly this task. No arbitrary paths cross the worker IPC boundary.
    pub fn enqueue(
        &self,
        task_id: u64,
        hook: HookPhase,
        kind: CheckKind,
        workspace: &Path,
    ) -> io::Result<u64> {
        self.enqueue_with_observation(task_id, hook, kind, workspace, None)
    }

    fn enqueue_with_observation(
        &self,
        task_id: u64,
        hook: HookPhase,
        kind: CheckKind,
        workspace: &Path,
        observation: Option<PostEditObservation<'_>>,
    ) -> io::Result<u64> {
        if !self.policy.permits(hook, kind) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "check is not enabled for this hook",
            ));
        }
        let actual = validate_worktree(&self.root, task_id, workspace)?;
        let mut journal = self.journal.lock().map_err(lock_error)?;
        if let Some(existing) = journal.records.iter().find(|record| {
            record.task_id == task_id
                && record.hook == hook
                && record.kind == kind
                && (hook == HookPhase::PostEdit
                    || matches!(record.status, CheckStatus::Queued | CheckStatus::Running))
        }) {
            let id = existing.id;
            if let Some(observation) = observation {
                self.advance_post_edit(&mut journal, kind, observation.next_task)?;
            }
            return Ok(id);
        }
        if journal
            .records
            .iter()
            .filter(|r| matches!(r.status, CheckStatus::Queued | CheckStatus::Running))
            .count()
            >= self.policy.max_pending
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "local check queue is full",
            ));
        }
        let mut proposed = journal.clone();
        if proposed.records.len() >= MAX_RECORDS {
            if let Some(index) = proposed
                .records
                .iter()
                .position(|r| !matches!(r.status, CheckStatus::Queued | CheckStatus::Running))
            {
                proposed.records.remove(index);
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "check history is full",
                ));
            }
        }
        let id = proposed.next_id;
        let job = Job::open(id, actual)?;
        if let Some(observation) = observation {
            if let Some(identity) = observation.identity {
                if job.identity().as_ref() != Some(identity) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "post-edit worktree no longer matches the task checkout",
                    ));
                }
            }
            proposed.next_post_edit.insert(kind, observation.next_task);
        }
        if let Some(identity) = job.identity() {
            proposed.queued_worktrees.insert(id, identity);
        }
        proposed.next_id = id
            .checked_add(1)
            .ok_or_else(|| io::Error::other("check ID exhausted"))?;
        proposed.records.push(CheckRecord {
            id,
            task_id,
            hook,
            kind,
            status: CheckStatus::Queued,
            created_ms: now_ms(),
            finished_ms: None,
            run_dir: None,
            error: None,
        });
        persist(&self.root, &proposed)?;
        *journal = proposed;
        if self.sender.send(job).is_err() {
            let mut candidate = journal.clone();
            candidate.queued_worktrees.remove(&id);
            if let Some(record) = candidate.records.iter_mut().find(|r| r.id == id) {
                record.status = CheckStatus::Interrupted;
                record.error = Some("check worker is unavailable".to_owned());
                record.finished_ms = Some(now_ms());
            }
            persist_finished(&self.root, &mut candidate, id)?;
            *journal = candidate;
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "check worker stopped",
            ));
        }
        Ok(id)
    }

    /// Schedule configured hooks for newly completed edit tasks.
    pub fn observe_post_edit(&self, studio: &crate::StudioState) {
        if let Err(error) = self.try_observe_post_edit(studio) {
            if error.kind() != io::ErrorKind::WouldBlock {
                eprintln!("could not observe post-edit checks: {error}");
            }
        }
    }

    /// Report transient queue saturation so shutdown cannot discard an unqueued hook.
    pub(crate) fn try_observe_post_edit(&self, studio: &crate::StudioState) -> io::Result<()> {
        if self.policy.post_edit.is_empty() {
            return Ok(());
        }
        let _observer = self.observer.lock().map_err(lock_error)?;
        let mut cursors = {
            let journal = self.journal.lock().map_err(lock_error)?;
            self.policy
                .post_edit
                .iter()
                .map(|&kind| {
                    (
                        kind,
                        journal
                            .next_post_edit
                            .get(&kind)
                            .copied()
                            .unwrap_or_default(),
                    )
                })
                .collect::<BTreeMap<_, _>>()
        };
        // The Studio appends tasks in ID order. Pending checks require the
        // same exclusive slot that an unfinished edit already holds.
        for task in &studio.tasks {
            if task.mode != crate::AgentMode::EditWorktree
                || cursors.values().all(|&next| next > task.id)
            {
                continue;
            }
            if task.status == crate::TaskStatus::Running {
                break;
            }
            if task.status != crate::TaskStatus::Succeeded {
                continue;
            }
            let Some(run) = studio.runs.iter().find(|run| {
                run.id == task.run_id
                    && run.task_id == task.id
                    && run.status == crate::TaskStatus::Succeeded
            }) else {
                continue;
            };
            let Some(worktree) = &run.worktree_dir else {
                continue;
            };
            let (kinds, identity) = if let Some(started_at_task) = self.started_at_task {
                let Some(checks) = &run.post_edit_checks else {
                    continue;
                };
                if task.id < started_at_task && checks.identity.is_none() {
                    continue;
                }
                (checks.kinds.as_slice(), checks.identity.as_ref())
            } else {
                if run.finished_ms.unwrap_or(0) < self.activated_ms {
                    continue;
                }
                (self.policy.post_edit.as_slice(), None)
            };
            for &kind in &self.policy.post_edit {
                let next = cursors.entry(kind).or_default();
                if *next > task.id || !kinds.contains(&kind) {
                    continue;
                }
                let observation = PostEditObservation {
                    next_task: task.id.saturating_add(1),
                    identity,
                };
                match self.enqueue_with_observation(
                    task.id,
                    HookPhase::PostEdit,
                    kind,
                    worktree,
                    Some(observation),
                ) {
                    Ok(_) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                        ) =>
                    {
                        eprintln!("post-edit check for task {}: {error}", task.id);
                        let mut journal = self.journal.lock().map_err(lock_error)?;
                        self.advance_post_edit(&mut journal, kind, observation.next_task)?;
                    }
                    Err(error) => return Err(error),
                }
                *next = observation.next_task;
            }
        }
        Ok(())
    }

    fn advance_post_edit(
        &self,
        journal: &mut CheckJournal,
        kind: CheckKind,
        next_task: u64,
    ) -> io::Result<()> {
        if next_task
            > journal
                .next_post_edit
                .get(&kind)
                .copied()
                .unwrap_or_default()
        {
            let mut proposed = journal.clone();
            proposed.next_post_edit.insert(kind, next_task);
            persist(&self.root, &proposed)?;
            *journal = proposed;
        }
        Ok(())
    }
}

fn queue_is_closed(shutdown: &mpsc::Receiver<()>) -> bool {
    matches!(shutdown.try_recv(), Err(mpsc::TryRecvError::Disconnected))
}

fn execute_job(
    root: &Path,
    policy: &CheckPolicy,
    shared: &Arc<Mutex<CheckJournal>>,
    runner: &CheckRunner,
    admission: Option<&CheckAdmission>,
    shutdown: &mpsc::Receiver<()>,
    job: Job,
) {
    // Common admission gate: once claimed, no new agent may launch until
    // check completion. While agents are active, keep this check queued.
    let permit = if let Some(try_claim) = admission {
        loop {
            let claim = try_claim();
            if queue_is_closed(shutdown) {
                return;
            }
            match claim {
                Ok(Some(permit)) => break Some(permit),
                Ok(None) => {
                    if !matches!(
                        shutdown.recv_timeout(Duration::from_millis(100)),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        return;
                    }
                }
                Err(error) => {
                    if let Ok(mut state) = shared.lock() {
                        finish_check(
                            root,
                            &mut state,
                            job.id,
                            CheckStatus::Failed,
                            Some(format!("check admission failed ({error})")),
                            None,
                        );
                    }
                    return;
                }
            }
        }
    } else {
        None
    };
    let mut guard = match shared.lock() {
        Ok(v) => v,
        Err(_) => return,
    };
    if queue_is_closed(shutdown) {
        return;
    }
    let Some(record) = guard.records.iter().find(|r| r.id == job.id) else {
        return;
    };
    if record.status != CheckStatus::Queued {
        return;
    }
    let kind = record.kind;
    let mut proposed = guard.clone();
    let was_recoverable = proposed.queued_worktrees.remove(&job.id).is_some();
    if let Some(record) = proposed.records.iter_mut().find(|r| r.id == job.id) {
        record.status = CheckStatus::Running;
    }
    if let Err(error) = persist(root, &proposed) {
        finish_check(
            root,
            &mut guard,
            job.id,
            CheckStatus::Failed,
            Some(format!("could not record running check ({error})")),
            None,
        );
        drop(permit);
        return;
    }
    *guard = proposed;
    drop(guard);

    let token = &job.token;
    let timeout = Duration::from_secs(policy.timeout_secs);
    let log_root = check_log_root(root, job.id);
    let outcome = thread::scope(|scope| {
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let watcher = thread::Builder::new()
            .name("kojora-check-watchdog".into())
            .spawn_scoped(scope, move || {
                let timed_out = matches!(
                    done_rx.recv_timeout(timeout),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );
                if timed_out {
                    token.cancel();
                }
                timed_out
            })
            .map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("could not start check timeout watcher ({error})"),
                )
            })?;
        // Make the Running transition durable before allowing replayable checks to execute.
        let outcome = if was_recoverable {
            File::open(root).and_then(|dir| dir.sync_all())
        } else {
            Ok(())
        }
        .and_then(|()| job.verify_workspace())
        .and_then(|()| runner(&job.workspace, &log_root, kind, token, policy));
        drop(done_tx);
        let timed_out = watcher
            .join()
            .map_err(|_| io::Error::other("check timeout watcher panicked"))?;
        Ok((outcome, timed_out))
    });

    const TIMEOUT_MESSAGE: &str = "check exceeded wall-clock timeout";
    let (status, error, run_dir) = match outcome {
        Ok((Ok(result), timed_out)) => {
            let status = if timed_out || result.cancelled {
                CheckStatus::Cancelled
            } else if result.success {
                CheckStatus::Succeeded
            } else {
                CheckStatus::Failed
            };
            let reason = timed_out.then(|| TIMEOUT_MESSAGE.to_owned());
            (status, reason, Some(result.run_dir))
        }
        Ok((Err(error), true)) if error.kind() == io::ErrorKind::Interrupted => (
            CheckStatus::Cancelled,
            Some(TIMEOUT_MESSAGE.to_owned()),
            None,
        ),
        Ok((Err(error), _)) | Err(error) => (CheckStatus::Failed, Some(error.to_string()), None),
    };
    if let Ok(mut state) = shared.lock() {
        finish_check(root, &mut state, job.id, status, error, run_dir);
        // Keep the journal locked until the finished check releases its slot.
        drop(permit);
    }
}

fn finish_check(
    root: &Path,
    journal: &mut CheckJournal,
    id: u64,
    status: CheckStatus,
    error: Option<String>,
    run_dir: Option<PathBuf>,
) {
    let mut proposed = journal.clone();
    proposed.queued_worktrees.remove(&id);
    let Some(record) = proposed.records.iter_mut().find(|record| record.id == id) else {
        return;
    };
    record.status = status;
    record.error = error;
    record.finished_ms = Some(now_ms());
    record.run_dir = run_dir;
    if let Err(error) = persist_finished(root, &mut proposed, id) {
        // The execution has ended even if the durable journal could not be written.
        // Keep this check out of pending counts and expose the write failure.
        let diagnostic = format!("could not save completed check ({error})");
        eprintln!("check #{id} {diagnostic}");
        if let Some(record) = proposed.records.iter_mut().find(|record| record.id == id) {
            record.status = CheckStatus::Failed;
            record.error = Some(match record.error.take() {
                Some(previous) => format!("{previous}. {diagnostic}"),
                None => diagnostic,
            });
        }
    }
    *journal = proposed;
}

fn check_log_root(root: &Path, check_id: u64) -> PathBuf {
    root.join("runs").join(format!("check-{check_id}"))
}

fn execute_builtin(
    workspace: &Path,
    log_root: &Path,
    kind: CheckKind,
    token: &CancellationToken,
    policy: &CheckPolicy,
) -> io::Result<RunOutcome> {
    let (program, args) = kind.command();
    let history = log_root
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid check log path"))?;
    let target_dir = history
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid check path"))?
        .join("target");
    fs::create_dir_all(&target_dir)?;
    #[cfg(unix)]
    fs::set_permissions(&target_dir, fs::Permissions::from_mode(0o700))?;
    let environment = ["PATH", "HOME", "CARGO_HOME", "RUSTUP_HOME", "TMPDIR"]
        .into_iter()
        .filter_map(|name| std::env::var_os(name).map(|value| (OsString::from(name), value)))
        .chain([
            (OsString::from("CARGO_BUILD_JOBS"), OsString::from("1")),
            (OsString::from("CARGO_INCREMENTAL"), OsString::from("0")),
            (
                OsString::from("CARGO_TARGET_DIR"),
                target_dir.into_os_string(),
            ),
            (OsString::from("CARGO_TERM_COLOR"), OsString::from("never")),
        ])
        .collect::<Vec<_>>();
    LocalExecutor::with_log_history(history).run_isolated_limited(
        &RunSpec {
            program: OsString::from(program),
            args: args.iter().map(|arg| OsString::from(*arg)).collect(),
            cwd: workspace.to_owned(),
            log_root: log_root.to_owned(),
        },
        &environment,
        token,
        policy.limits,
    )
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn lock_error<T>(_: std::sync::PoisonError<T>) -> io::Error {
    io::Error::other("check journal lock is poisoned")
}

fn encode_journal(root: &Path, journal: &CheckJournal) -> io::Result<Vec<u8>> {
    let pending = journal
        .records
        .iter()
        .filter(|record| matches!(record.status, CheckStatus::Queued | CheckStatus::Running));
    let mut budget = MAX_JOURNAL_BYTES as usize;
    if pending.clone().next().is_some() {
        // Include the escaped check root and the generated run-directory suffix.
        let path_bytes = serde_json::to_vec(root).map_err(io::Error::other)?.len() + 96;
        for record in pending {
            // The serialized status grows by one byte when it moves to Running.
            let before_running = usize::from(record.status == CheckStatus::Queued);
            budget =
                budget.saturating_sub(CHECK_COMPLETION_FIELDS_BYTES + path_bytes + before_running);
        }
    }
    let bytes = serde_json::to_vec(journal).map_err(io::Error::other)?;
    if bytes.len() > budget {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "check journal size limit including pending check reservations",
        ));
    }
    Ok(bytes)
}

fn persist_finished(root: &Path, journal: &mut CheckJournal, id: u64) -> io::Result<()> {
    let bytes = match encode_journal(root, journal) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            if let Some(record) = journal.records.iter_mut().find(|record| record.id == id) {
                record.run_dir = None;
                if record.error.is_some() {
                    record.error = Some("Check error omitted because the journal is full".into());
                }
            }
            encode_journal(root, journal)?
        }
        Err(error) => return Err(error),
    };
    write_journal(root, &bytes)
}

fn persist(root: &Path, journal: &CheckJournal) -> io::Result<()> {
    write_journal(root, &encode_journal(root, journal)?)
}

fn write_journal(root: &Path, bytes: &[u8]) -> io::Result<()> {
    crate::metadata_file::replace(root, "checks.json", bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Instant;
    fn setup() -> io::Result<(PathBuf, CheckPolicy, PathBuf)> {
        static NEXT_FIXTURE_ID: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "kojora-checks-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(io::Error::other)?
                .as_nanos(),
            NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let created = fs::create_dir(&root);
        assert!(
            created.is_ok(),
            "create check fixture {root:?}: {created:?}"
        );
        let worktree = root.join("worktrees").join("task-1");
        fs::create_dir_all(&worktree)?;
        #[cfg(unix)]
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        let policy = CheckPolicy {
            enabled: true,
            max_pending: 4,
            timeout_secs: 5,
            limits: ProcessLimits {
                address_space_mib: Some(8192),
                cpu_seconds: Some(60),
            },
            post_edit: vec![CheckKind::RustFmt],
            pre_merge: vec![],
        };
        Ok((root, policy, worktree))
    }

    fn completed_edit(finished_ms: u64, worktree: PathBuf) -> crate::StudioState {
        crate::StudioState {
            next_id: 5,
            tasks: vec![crate::TaskRecord {
                id: 1,
                bot_id: 2,
                run_id: 3,
                prompt: "Edit".into(),
                mode: crate::AgentMode::EditWorktree,
                status: crate::TaskStatus::Succeeded,
                created_ms: finished_ms,
            }],
            runs: vec![crate::RunRecord {
                id: 3,
                task_id: 1,
                session_id: 4,
                status: crate::TaskStatus::Succeeded,
                started_ms: finished_ms,
                finished_ms: Some(finished_ms),
                exit_code: Some(0),
                run_dir: None,
                worktree_dir: Some(worktree),
                post_edit_checks: None,
                error: None,
            }],
            ..crate::StudioState::default()
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_check_state_without_modifying_target_permissions() -> io::Result<()> {
        use std::os::unix::fs::symlink;
        let (root, policy, _) = setup()?;
        let target = root.join("other");
        fs::create_dir(&target)?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755))?;
        let checks_root = root.join("checks");
        symlink(&target, &checks_root)?;
        assert_eq!(
            CheckQueue::open(&checks_root, policy)
                .err()
                .map(|error| error.kind()),
            Some(io::ErrorKind::PermissionDenied)
        );
        assert_eq!(fs::metadata(&target)?.permissions().mode() & 0o777, 0o755);
        fs::remove_dir_all(root)
    }

    #[cfg(unix)]
    #[test]
    fn rejects_public_check_state_and_untrusted_journal_files() -> io::Result<()> {
        use std::os::unix::fs::symlink;
        let (root, policy, _) = setup()?;
        let checks_root = root.join("checks");
        fs::create_dir(&checks_root)?;
        fs::set_permissions(&checks_root, fs::Permissions::from_mode(0o755))?;
        assert_eq!(
            CheckQueue::open(&checks_root, policy.clone())
                .err()
                .map(|error| error.kind()),
            Some(io::ErrorKind::PermissionDenied)
        );
        assert_eq!(
            fs::metadata(&checks_root)?.permissions().mode() & 0o777,
            0o755
        );
        fs::set_permissions(&checks_root, fs::Permissions::from_mode(0o700))?;
        let other = root.join("other.json");
        fs::write(&other, serde_json::to_vec(&CheckJournal::default())?)?;
        let journal_file = checks_root.join("checks.json");
        symlink(&other, &journal_file)?;
        assert!(CheckQueue::open(&checks_root, policy.clone()).is_err());
        fs::remove_file(&journal_file)?;
        fs::write(&journal_file, fs::read(&other)?)?;
        fs::set_permissions(&journal_file, fs::Permissions::from_mode(0o644))?;
        assert_eq!(
            CheckQueue::open(&checks_root, policy.clone())
                .err()
                .map(|error| error.kind()),
            Some(io::ErrorKind::PermissionDenied)
        );
        fs::set_permissions(&journal_file, fs::Permissions::from_mode(0o600))?;
        let queue = CheckQueue::open(&checks_root, policy)?;
        assert!(queue.snapshot()?.is_empty());
        drop(queue);
        fs::remove_dir_all(root)
    }

    #[test]
    fn rejects_duplicate_ids_when_opening_check_history() -> io::Result<()> {
        let root = crate::tests::temporary_root("duplicate-check-ids")?;
        let record = CheckRecord {
            id: 2,
            task_id: 1,
            hook: HookPhase::Manual,
            kind: CheckKind::RustFmt,
            status: CheckStatus::Succeeded,
            created_ms: 1,
            finished_ms: Some(2),
            run_dir: None,
            error: None,
        };
        let journal = CheckJournal {
            next_id: 4,
            records: vec![record.clone(), record],
            ..CheckJournal::default()
        };
        let bytes = serde_json::to_vec(&journal).map_err(io::Error::other)?;
        write_journal(&root, &bytes)?;
        let error = CheckQueue::open(&root, CheckPolicy::default()).err();
        let saved = fs::read(root.join("checks.json"))?;
        fs::remove_dir_all(root)?;

        assert_eq!(
            error.map(|error| error.kind()),
            Some(io::ErrorKind::InvalidData)
        );
        assert_eq!(saved, bytes);
        Ok(())
    }

    #[test]
    fn malformed_journal_is_reported_as_invalid_data() -> io::Result<()> {
        let root = crate::tests::temporary_root("malformed-check-journal")?;
        let data = b"{not a valid journal}";
        write_journal(&root, data)?;
        let result = CheckQueue::open(&root, CheckPolicy::default());
        let unchanged = fs::read(root.join("checks.json"))?;
        fs::remove_dir_all(root)?;

        assert_eq!(
            result.err().map(|error| error.kind()),
            Some(io::ErrorKind::InvalidData)
        );
        assert_eq!(unchanged, data);
        Ok(())
    }

    #[test]
    fn validates_fail_closed_limit_configuration() {
        let mut policy = CheckPolicy {
            enabled: true,
            ..CheckPolicy::default()
        };
        assert!(policy.validate().is_err());
        policy.limits = ProcessLimits {
            address_space_mib: Some(8192),
            cpu_seconds: Some(60),
        };
        assert!(policy.validate().is_ok());
    }

    #[test]
    fn deduplicates_post_edit_checks_and_persists_history() -> io::Result<()> {
        let (root, policy, worktree) = setup()?;
        let counter = Arc::new(AtomicUsize::new(0));
        let counts = Arc::clone(&counter);
        let runner: Arc<CheckRunner> = Arc::new(move |_, log_root, _, _, _| {
            counts.fetch_add(1, Ordering::Relaxed);
            let dir = log_root.join("result");
            fs::create_dir_all(&dir)?;
            Ok(RunOutcome {
                run_dir: dir,
                exit_code: Some(0),
                success: true,
                cancelled: false,
                duration: Duration::ZERO,
                stdout_bytes: 0,
                stderr_bytes: 0,
            })
        });
        let checks = CheckQueue::open_with_runner(root.join("checks"), policy.clone(), runner)?;
        let a = checks.enqueue(1, HookPhase::PostEdit, CheckKind::RustFmt, &worktree)?;
        let b = checks.enqueue(1, HookPhase::PostEdit, CheckKind::RustFmt, &worktree)?;
        assert_eq!(a, b);
        for _ in 0..200 {
            if checks.snapshot()?[0].status == CheckStatus::Succeeded {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(checks.snapshot()?[0].status, CheckStatus::Succeeded);
        assert_eq!(counter.load(Ordering::Relaxed), 1);
        drop(checks);
        let reopened = CheckQueue::open(root.join("checks"), policy)?;
        assert_eq!(reopened.snapshot()?[0].status, CheckStatus::Succeeded);
        fs::remove_dir_all(root)
    }

    #[test]
    fn watchdog_timeout_is_recorded_even_if_the_runner_reports_success() -> io::Result<()> {
        let (root, mut policy, worktree) = setup()?;
        policy.timeout_secs = 1;
        let runner: Arc<CheckRunner> = Arc::new(|_, log_root, _, token, _| {
            let started = Instant::now();
            while !token.is_cancelled() {
                if started.elapsed() >= Duration::from_secs(4) {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "check did not receive cancellation",
                    ));
                }
                thread::sleep(Duration::from_millis(10));
            }
            fs::create_dir_all(log_root)?;
            Ok(RunOutcome {
                run_dir: log_root.to_owned(),
                success: true,
                cancelled: false,
                exit_code: Some(0),
                duration: started.elapsed(),
                stdout_bytes: 0,
                stderr_bytes: 0,
            })
        });
        let checks = CheckQueue::open_with_runner(root.join("checks"), policy, runner)?;
        checks.enqueue(1, HookPhase::Manual, CheckKind::RustFmt, &worktree)?;

        let started = Instant::now();
        while checks.pending_count() != 0 && started.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(10));
        }
        let records = checks.snapshot()?;
        assert_eq!(records[0].status, CheckStatus::Cancelled);
        assert_eq!(
            records[0].error.as_deref(),
            Some("check exceeded wall-clock timeout")
        );
        drop(checks);
        fs::remove_dir_all(root)
    }

    #[test]
    fn timeout_before_command_start_is_recorded_as_cancelled() -> io::Result<()> {
        let (root, mut policy, worktree) = setup()?;
        policy.timeout_secs = 1;
        let runner: Arc<CheckRunner> = Arc::new(|workspace, log_root, _, token, _| {
            let deadline = Instant::now() + Duration::from_secs(4);
            while !token.is_cancelled() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            LocalExecutor::default().run_isolated_cancellable(
                &RunSpec {
                    program: log_root.join("never-started").into_os_string(),
                    args: Vec::new(),
                    cwd: workspace.to_owned(),
                    log_root: log_root.to_owned(),
                },
                &[],
                token,
            )
        });
        let checks = CheckQueue::open_with_runner(root.join("checks"), policy, runner)?;
        checks.enqueue(1, HookPhase::Manual, CheckKind::RustFmt, &worktree)?;

        let deadline = Instant::now() + Duration::from_secs(5);
        while checks.pending_count() != 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let records = checks.snapshot()?;
        let logs_created = root.join("checks/runs").exists();
        drop(checks);
        fs::remove_dir_all(root)?;
        assert_eq!(records[0].status, CheckStatus::Cancelled);
        assert_eq!(
            records[0].error.as_deref(),
            Some("check exceeded wall-clock timeout")
        );
        assert!(!logs_created);
        Ok(())
    }

    #[test]
    fn failed_running_write_finishes_the_check_without_running_a_command() -> io::Result<()> {
        use crate::Studio;
        let (root, policy, worktree) = setup()?;
        let studio = Arc::new(Studio::open(&root)?);
        let for_checks = Arc::clone(&studio);
        let may_start = Arc::new(AtomicBool::new(false));
        let start_gate = Arc::clone(&may_start);
        let acquired = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&acquired);
        let launches = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&launches);
        let runner: Arc<CheckRunner> = Arc::new(move |_, _, _, _, _| {
            counted.fetch_add(1, Ordering::Relaxed);
            Err(io::Error::other("fixture command should not run"))
        });
        let checks_root = root.join("checks");
        let checks = CheckQueue::open_with_runner_and_admission(
            &checks_root,
            policy,
            runner,
            Some(Arc::new(move || {
                if !start_gate.load(Ordering::Acquire) {
                    return Ok(None);
                }
                let permit = for_checks.try_acquire_check_slot()?;
                seen.store(permit.is_some(), Ordering::Release);
                Ok(permit)
            })),
            None,
        )?;
        checks.enqueue(1, HookPhase::Manual, CheckKind::RustFmt, &worktree)?;

        let offline = root.join("checks-offline");
        fs::rename(&checks_root, &offline)?;
        may_start.store(true, Ordering::Release);
        let started = Instant::now();
        let finished = loop {
            if acquired.load(Ordering::Acquire) && studio.try_acquire_check_slot()?.is_some() {
                break true;
            }
            if started.elapsed() >= Duration::from_secs(5) {
                break false;
            }
            thread::sleep(Duration::from_millis(10));
        };
        fs::rename(offline, checks_root)?;
        assert!(finished, "the check did not release its execution slot");
        assert_eq!(launches.load(Ordering::Relaxed), 0);
        let records = checks.snapshot()?;
        assert_eq!(records[0].status, CheckStatus::Failed);
        assert!(records[0]
            .error
            .as_deref()
            .is_some_and(|error| error.contains("could not record running check")));
        assert_eq!(checks.pending_count(), 0);
        drop(checks);
        drop(studio);
        fs::remove_dir_all(root)
    }

    #[test]
    fn failed_completion_write_releases_the_queue_and_preserves_the_run_log() -> io::Result<()> {
        let (root, policy, worktree) = setup()?;
        let has_started = Arc::new(AtomicBool::new(false));
        let started_flag = Arc::clone(&has_started);
        let may_finish = Arc::new(AtomicBool::new(false));
        let finish_gate = Arc::clone(&may_finish);
        let runner: Arc<CheckRunner> = Arc::new(move |_, log_root, _, _, _| {
            fs::create_dir_all(log_root)?;
            fs::write(log_root.join("stdout.log"), "check output")?;
            started_flag.store(true, Ordering::Release);
            let start = Instant::now();
            while !finish_gate.load(Ordering::Acquire) {
                if start.elapsed() >= Duration::from_secs(4) {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "fixture check was never released",
                    ));
                }
                thread::sleep(Duration::from_millis(10));
            }
            Ok(RunOutcome {
                run_dir: log_root.to_owned(),
                success: true,
                cancelled: false,
                exit_code: Some(0),
                duration: start.elapsed(),
                stdout_bytes: 12,
                stderr_bytes: 0,
            })
        });
        let checks_root = root.join("checks");
        let checks = CheckQueue::open_with_runner(&checks_root, policy, runner)?;
        let id = checks.enqueue(1, HookPhase::Manual, CheckKind::RustFmt, &worktree)?;
        let start = Instant::now();
        while !has_started.load(Ordering::Acquire) && start.elapsed() < Duration::from_secs(3) {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(has_started.load(Ordering::Acquire));
        assert_eq!(checks.snapshot()?[0].status, CheckStatus::Running);

        let offline = root.join("checks-offline");
        fs::rename(&checks_root, &offline)?;
        may_finish.store(true, Ordering::Release);
        let start = Instant::now();
        while checks.pending_count() != 0 && start.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(10));
        }
        fs::rename(offline, &checks_root)?;
        let records = checks.snapshot()?;
        assert_eq!(records[0].status, CheckStatus::Failed);
        assert!(records[0]
            .error
            .as_deref()
            .is_some_and(|error| error.contains("could not save completed check")));
        assert_eq!(checks.pending_count(), 0);
        assert_eq!(checks.read_log_tail(id, false)?, "check output");
        let prior: CheckJournal =
            serde_json::from_slice(&fs::read(checks_root.join("checks.json"))?)?;
        assert_eq!(prior.records[0].status, CheckStatus::Running);
        drop(checks);
        fs::remove_dir_all(root)
    }

    #[test]
    fn running_and_failed_checks_expose_bounded_log_tails() -> io::Result<()> {
        let (root, policy, worktree) = setup()?;
        let (written, ready) = mpsc::channel();
        let release = Arc::new(AtomicBool::new(false));
        let gate = Arc::clone(&release);
        let runner: Arc<CheckRunner> = Arc::new(move |_, log_root, _, token, _| {
            let run = log_root.join("result");
            fs::create_dir_all(&run)?;
            fs::write(
                run.join("stdout.log"),
                format!("earlier output{}", "x".repeat(crate::MAX_LOG_TAIL_BYTES)),
            )?;
            fs::write(run.join("stderr.log"), "check diagnostic")?;
            written.send(()).map_err(io::Error::other)?;
            while !gate.load(Ordering::Acquire) && !token.is_cancelled() {
                thread::sleep(Duration::from_millis(10));
            }
            Err(io::Error::other("check failed after writing logs"))
        });
        let checks = CheckQueue::open_with_runner(root.join("checks"), policy, runner)?;
        let id = checks.enqueue(1, HookPhase::Manual, CheckKind::RustFmt, &worktree)?;
        ready
            .recv_timeout(Duration::from_secs(3))
            .map_err(io::Error::other)?;

        let running = checks.snapshot();
        let stdout = checks.read_log_tail(id, false);
        let stderr = checks.read_log_tail(id, true);
        release.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(3);
        while checks.pending_count() != 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let finished = checks.snapshot()?;
        let saved_stderr = checks.read_log_tail(id, true)?;
        drop(checks);
        fs::remove_dir_all(root)?;

        assert_eq!(running?[0].status, CheckStatus::Running);
        let stdout = stdout?;
        assert_eq!(stdout.len(), crate::MAX_LOG_TAIL_BYTES);
        assert!(stdout.bytes().all(|byte| byte == b'x'));
        assert_eq!(stderr?, "check diagnostic");
        assert_eq!(finished[0].status, CheckStatus::Failed);
        assert!(finished[0].run_dir.is_none());
        assert_eq!(saved_stderr, "check diagnostic");
        Ok(())
    }

    #[test]
    fn completed_pre_merge_checks_can_be_queued_again() -> io::Result<()> {
        let (root, mut policy, worktree) = setup()?;
        policy.pre_merge = vec![CheckKind::RustFmt];
        let runner: Arc<CheckRunner> =
            Arc::new(|_, _, _, _, _| Err(io::Error::other("fixture result")));
        let checks = CheckQueue::open_with_runner(root.join("checks"), policy, runner)?;
        let first = checks.enqueue(1, HookPhase::PreMerge, CheckKind::RustFmt, &worktree)?;
        for _ in 0..200 {
            if checks.pending_count() == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(checks.pending_count(), 0);
        fs::write(worktree.join("changed.txt"), "new contents")?;
        let second = checks.enqueue(1, HookPhase::PreMerge, CheckKind::RustFmt, &worktree)?;
        for _ in 0..200 {
            if checks.pending_count() == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(checks.pending_count(), 0);
        assert!(second > first);
        drop(checks);
        fs::remove_dir_all(root)
    }

    #[test]
    fn observer_reports_queue_saturation_and_retries_the_unqueued_hook() -> io::Result<()> {
        let (root, mut policy, worktree) = setup()?;
        policy.max_pending = 1;
        policy.post_edit = vec![CheckKind::RustFmt, CheckKind::RustClippy];
        let release = Arc::new(AtomicBool::new(false));
        let gate = Arc::clone(&release);
        let runner: Arc<CheckRunner> = Arc::new(move |_, _, _, token, _| {
            while !gate.load(Ordering::Acquire) && !token.is_cancelled() {
                thread::sleep(Duration::from_millis(10));
            }
            Err(io::Error::other("fake check result"))
        });
        let checks = CheckQueue::open_with_runner(root.join("checks"), policy, runner)?;
        let state = completed_edit(checks.activated_ms, worktree);

        let blocked = checks.try_observe_post_edit(&state);
        release.store(true, Ordering::Release);
        for _ in 0..200 {
            if checks.pending_count() == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        // The original observation remains blocked after the first job exits.
        assert_eq!(checks.pending_count(), 0);
        assert_eq!(
            blocked.err().map(|error| error.kind()),
            Some(io::ErrorKind::WouldBlock)
        );
        checks.try_observe_post_edit(&state)?;
        for _ in 0..200 {
            if checks.pending_count() == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(checks.pending_count(), 0);
        let records = checks.snapshot()?;
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].kind, CheckKind::RustFmt);
        assert_eq!(records[1].kind, CheckKind::RustClippy);
        drop(checks);
        fs::remove_dir_all(root)
    }

    #[test]
    fn oversized_check_diagnostic_cannot_keep_the_queue_pending() -> io::Result<()> {
        let (root, policy, worktree) = setup()?;
        let runner: Arc<CheckRunner> =
            Arc::new(|_, _, _, _, _| Err(io::Error::other("x".repeat(MAX_JOURNAL_BYTES as usize))));
        let checks = CheckQueue::open_with_runner(root.join("checks"), policy, runner)?;
        let id = checks.enqueue(1, HookPhase::Manual, CheckKind::RustFmt, &worktree)?;
        for _ in 0..200 {
            if checks.pending_count() == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let records = checks.snapshot()?;
        drop(checks);
        let bytes = fs::read(root.join("checks/checks.json"))?;
        let persisted: CheckJournal = serde_json::from_slice(&bytes)?;
        fs::remove_dir_all(root)?;

        assert_eq!(records[0].id, id);
        assert_eq!(records[0].status, CheckStatus::Failed);
        assert_eq!(persisted.records[0].status, CheckStatus::Failed);
        assert!(persisted.records[0].finished_ms.is_some());
        assert!(persisted.records[0]
            .error
            .as_deref()
            .is_some_and(|error| error.contains("journal is full")));
        Ok(())
    }

    #[test]
    fn near_full_check_journal_refuses_to_enqueue_without_completion_space() -> io::Result<()> {
        let (root, policy, worktree) = setup()?;
        let runner: Arc<CheckRunner> = Arc::new(|_, _, _, _, _| Err(io::Error::other("fixture")));
        let checks = CheckQueue::open_with_runner(root.join("checks"), policy, runner)?;
        let now = now_ms();
        let old = CheckRecord {
            id: 1,
            task_id: 1,
            hook: HookPhase::Manual,
            kind: CheckKind::RustFmt,
            status: CheckStatus::Failed,
            created_ms: now,
            finished_ms: Some(now),
            run_dir: None,
            error: None,
        };
        let projected = CheckJournal {
            next_id: 3,
            records: vec![
                old.clone(),
                CheckRecord {
                    id: 2,
                    status: CheckStatus::Queued,
                    finished_ms: None,
                    ..old.clone()
                },
            ],
            ..CheckJournal::default()
        };
        let remaining = MAX_JOURNAL_BYTES as usize
            - serde_json::to_vec(&projected)
                .map_err(io::Error::other)?
                .len();
        let mut journal = checks.journal.lock().map_err(lock_error)?;
        journal.next_id = 2;
        journal.records.push(CheckRecord {
            error: Some("x".repeat(remaining - 16)),
            ..old
        });
        persist(&checks.root, &journal)?;
        drop(journal);

        let result = checks.enqueue(1, HookPhase::Manual, CheckKind::RustFmt, &worktree);
        assert_eq!(
            result.err().map(|error| error.kind()),
            Some(io::ErrorKind::InvalidData)
        );
        assert_eq!(checks.snapshot()?.len(), 1);
        assert_eq!(checks.pending_count(), 0);
        drop(checks);
        fs::remove_dir_all(root)
    }

    #[cfg(unix)]
    #[test]
    fn pending_check_does_not_run_in_a_replacement_worktree() -> io::Result<()> {
        let (root, policy, worktree) = setup()?;
        let release = Arc::new(AtomicBool::new(false));
        let gate = Arc::clone(&release);
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&runs);
        let runner: Arc<CheckRunner> = Arc::new(move |_, _, kind, token, _| {
            counted.fetch_add(1, Ordering::Relaxed);
            if kind == CheckKind::RustFmt {
                while !gate.load(Ordering::Acquire) && !token.is_cancelled() {
                    thread::sleep(Duration::from_millis(5));
                }
            }
            Err(io::Error::other("fake check result"))
        });
        let checks = CheckQueue::open_with_runner(root.join("checks"), policy, runner)?;
        checks.enqueue(1, HookPhase::Manual, CheckKind::RustFmt, &worktree)?;
        for _ in 0..200 {
            if runs.load(Ordering::Relaxed) != 0 {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(runs.load(Ordering::Relaxed), 1);
        let queued = checks.enqueue(1, HookPhase::Manual, CheckKind::RustClippy, &worktree)?;
        fs::rename(&worktree, root.join("original-worktree"))?;
        fs::create_dir(&worktree)?;
        release.store(true, Ordering::Release);
        for _ in 0..200 {
            if checks.pending_count() == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let records = checks.snapshot()?;
        assert_eq!(checks.pending_count(), 0);
        drop(checks);
        fs::remove_dir_all(root)?;

        assert_eq!(runs.load(Ordering::Relaxed), 1);
        let rejected = records
            .iter()
            .find(|record| record.id == queued)
            .ok_or_else(|| io::Error::other(format!("queued check {queued} is missing")))?;
        assert_eq!(rejected.status, CheckStatus::Failed);
        assert!(rejected
            .error
            .as_deref()
            .is_some_and(|error| error.contains("worktree")));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn recovery_resumes_only_verified_queued_checks_with_enabled_recipes() -> io::Result<()> {
        let (root, policy, worktree) = setup()?;
        let checks_root = root.join("checks");
        fs::DirBuilder::new().mode(0o700).create(&checks_root)?;
        let job = Job::open(1, fs::canonicalize(&worktree)?)?;
        let Some(identity) = job.identity() else {
            fs::remove_dir_all(root)?;
            return Ok(());
        };
        let mut replaced_identity = identity.clone();
        replaced_identity.inode ^= 1;
        let queued = CheckRecord {
            id: 1,
            task_id: 1,
            hook: HookPhase::Manual,
            kind: CheckKind::RustFmt,
            status: CheckStatus::Queued,
            created_ms: now_ms(),
            finished_ms: None,
            run_dir: None,
            error: None,
        };
        let journal = CheckJournal {
            next_id: 6,
            records: vec![
                queued.clone(),
                CheckRecord {
                    id: 2,
                    status: CheckStatus::Succeeded,
                    ..queued.clone()
                },
                CheckRecord {
                    id: 3,
                    ..queued.clone()
                },
                CheckRecord {
                    id: 4,
                    ..queued.clone()
                },
                CheckRecord {
                    id: 5,
                    hook: HookPhase::PreMerge,
                    ..queued
                },
            ],
            next_post_edit: BTreeMap::new(),
            queued_worktrees: BTreeMap::from([
                (1, identity.clone()),
                (4, replaced_identity),
                (5, identity),
            ]),
        };
        persist(&checks_root, &journal)?;
        let state = completed_edit(now_ms(), worktree);
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        let runner: Arc<CheckRunner> = Arc::new(move |_, _, _, _, _| {
            observed.fetch_add(1, Ordering::Relaxed);
            Err(io::Error::other("fixture ran"))
        });
        let queue = CheckQueue::open_with_runner_and_admission(
            &checks_root,
            policy.clone(),
            Arc::clone(&runner),
            None,
            Some(WorkerStartup {
                state: &state,
                recovered_incomplete_runs: false,
            }),
        )?;
        for _ in 0..200 {
            if queue.pending_count() == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let records = queue.snapshot()?;
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(records[0].id, 1);
        assert_eq!(records[0].error.as_deref(), Some("fixture ran"));
        assert_eq!(records[1].status, CheckStatus::Succeeded);
        assert!(records[2..]
            .iter()
            .all(|record| record.status == CheckStatus::Interrupted));
        assert!(queue
            .journal
            .lock()
            .map_err(lock_error)?
            .queued_worktrees
            .is_empty());
        drop(queue);

        let mut ambiguous = journal;
        ambiguous.records[1].status = CheckStatus::Running;
        persist(&checks_root, &ambiguous)?;
        let restarted = CheckQueue::open_with_runner_and_admission(
            &checks_root,
            policy,
            runner,
            None,
            Some(WorkerStartup {
                state: &state,
                recovered_incomplete_runs: false,
            }),
        )?;
        assert_eq!(restarted.pending_count(), 0);
        assert!(restarted
            .snapshot()?
            .iter()
            .all(|record| record.status == CheckStatus::Interrupted));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        drop(restarted);
        fs::remove_dir_all(root)
    }

    #[cfg(unix)]
    #[test]
    fn restart_observes_an_edit_saved_before_the_hook_was_queued() -> io::Result<()> {
        let (root, policy, worktree) = setup()?;
        let checks_root = root.join("checks");
        let runner: Arc<CheckRunner> =
            Arc::new(|_, _, _, _, _| Err(io::Error::other("fixture ran")));
        let initial = crate::StudioState::default();
        let open = |state: &crate::StudioState| {
            CheckQueue::open_with_runner_and_admission(
                &checks_root,
                policy.clone(),
                Arc::clone(&runner),
                None,
                Some(WorkerStartup {
                    state,
                    recovered_incomplete_runs: false,
                }),
            )
        };
        let first = open(&initial)?;
        let mut finished = completed_edit(first.activated_ms, worktree.clone());
        let mut checks = PostEditChecks::planned(&policy.post_edit)
            .ok_or_else(|| io::Error::other("fixture has no configured post-edit checks"))?;
        checks.identify_worktree(&worktree);
        finished.runs[0].post_edit_checks = Some(checks);
        drop(first);

        let reopened = open(&finished)?;
        reopened.try_observe_post_edit(&finished)?;
        let records = reopened.snapshot()?;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].task_id, 1);
        assert_eq!(records[0].hook, HookPhase::PostEdit);
        for _ in 0..200 {
            if reopened.pending_count() == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(reopened.pending_count(), 0);
        {
            // Simulate history eviction. Deduplication must survive without
            // the old check record in the journal.
            let mut journal = reopened.journal.lock().map_err(lock_error)?;
            assert_eq!(journal.records[0].error.as_deref(), Some("fixture ran"));
            journal.records.clear();
            persist(&checks_root, &journal)?;
        }
        drop(reopened);
        let reopened = open(&finished)?;
        reopened.try_observe_post_edit(&finished)?;
        assert!(reopened.snapshot()?.is_empty());
        drop(reopened);
        fs::remove_dir_all(root)
    }

    #[cfg(unix)]
    #[test]
    fn restart_rejects_unobserved_hooks_for_a_replacement_worktree() -> io::Result<()> {
        let (root, policy, worktree) = setup()?;
        let checks_root = root.join("checks");
        let runner: Arc<CheckRunner> =
            Arc::new(|_, _, _, _, _| Err(io::Error::other("check ran in a replaced checkout")));
        let initial = crate::StudioState::default();
        let open = |state: &crate::StudioState| {
            CheckQueue::open_with_runner_and_admission(
                &checks_root,
                policy.clone(),
                Arc::clone(&runner),
                None,
                Some(WorkerStartup {
                    state,
                    recovered_incomplete_runs: false,
                }),
            )
        };
        drop(open(&initial)?);
        let mut finished = completed_edit(now_ms(), worktree.clone());
        let mut checks = PostEditChecks::planned(&policy.post_edit)
            .ok_or_else(|| io::Error::other("fixture has no configured post-edit checks"))?;
        checks.identify_worktree(&worktree);
        finished.runs[0].post_edit_checks = Some(checks);
        fs::rename(&worktree, root.join("original-checkout"))?;
        fs::create_dir(&worktree)?;

        let reopened = open(&finished)?;
        reopened.try_observe_post_edit(&finished)?;
        assert!(reopened.snapshot()?.is_empty());
        drop(reopened);
        fs::remove_dir_all(root)
    }

    #[test]
    fn observer_does_not_requeue_a_post_edit_check_after_history_eviction() -> io::Result<()> {
        let (root, policy, worktree) = setup()?;
        let runner: Arc<CheckRunner> =
            Arc::new(|_, _, _, _, _| Err(io::Error::other("fake check result")));
        let checks = CheckQueue::open_with_runner(root.join("checks"), policy, runner)?;
        let post_edit_record = CheckRecord {
            id: 1,
            task_id: 1,
            hook: HookPhase::PostEdit,
            kind: CheckKind::RustFmt,
            status: CheckStatus::Succeeded,
            created_ms: checks.activated_ms,
            finished_ms: Some(checks.activated_ms),
            run_dir: None,
            error: None,
        };
        {
            let mut journal = checks.journal.lock().map_err(lock_error)?;
            journal.records.push(post_edit_record.clone());
            journal
                .records
                .extend((2..=MAX_RECORDS as u64).map(|id| CheckRecord {
                    id,
                    hook: HookPhase::Manual,
                    ..post_edit_record.clone()
                }));
            journal.next_id = MAX_RECORDS as u64 + 1;
            persist(&checks.root, &journal)?;
        }
        let state = completed_edit(checks.activated_ms, worktree.clone());

        checks.observe_post_edit(&state);
        checks.enqueue(1, HookPhase::Manual, CheckKind::RustTest, &worktree)?;
        assert!(checks.snapshot()?.iter().all(|r| r.id != 1));

        checks.observe_post_edit(&state);
        for _ in 0..200 {
            if checks.pending_count() == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(checks.pending_count(), 0);
        assert!(checks
            .snapshot()?
            .iter()
            .all(|r| r.hook == HookPhase::Manual));
        drop(checks);
        fs::remove_dir_all(root)
    }

    #[test]
    fn check_waits_for_active_agent_before_claiming_shared_slot() -> io::Result<()> {
        use crate::scheduler::AdmissionPolicy;
        use crate::{AgentRunner, Studio};
        let (root, policy, worktree) = setup()?;
        let release_agent = Arc::new(AtomicBool::new(false));
        let agent_flag = Arc::clone(&release_agent);
        let agent: Arc<AgentRunner> = Arc::new(move |_, _, log_root, _, _| {
            while !agent_flag.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(10));
            }
            let dir = log_root.join("fake");
            fs::create_dir_all(&dir)?;
            Ok(RunOutcome {
                run_dir: dir,
                exit_code: Some(0),
                success: true,
                cancelled: false,
                duration: Duration::ZERO,
                stdout_bytes: 0,
                stderr_bytes: 0,
            })
        });
        let studio = Arc::new(Studio::open_with_runner_and_policy(
            &root,
            agent,
            AdmissionPolicy::single(),
        )?);
        let bot = studio.add_bot("Tester", root.join("workspace"), root.join("profile"))?;
        let _id = studio.submit(bot, "Long running")?;
        let for_checks = Arc::clone(&studio);
        let check_runner: Arc<CheckRunner> = Arc::new(|_, log_root, _, _, _| {
            let dir = log_root.join("test");
            fs::create_dir_all(&dir)?;
            Ok(RunOutcome {
                run_dir: dir,
                exit_code: Some(0),
                success: true,
                cancelled: false,
                duration: Duration::ZERO,
                stdout_bytes: 0,
                stderr_bytes: 0,
            })
        });
        let checks = CheckQueue::open_with_runner_and_admission(
            root.join("checks"),
            policy,
            check_runner,
            Some(Arc::new(move || for_checks.try_acquire_check_slot())),
            None,
        )?;
        checks.enqueue(1, HookPhase::PostEdit, CheckKind::RustFmt, &worktree)?;
        thread::sleep(Duration::from_millis(75));
        assert_eq!(checks.snapshot()?[0].status, CheckStatus::Queued);
        assert_eq!(studio.active_task_count(), 1);
        release_agent.store(true, Ordering::Release);
        for _ in 0..200 {
            if checks.snapshot()?[0].status == CheckStatus::Succeeded {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(checks.snapshot()?[0].status, CheckStatus::Succeeded);
        assert!(!studio.is_active());
        drop(checks);
        drop(studio);
        fs::remove_dir_all(root)
    }

    #[test]
    fn completed_check_is_visible_only_after_releasing_admission() -> io::Result<()> {
        let (root, policy, worktree) = setup()?;
        let checks_root = root.join("checks");
        let studio = Arc::new(crate::Studio::open(&root)?);
        let for_admission = Arc::clone(&studio);
        let (started, ready) = mpsc::channel();
        let release = Arc::new(AtomicBool::new(false));
        let gate = Arc::clone(&release);
        let runner: Arc<CheckRunner> = Arc::new(move |_, log_root, _, token, _| {
            started.send(()).map_err(io::Error::other)?;
            while !gate.load(Ordering::Acquire) && !token.is_cancelled() {
                thread::sleep(Duration::from_millis(5));
            }
            Ok(RunOutcome {
                run_dir: log_root.to_owned(),
                success: true,
                cancelled: false,
                exit_code: Some(0),
                duration: Duration::ZERO,
                stdout_bytes: 0,
                stderr_bytes: 0,
            })
        });
        let checks = CheckQueue::open_with_runner_and_admission(
            &checks_root,
            policy,
            runner,
            Some(Arc::new(move || for_admission.try_acquire_check_slot())),
            None,
        )?;
        checks.enqueue(1, HookPhase::Manual, CheckKind::RustFmt, &worktree)?;
        ready
            .recv_timeout(Duration::from_secs(3))
            .map_err(io::Error::other)?;

        // Keep the permit's scheduler lock busy until the terminal record is written.
        let held = studio.scheduler.lock().map_err(crate::lock_error)?;
        release.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(3);
        let persisted = loop {
            let journal: CheckJournal =
                serde_json::from_slice(&fs::read(checks_root.join("checks.json"))?)?;
            if journal.records[0].status == CheckStatus::Succeeded {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            thread::sleep(Duration::from_millis(5));
        };

        let (polling, polled) = mpsc::channel();
        let (sending, received) = mpsc::channel();
        let (poll_started, early) = thread::scope(|scope| -> io::Result<_> {
            let queue = &checks;
            let read = scope.spawn(move || -> io::Result<()> {
                polling.send(()).map_err(io::Error::other)?;
                sending.send(queue.snapshot()).map_err(io::Error::other)
            });
            let poll_started = polled.recv_timeout(Duration::from_secs(2));
            let early = received.recv_timeout(Duration::from_millis(200));
            drop(held);
            read.join()
                .map_err(|_| io::Error::other("snapshot thread panicked"))??;
            Ok((poll_started, early))
        })?;
        let final_records = checks.snapshot()?;
        let slot_available = studio.try_acquire_check_slot()?.is_some();
        drop(checks);
        drop(studio);
        fs::remove_dir_all(root)?;

        poll_started.map_err(io::Error::other)?;
        assert!(persisted, "the worker did not persist the finished check");
        assert!(
            matches!(early, Err(mpsc::RecvTimeoutError::Timeout)),
            "check status became visible while its permit was held"
        );
        assert_eq!(final_records[0].status, CheckStatus::Succeeded);
        assert!(slot_available);
        Ok(())
    }

    #[test]
    fn dropping_the_last_queue_handle_releases_a_waiting_worker() -> io::Result<()> {
        let (root, policy, worktree) = setup()?;
        let checks_root = root.join("checks");
        let (polled_tx, polled_rx) = mpsc::sync_channel(1);
        let (lifetime_tx, lifetime_rx) = mpsc::sync_channel::<()>(0);
        let abort = Arc::new(AtomicBool::new(false));
        let abort_worker = Arc::clone(&abort);
        let start = Instant::now();
        let admission: Arc<CheckAdmission> = Arc::new(move || {
            // The worker owns the only sender for this lifetime notification.
            let _alive = &lifetime_tx;
            let _ = polled_tx.try_send(());
            if abort_worker.load(Ordering::Acquire) || start.elapsed() > Duration::from_secs(5) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "test admission stopped",
                ));
            }
            Ok(None)
        });
        let checks = CheckQueue::open_with_runner_and_admission(
            &checks_root,
            policy,
            Arc::new(|_, _, _, _, _| Err(io::Error::other("waiting check ran"))),
            Some(admission),
            None,
        )?;
        let remaining = checks.clone();
        let id = checks.enqueue(1, HookPhase::Manual, CheckKind::RustFmt, &worktree)?;
        polled_rx
            .recv_timeout(Duration::from_secs(2))
            .map_err(io::Error::other)?;
        drop(checks);
        polled_rx
            .recv_timeout(Duration::from_secs(2))
            .map_err(io::Error::other)?;
        assert_eq!(remaining.snapshot()?[0].status, CheckStatus::Queued);

        drop(remaining);
        let exited = matches!(
            lifetime_rx.recv_timeout(Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        if !exited {
            abort.store(true, Ordering::Release);
            assert_eq!(
                lifetime_rx.recv_timeout(Duration::from_secs(2)),
                Err(mpsc::RecvTimeoutError::Disconnected)
            );
        }
        let durable: CheckJournal =
            serde_json::from_slice(&fs::read(checks_root.join("checks.json"))?)?;
        fs::remove_dir_all(root)?;
        assert!(exited, "worker kept waiting without a queue handle");
        assert_eq!(durable.records[0].id, id);
        assert_eq!(durable.records[0].status, CheckStatus::Queued);
        Ok(())
    }

    #[test]
    fn closing_the_queue_leaves_buffered_checks_for_recovery() -> io::Result<()> {
        let (root, policy, worktree) = setup()?;
        let checks_root = root.join("checks");
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (lifetime_tx, lifetime_rx) = mpsc::sync_channel::<()>(0);
        let release = Arc::new(AtomicBool::new(false));
        let release_worker = Arc::clone(&release);
        let runner: Arc<CheckRunner> = Arc::new(move |_, log_root, kind, _, _| {
            let _alive = &lifetime_tx;
            if kind != CheckKind::RustFmt {
                return Err(io::Error::other("buffered check ran after close"));
            }
            started_tx
                .try_send(())
                .map_err(|_| io::Error::other("test did not receive check start"))?;
            let start = Instant::now();
            while !release_worker.load(Ordering::Acquire) {
                if start.elapsed() > Duration::from_secs(5) {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "test did not release running check",
                    ));
                }
                thread::sleep(Duration::from_millis(10));
            }
            fs::create_dir_all(log_root)?;
            Ok(RunOutcome {
                run_dir: log_root.to_owned(),
                exit_code: Some(0),
                success: true,
                cancelled: false,
                duration: start.elapsed(),
                stdout_bytes: 0,
                stderr_bytes: 0,
            })
        });
        let checks = CheckQueue::open_with_runner(&checks_root, policy, runner)?;
        let running = checks.enqueue(1, HookPhase::Manual, CheckKind::RustFmt, &worktree)?;
        let buffered = checks.enqueue(1, HookPhase::Manual, CheckKind::RustClippy, &worktree)?;
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .map_err(io::Error::other)?;
        drop(checks);
        release.store(true, Ordering::Release);
        assert_eq!(
            lifetime_rx.recv_timeout(Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );

        let durable: CheckJournal =
            serde_json::from_slice(&fs::read(checks_root.join("checks.json"))?)?;
        fs::remove_dir_all(root)?;
        assert_eq!(durable.records[0].id, running);
        assert_eq!(durable.records[0].status, CheckStatus::Succeeded);
        assert_eq!(durable.records[1].id, buffered);
        assert_eq!(durable.records[1].status, CheckStatus::Queued);
        Ok(())
    }

    #[test]
    fn forbids_checking_arbitrary_paths_and_disabled_recipes() -> io::Result<()> {
        let (root, policy, worktree) = setup()?;
        let checks = CheckQueue::open(root.join("checks"), policy)?;
        assert!(checks
            .enqueue(2, HookPhase::Manual, CheckKind::RustFmt, &worktree)
            .is_err());
        assert!(checks
            .enqueue(1, HookPhase::PreMerge, CheckKind::RustTest, &worktree)
            .is_err());
        drop(checks);
        fs::remove_dir_all(root)
    }
}
