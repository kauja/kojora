//! Kojora Studio: bot-first native desktop user interface.
//! The headless kojora-studio crate owns storage and execution.

mod actions;
mod output;
mod overview;
mod task_list;

use actions::{ActionOutcome, Actions};
use eframe::egui;
use kojora_studio::{
    checks::{CheckKind, CheckStatus, HookPhase},
    default_data_dir,
    worker::{StudioConnection, WorkerStatus},
    AgentMode, AgentOutput, AgentProvider, StudioState, TaskRecord, TaskStatus, MAX_PROMPT_BYTES,
};
use output::{OutputArea, OutputReads, OutputSource};
use overview::{OverviewRefresh, StudioOverview};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};
use task_list::TaskList;

const COLOR_ACCENT: egui::Color32 = egui::Color32::from_rgb(114, 184, 255);
const COLOR_SUCCESS: egui::Color32 = egui::Color32::from_rgb(112, 215, 160);
const COLOR_ERROR: egui::Color32 = egui::Color32::from_rgb(250, 133, 130);
const WORKER_RETRY_DELAY: Duration = Duration::from_millis(1500);
const CONVERSATION_PAGE_SIZE: usize = 60;
const MAX_OPEN_DRAFTS: usize = 32;

struct WorkerStartup {
    socket: PathBuf,
    retry_at: Instant,
    attempt: Option<mpsc::Receiver<io::Result<StudioConnection>>>,
    error: Option<String>,
}

impl WorkerStartup {
    fn poll(&mut self, ctx: &egui::Context, now: Instant) -> Option<StudioConnection> {
        if let Some(attempt) = &self.attempt {
            let result = match attempt.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err(io::Error::other("Worker connection thread stopped"))
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(WORKER_RETRY_DELAY);
                    return None;
                }
            };
            self.attempt = None;
            match result {
                Ok(studio) => return Some(studio),
                Err(error) => {
                    self.error = Some(error.to_string());
                    self.retry_at = now + WORKER_RETRY_DELAY;
                }
            }
        }

        if now >= self.retry_at {
            let socket = self.socket.clone();
            let ctx = ctx.clone();
            let (sender, receiver) = mpsc::channel();
            let spawn = thread::Builder::new()
                .name("kojora-connect-worker".into())
                .spawn(move || {
                    let result = StudioConnection::connect_worker(socket);
                    let _ = sender.send(result);
                    ctx.request_repaint();
                });
            match spawn {
                Ok(_) => self.attempt = Some(receiver),
                Err(error) => {
                    self.error = Some(error.to_string());
                    self.retry_at = now + WORKER_RETRY_DELAY;
                }
            }
        }
        ctx.request_repaint_after(if self.attempt.is_some() {
            WORKER_RETRY_DELAY
        } else {
            self.retry_at.saturating_duration_since(now)
        });
        None
    }
}

enum DiffPreview {
    Loading(mpsc::Receiver<Result<String, String>>),
    Ready(Result<String, String>),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum InspectorOutput {
    #[default]
    Agent,
    Check(u64),
    Diff,
}

struct DesktopApp {
    studio: Option<Arc<StudioConnection>>,
    overview: OverviewRefresh,
    actions: Actions,
    worker_startup: Option<WorkerStartup>,
    error: Option<String>,
    selected_bot: Option<u64>,
    selected_task: Option<u64>,
    inspector_output: InspectorOutput,
    history_page: usize,
    scroll_to_task: Option<u64>,
    show_all_tasks: bool,
    task_list: TaskList,
    outputs: OutputReads,
    adding_bot: bool,
    new_bot_name: String,
    new_workspace: String,
    new_provider: AgentProvider,
    new_profile: String,
    drafts: BTreeMap<u64, String>,
    task_composer_open: bool,
    focus_prompt: bool,
    notice: String,
    show_stderr: bool,
    show_raw_events: bool,
    diff_preview: Option<(u64, DiffPreview)>,
    edit_mode: bool,
    confirm_edit: bool,
}

impl DesktopApp {
    fn new(target: LaunchTarget) -> Self {
        let (studio, worker_startup, error) = match target {
            LaunchTarget::Worker(socket) => (
                None,
                Some(WorkerStartup {
                    socket,
                    retry_at: Instant::now(),
                    attempt: None,
                    error: None,
                }),
                None,
            ),
            LaunchTarget::Local(root) => match StudioConnection::open_local(root) {
                Ok(studio) => (Some(Arc::new(studio)), None, None),
                Err(error) => (None, None, Some(error.to_string())),
            },
        };
        Self {
            studio,
            overview: OverviewRefresh::default(),
            actions: Actions::default(),
            worker_startup,
            error,
            selected_bot: None,
            selected_task: None,
            inspector_output: InspectorOutput::default(),
            history_page: 0,
            scroll_to_task: None,
            show_all_tasks: false,
            task_list: TaskList::default(),
            outputs: OutputReads::default(),
            adding_bot: false,
            new_bot_name: String::new(),
            new_workspace: std::env::current_dir()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            new_provider: AgentProvider::default(),
            new_profile: String::new(),
            drafts: BTreeMap::new(),
            task_composer_open: false,
            focus_prompt: false,
            notice: String::new(),
            show_stderr: false,
            show_raw_events: false,
            diff_preview: None,
            edit_mode: false,
            confirm_edit: false,
        }
    }

    fn select_task(&mut self, task: Option<u64>) {
        if self.selected_task != task {
            self.selected_task = task;
            self.inspector_output = InspectorOutput::Agent;
            self.show_stderr = false;
            self.show_raw_events = false;
        }
    }

    fn open_task_conversation(&mut self, state: &StudioState, task: &TaskRecord) {
        self.selected_bot = Some(task.bot_id);
        self.history_page = state
            .tasks
            .iter()
            .rev()
            .filter(|other| other.bot_id == task.bot_id)
            .position(|other| other.id == task.id)
            .map_or(0, |position| position / CONVERSATION_PAGE_SIZE);
        self.scroll_to_task = Some(task.id);
        self.show_all_tasks = false;
        self.task_composer_open = false;
        self.edit_mode = false;
    }

    fn start_action(
        &mut self,
        ctx: &egui::Context,
        waiting: &str,
        failure: &'static str,
        run: impl FnOnce(&StudioConnection) -> io::Result<ActionOutcome> + Send + 'static,
    ) {
        let Some(studio) = self.studio.clone() else {
            return;
        };
        self.notice = match self.actions.start(ctx, failure, move || run(&studio)) {
            Ok(()) => waiting.into(),
            Err(error) => format!("{failure}: {error}"),
        };
    }

    fn apply_action_result(&mut self) {
        let Some(result) = self.actions.poll() else {
            return;
        };
        if result.is_ok() {
            self.overview.invalidate();
        }
        match result {
            Ok(ActionOutcome::BotCreated(id)) => {
                self.selected_bot = Some(id);
                self.show_all_tasks = false;
                self.task_composer_open = false;
                self.select_task(None);
                self.history_page = 0;
                self.adding_bot = false;
                self.new_bot_name.clear();
                self.new_profile.clear();
                self.edit_mode = false;
                self.notice = "Bot created.".into();
            }
            Ok(ActionOutcome::TaskStarted { task_id, bot_id }) => {
                self.select_task(Some(task_id));
                self.notice = format!("Task #{task_id} started.");
                self.drafts.remove(&bot_id);
                self.task_composer_open = false;
            }
            Ok(ActionOutcome::Notice(message)) | Err(message) => self.notice = message,
        }
    }

    fn create_bot(&mut self, ctx: &egui::Context) {
        let name = self.new_bot_name.clone();
        let workspace = PathBuf::from(&self.new_workspace);
        let profile = PathBuf::from(&self.new_profile);
        let provider = self.new_provider;
        self.start_action(
            ctx,
            "Creating bot…",
            "Could not create bot",
            move |studio| {
                studio
                    .add_bot_with_provider(&name, workspace, profile, provider)
                    .map(ActionOutcome::BotCreated)
            },
        );
    }

    fn send_prompt(&mut self, ctx: &egui::Context) {
        let Some(bot_id) = self.selected_bot else {
            self.notice = "Select or create a bot first.".into();
            return;
        };
        let mode = if self.edit_mode {
            AgentMode::EditWorktree
        } else {
            AgentMode::Inspect
        };
        let Some(prompt) = self.drafts.get(&bot_id).cloned() else {
            return;
        };
        self.start_action(
            ctx,
            "Submitting task…",
            "Could not launch agent",
            move |studio| {
                studio
                    .submit_with_mode(bot_id, &prompt, mode)
                    .map(|task_id| ActionOutcome::TaskStarted { task_id, bot_id })
            },
        );
    }

    fn sidebar(&mut self, ui: &mut egui::Ui, state: &StudioState) {
        ui.add_space(12.0);
        ui.heading(egui::RichText::new("KOJORA").color(COLOR_ACCENT).size(22.0));
        ui.label(
            egui::RichText::new("Software Factory / Local MVP")
                .weak()
                .small(),
        );
        ui.add_space(14.0);
        if ui
            .selectable_label(self.show_all_tasks, "All tasks")
            .clicked()
        {
            self.show_all_tasks = true;
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.strong("Bots");
            if ui.small_button("+ New").clicked() {
                self.adding_bot = !self.adding_bot;
            }
        });
        ui.separator();

        let reserved_footer_height = 68.0;
        let list_height = (ui.available_height() - reserved_footer_height).max(100.0);
        egui::ScrollArea::vertical()
            .id_salt("bot-list")
            .max_height(list_height)
            .show(ui, |ui| {
                for bot in &state.bots {
                    let selected = !self.show_all_tasks && self.selected_bot == Some(bot.id);
                    let label = format!("◉  {}", bot.name);
                    if ui.selectable_label(selected, label).clicked() {
                        self.selected_bot = Some(bot.id);
                        self.show_all_tasks = false;
                        self.task_composer_open = false;
                        self.select_task(None);
                        self.history_page = 0;
                        self.edit_mode = false;
                    }
                    ui.label(
                        egui::RichText::new(format!("     {} · #{}", bot.provider.label(), bot.id))
                            .weak()
                            .small(),
                    );
                    ui.add_space(7.0);
                }
                if self.adding_bot {
                    ui.separator();
                    ui.strong("New bot");
                    ui.label("Name");
                    ui.text_edit_singleline(&mut self.new_bot_name);
                    ui.label("Workspace (absolute path)");
                    ui.text_edit_singleline(&mut self.new_workspace);
                    egui::ComboBox::from_id_salt("new-bot-provider")
                        .selected_text(self.new_provider.label())
                        .show_ui(ui, |ui| {
                            for provider in AgentProvider::ALL {
                                ui.selectable_value(
                                    &mut self.new_provider,
                                    provider,
                                    provider.label(),
                                );
                            }
                        });
                    ui.label("Account profile (absolute path)");
                    ui.text_edit_singleline(&mut self.new_profile);
                    ui.label(
                        egui::RichText::new(
                            "Use an existing 0700 private profile, outside the workspace.",
                        )
                        .small()
                        .weak(),
                    );
                    if ui.button("Create bot").clicked() {
                        self.create_bot(ui.ctx());
                    }
                }
            });

        ui.separator();
        if let Some(studio) = &self.studio {
            ui.label(
                egui::RichText::new(studio.data_dir().to_string_lossy().to_string())
                    .small()
                    .weak(),
            );
        }
    }

    fn header(&mut self, ui: &mut egui::Ui, state: &StudioState, status: &WorkerStatus) {
        ui.horizontal(|ui| {
            ui.heading("Studio");
            ui.separator();
            let label = if self.show_all_tasks {
                "All tasks"
            } else {
                self.selected_bot
                    .and_then(|id| state.bots.iter().find(|bot| bot.id == id))
                    .map_or("Select a Bot", |bot| bot.name.as_str())
            };
            ui.label(label);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let stop_target = status
                    .active_tasks
                    .iter()
                    .find(|task| Some(task.task_id) == self.selected_task)
                    .or_else(|| status.active_tasks.first());
                if let Some(task) = stop_target {
                    let task_id = task.task_id;
                    if task.cancellation_requested {
                        ui.colored_label(COLOR_ERROR, format!("Stopping task #{task_id}…"));
                    } else if ui
                        .add_enabled(
                            !self.actions.is_busy(),
                            egui::Button::new(format!("Stop task #{task_id}")),
                        )
                        .clicked()
                    {
                        self.start_action(
                            ui.ctx(),
                            "Requesting cancellation…",
                            "Could not stop task",
                            move |studio| {
                                studio.cancel_task(task_id)?;
                                Ok(ActionOutcome::Notice(format!(
                                    "Cancellation requested for task #{task_id}."
                                )))
                            },
                        );
                    }
                }
                if status.active_count > 0 {
                    ui.spinner();
                    ui.colored_label(
                        COLOR_ACCENT,
                        format!(
                            "Active tasks {}/{}",
                            status.active_count, status.concurrency
                        ),
                    );
                } else if status.checks_pending > 0 {
                    ui.spinner();
                    ui.label("Local checks pending");
                } else {
                    ui.colored_label(COLOR_SUCCESS, "Ready");
                }
            });
        });
        if !self.notice.is_empty() {
            ui.label(egui::RichText::new(&self.notice).small().weak());
        }
        if let Some(error) = &status.last_error {
            ui.colored_label(COLOR_ERROR, error);
        }
    }

    fn conversation(&mut self, ui: &mut egui::Ui, state: &StudioState, status: &WorkerStatus) {
        let selected = self.selected_bot;
        let Some(bot_id) = selected else {
            ui.vertical_centered(|ui| {
                ui.add_space(95.0);
                ui.heading("Your software factory starts with a Bot");
                ui.label("Create a Bot, select a provider and account profile, then send a task.");
            });
            return;
        };

        let Some(bot) = state.bots.iter().find(|bot| bot.id == bot_id) else {
            return;
        };
        ui.small(format!("Workspace: {}", bot.workspace.display()));
        ui.small(format!("Account profile: {}", bot.profile_dir.display()));
        ui.separator();

        let tasks: Vec<&TaskRecord> = state
            .tasks
            .iter()
            .filter(|task| task.bot_id == bot_id)
            .collect();

        let max_page = tasks.len().saturating_sub(1) / CONVERSATION_PAGE_SIZE;
        self.history_page = self.history_page.min(max_page);
        ui.horizontal(|ui| {
            if ui
                .add_enabled(self.history_page > 0, egui::Button::new("Newer"))
                .clicked()
            {
                self.history_page -= 1;
            }
            ui.label(format!(
                "History page {} / {}",
                self.history_page + 1,
                max_page + 1
            ));
            if ui
                .add_enabled(self.history_page < max_page, egui::Button::new("Older"))
                .clicked()
            {
                self.history_page += 1;
            }
        });
        let end = tasks
            .len()
            .saturating_sub(self.history_page * CONVERSATION_PAGE_SIZE);
        let page = &tasks[end.saturating_sub(CONVERSATION_PAGE_SIZE)..end];
        let scroll_to_task = self.scroll_to_task.take();

        egui::ScrollArea::vertical()
            .id_salt(("conversation", self.history_page))
            .auto_shrink([false, false])
            .stick_to_bottom(self.history_page == 0)
            .show(ui, |ui| {
                if tasks.is_empty() {
                    ui.add_space(60.0);
                    ui.vertical_centered(|ui| {
                        ui.heading("No tasks yet");
                        ui.label("Describe what you want the agent to inspect.");
                    });
                }
                for task in page {
                    let selected = self.selected_task == Some(task.id);
                    let card = ui.group(|ui| {
                        ui.horizontal(|ui| {
                            if ui
                                .selectable_label(selected, format!("Task #{}", task.id))
                                .clicked()
                            {
                                self.select_task(Some(task.id));
                            }
                            status_label(ui, task.status);
                        });
                        ui.label(&task.prompt);
                        if task.mode == AgentMode::EditWorktree {
                            ui.label(
                                egui::RichText::new("Isolated edit workspace")
                                    .color(COLOR_ACCENT)
                                    .small(),
                            );
                        }
                        if let Some(Ok(AgentOutput::Message(response))) =
                            self.agent_output(task, bot.provider, OutputArea::Conversation)
                        {
                            ui.separator();
                            ui.label(
                                egui::RichText::new(bot.provider.label())
                                    .color(COLOR_ACCENT)
                                    .strong(),
                            );
                            ui.label(response);
                        } else if task.status == TaskStatus::Running {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                let stopping = status.active_tasks.iter().any(|active| {
                                    active.task_id == task.id && active.cancellation_requested
                                });
                                ui.label(if stopping {
                                    "Stopping the agent and collecting logs..."
                                } else {
                                    "The agent is processing this task..."
                                });
                            });
                        } else {
                            ui.label(
                                egui::RichText::new("Select this task to inspect logs and status.")
                                    .weak()
                                    .small(),
                            );
                        }
                    });
                    if scroll_to_task == Some(task.id) {
                        card.response.scroll_to_me(Some(egui::Align::Center));
                    }
                    ui.add_space(10.0);
                }
            });
    }

    fn agent_output(
        &mut self,
        task: &TaskRecord,
        provider: AgentProvider,
        area: OutputArea,
    ) -> Option<&io::Result<AgentOutput>> {
        self.outputs.get(
            OutputSource::Agent(task.id, provider),
            task_output_is_complete(task.status),
            Instant::now(),
            area,
        )
    }

    fn inspector(&mut self, ui: &mut egui::Ui, view: &StudioOverview) {
        let StudioOverview {
            state,
            status,
            checks,
        } = view;
        ui.add_space(12.0);
        ui.heading("Run inspector");
        ui.separator();
        let Some(task_id) = self.selected_task else {
            ui.label("Select a task to inspect its Run, Session and log output.");
            return;
        };
        let Some(task) = state.tasks.iter().find(|task| task.id == task_id) else {
            self.select_task(None);
            return;
        };
        ui.strong(format!("Task #{}", task.id));
        status_label(ui, task.status);
        if self.show_all_tasks
            && state.bots.iter().any(|bot| bot.id == task.bot_id)
            && ui.small_button("Open bot conversation").clicked()
        {
            self.open_task_conversation(state, task);
        }
        let mut selected_check = None;
        if let Some(run) = state.runs.iter().find(|run| run.id == task.run_id) {
            ui.add_space(8.0);
            egui::Grid::new("run_metadata")
                .num_columns(2)
                .show(ui, |ui| {
                    ui.label("Bot");
                    ui.label(format!("#{}", task.bot_id));
                    ui.end_row();
                    ui.label("Run");
                    ui.label(format!("#{}", run.id));
                    ui.end_row();
                    ui.label("Session");
                    ui.label(format!("#{}", run.session_id));
                    ui.end_row();
                    ui.label("Exit code");
                    ui.label(
                        run.exit_code
                            .map_or_else(|| "—".to_owned(), |exit| exit.to_string()),
                    );
                    ui.end_row();
                    ui.label("Status");
                    ui.label(run.status.label());
                    ui.end_row();
                });
            if let Some(error) = &run.error {
                ui.add_space(6.0);
                ui.colored_label(COLOR_ERROR, error);
            }
            if let Some(worktree) = &run.worktree_dir {
                ui.separator();
                ui.label("Isolated Git worktree");
                ui.small(worktree.to_string_lossy().to_string());
                if ui.small_button("Copy worktree path").clicked() {
                    ui.ctx().copy_text(worktree.to_string_lossy().to_string());
                }
            }
            if run.worktree_dir.is_some() && task.status != TaskStatus::Running {
                if status.checks_enabled {
                    ui.separator();
                    ui.label("Central checks (trusted worktrees only)");
                    ui.horizontal_wrapped(|ui| {
                        for (name, kind) in [
                            ("Queue fmt", CheckKind::RustFmt),
                            ("Queue clippy", CheckKind::RustClippy),
                            ("Queue tests", CheckKind::RustTest),
                        ] {
                            if ui
                                .add_enabled(
                                    !self.actions.is_busy(),
                                    egui::Button::new(name).small(),
                                )
                                .clicked()
                            {
                                self.start_action(
                                    ui.ctx(),
                                    "Queuing check…",
                                    "Cannot queue check",
                                    move |studio| {
                                        let id =
                                            studio.queue_check(task_id, HookPhase::Manual, kind)?;
                                        Ok(ActionOutcome::Notice(format!(
                                            "Check #{id} queued by Worker"
                                        )))
                                    },
                                );
                            }
                        }
                    });
                }
                match checks {
                    Some(Ok(checks)) => {
                        for check in checks.iter().rev().filter(|r| r.task_id == task_id).take(5) {
                            ui.selectable_value(
                                &mut self.inspector_output,
                                InspectorOutput::Check(check.id),
                                format!("#{} {:?}: {:?}", check.id, check.kind, check.status),
                            );
                        }
                        if let InspectorOutput::Check(check_id) = self.inspector_output {
                            selected_check = checks
                                .iter()
                                .find(|check| check.id == check_id && check.task_id == task_id);
                            if selected_check.is_none() {
                                self.inspector_output = InspectorOutput::Agent;
                            }
                        }
                    }
                    Some(Err(error)) => {
                        ui.colored_label(COLOR_ERROR, format!("Cannot load checks: {error}"));
                    }
                    None => {}
                }
            }
            if let Some(dir) = &run.run_dir {
                ui.separator();
                ui.label("Run directory");
                ui.small(dir.to_string_lossy().to_string());
                if ui.small_button("Copy path").clicked() {
                    ui.ctx().copy_text(dir.to_string_lossy().to_string());
                }
            }
        }

        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.selectable_value(
                &mut self.inspector_output,
                InspectorOutput::Agent,
                "Agent log",
            );
            if task.mode == AgentMode::EditWorktree {
                ui.selectable_value(
                    &mut self.inspector_output,
                    InspectorOutput::Diff,
                    "Worktree diff",
                );
            }
        });

        if self.inspector_output == InspectorOutput::Diff {
            ui.separator();
            if task.status == TaskStatus::Running {
                ui.label("The worktree diff is available after the task finishes.");
            } else {
                self.worktree_diff(ui, task_id);
            }
            return;
        }

        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.show_stderr, false, "Stdout");
            ui.selectable_value(&mut self.show_stderr, true, "Stderr");
            if self.inspector_output == InspectorOutput::Agent && !self.show_stderr {
                ui.checkbox(&mut self.show_raw_events, "Raw JSONL");
            }
        });
        ui.separator();

        let output_result = if let InspectorOutput::Check(check_id) = self.inspector_output {
            let complete = selected_check.is_some_and(|check| {
                matches!(
                    check.status,
                    CheckStatus::Succeeded | CheckStatus::Failed | CheckStatus::Cancelled
                )
            });
            self.outputs.get(
                OutputSource::CheckLog(check_id, self.show_stderr),
                complete,
                Instant::now(),
                OutputArea::Inspector,
            )
        } else if !self.show_stderr && !self.show_raw_events {
            let provider = state
                .bots
                .iter()
                .find(|bot| bot.id == task.bot_id)
                .map_or(AgentProvider::default(), |bot| bot.provider);
            self.agent_output(task, provider, OutputArea::Inspector)
        } else {
            self.outputs.get(
                OutputSource::TaskLog(task_id, self.show_stderr),
                task_output_is_complete(task.status),
                Instant::now(),
                OutputArea::Inspector,
            )
        };
        match output_result {
            Some(Ok(AgentOutput::Message(output) | AgentOutput::Raw(output))) => {
                egui::ScrollArea::vertical()
                    .id_salt("inspector")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if output.is_empty() {
                            ui.label(egui::RichText::new("No output yet").weak());
                        } else {
                            ui.add(
                                egui::Label::new(egui::RichText::new(output).monospace()).wrap(),
                            );
                        }
                    });
            }
            Some(Err(error)) => {
                ui.colored_label(COLOR_ERROR, error.to_string());
            }
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Loading output…");
                });
            }
        }
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new(
                "This view shows the latest output. Logs may contain sensitive model output.",
            )
            .small()
            .weak(),
        );
    }

    fn worktree_diff(&mut self, ui: &mut egui::Ui, task_id: u64) {
        if let Some((id, DiffPreview::Loading(receiver))) = &self.diff_preview {
            let result = match receiver.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err("Worktree diff worker stopped.".into())
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ui.spinner();
                    return;
                }
            };
            self.diff_preview = Some((*id, DiffPreview::Ready(result)));
        }
        if let Some((id, DiffPreview::Ready(result))) = &self.diff_preview {
            if *id == task_id && !ui.small_button("Refresh diff").clicked() {
                match result {
                    Ok(output) => {
                        egui::ScrollArea::vertical()
                            .id_salt("worktree_diff")
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(egui::RichText::new(output).monospace())
                                        .wrap(),
                                );
                            });
                    }
                    Err(error) => {
                        ui.colored_label(COLOR_ERROR, error);
                    }
                }
                return;
            }
        }
        let Some(studio) = self.studio.clone() else {
            return;
        };
        let ctx = ui.ctx().clone();
        let (sender, receiver) = mpsc::channel();
        let spawn = thread::Builder::new()
            .name("kojora-worktree-diff".into())
            .spawn(move || {
                let result = studio
                    .read_worktree_diff(task_id)
                    .map_err(|error| error.to_string());
                let _ = sender.send(result);
                ctx.request_repaint();
            });
        self.diff_preview = Some((
            task_id,
            match spawn {
                Ok(_) => DiffPreview::Loading(receiver),
                Err(error) => DiffPreview::Ready(Err(error.to_string())),
            },
        ));
        ui.spinner();
        ui.ctx().request_repaint();
    }

    fn composer(&mut self, ui: &mut egui::Ui, state: &StudioState, status: &WorkerStatus) {
        if self.show_all_tasks {
            let previous_bot = self.selected_bot;
            ui.horizontal_wrapped(|ui| {
                ui.strong("Send to");
                let destination = state
                    .bots
                    .iter()
                    .find(|bot| Some(bot.id) == self.selected_bot);
                egui::ComboBox::from_id_salt("task-destination")
                    .selected_text(destination.map_or_else(
                        || "Choose a bot".to_owned(),
                        |bot| format!("{} · #{}", bot.name, bot.id),
                    ))
                    .show_ui(ui, |ui| {
                        for bot in &state.bots {
                            ui.selectable_value(
                                &mut self.selected_bot,
                                Some(bot.id),
                                format!("{} · #{}", bot.name, bot.id),
                            );
                        }
                    });
                if ui.small_button("Close composer").clicked() {
                    self.task_composer_open = false;
                    self.edit_mode = false;
                }
            });
            if previous_bot != self.selected_bot {
                self.edit_mode = false;
            }
            if !self.task_composer_open {
                return;
            }
        }
        let Some(bot) = state
            .bots
            .iter()
            .find(|bot| Some(bot.id) == self.selected_bot)
        else {
            return;
        };
        let bot_id = bot.id;
        let provider = bot.provider;
        if self.show_all_tasks {
            ui.add(
                egui::Label::new(egui::RichText::new(bot.workspace.display().to_string()).weak())
                    .truncate(),
            );
        }
        let supports_edits = provider.edit_adapter().is_some();
        if !supports_edits {
            self.edit_mode = false;
        }
        let slots_available = status.active_count < status.concurrency;
        ui.horizontal(|ui| {
            ui.colored_label(COLOR_ACCENT, provider.label());
            ui.label(
                egui::RichText::new(if self.edit_mode {
                    "Isolated worktree · workspace-write · opt-in"
                } else {
                    "Read-only · non-interactive · local"
                })
                .weak()
                .small(),
            );
        });
        if supports_edits {
            ui.checkbox(
                &mut self.edit_mode,
                "Allow edits in a separate Git worktree",
            );
        }
        if self.edit_mode {
            ui.colored_label(
                COLOR_ERROR,
                "Requires a trusted Git repository. Changes stay in Studio's worktree until reviewed.",
            );
        }
        if self.drafts.len() >= MAX_OPEN_DRAFTS && !self.drafts.contains_key(&bot_id) {
            ui.label("Send or clear an existing draft to start another.");
            return;
        }
        let draft = self.drafts.entry(bot_id).or_default();
        let editor = ui.add(
            egui::TextEdit::multiline(draft)
                .id_salt(("task-prompt", bot_id))
                .hint_text("Describe the work and how to tell when it is done…")
                .char_limit(MAX_PROMPT_BYTES)
                .desired_width(f32::INFINITY)
                .desired_rows(3),
        );
        if std::mem::take(&mut self.focus_prompt) {
            editor.request_focus();
        }
        let has_prompt = !draft.trim().is_empty();
        let prompt_fits = draft.len() <= MAX_PROMPT_BYTES;
        if draft.is_empty() {
            self.drafts.remove(&bot_id);
        }
        if !prompt_fits {
            ui.colored_label(
                COLOR_ERROR,
                "Shorten the task description to 32 KiB or less.",
            );
        }
        ui.horizontal(|ui| {
            let ready = !self.confirm_edit
                && !self.actions.is_busy()
                && slots_available
                && has_prompt
                && prompt_fits;
            let shortcut =
                ui.input(|input| input.modifiers.command && input.key_pressed(egui::Key::Enter));
            if (ui
                .add_enabled(ready, egui::Button::new("Send task"))
                .clicked()
                || shortcut && ready)
                && ready
            {
                if self.edit_mode {
                    self.confirm_edit = true;
                } else {
                    self.send_prompt(ui.ctx());
                }
            }
            ui.label(egui::RichText::new("Cmd/Ctrl+Enter to send").small().weak());
            if !slots_available {
                ui.label("Task slots full");
            }
        });
    }
}

impl eframe::App for DesktopApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Some(startup) = &mut self.worker_startup {
            if let Some(studio) = startup.poll(ctx, Instant::now()) {
                self.studio = Some(Arc::new(studio));
                self.worker_startup = None;
            } else {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.heading("Waiting for Kojora Worker");
                    ui.label(startup.socket.display().to_string());
                    if let Some(error) = &startup.error {
                        ui.colored_label(COLOR_ERROR, error);
                    }
                    ui.label("Start the Worker to connect automatically.");
                });
                return;
            }
        }

        if let Some(error) = &self.error {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.heading("Kojora Studio could not open");
                ui.colored_label(COLOR_ERROR, error);
                ui.label("Check that the data directory is private and not locked by another Studio instance.");
            });
            return;
        }

        let Some(studio) = self.studio.clone() else {
            return;
        };
        self.apply_action_result();
        let log_studio = Arc::clone(&studio);
        let overview = self.overview.poll(ctx, Instant::now(), move || {
            let status = studio.status()?;
            let state = studio.snapshot()?;
            let read_checks = matches!(studio.as_ref(), StudioConnection::Worker(_))
                .then_some(|| studio.checks());
            Ok(StudioOverview::from_snapshot(status, state, read_checks))
        });
        let view = match overview {
            Some(Ok(view)) => view,
            Some(Err(error)) => {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.heading("Studio connection unavailable");
                    ui.colored_label(COLOR_ERROR, error);
                    ui.label("Retrying connection…");
                });
                return;
            }
            None => {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.spinner();
                    ui.label("Loading Studio…");
                });
                return;
            }
        };
        let StudioOverview { status, state, .. } = view.as_ref();
        if self.selected_bot.is_none() {
            self.selected_bot = state.bots.first().map(|bot| bot.id);
        }
        self.outputs.start_frame(Instant::now());

        egui::TopBottomPanel::top("top_bar")
            .min_height(68.0)
            .show(ctx, |ui| {
                ui.add_space(7.0);
                self.header(ui, state, status);
            });

        egui::SidePanel::left("bots")
            .resizable(true)
            .default_width(240.0)
            .min_width(190.0)
            .show(ctx, |ui| {
                ui.add_enabled_ui(!self.confirm_edit && !self.actions.is_busy(), |ui| {
                    self.sidebar(ui, state)
                });
            });

        egui::SidePanel::right("inspector")
            .resizable(true)
            .default_width(330.0)
            .min_width(260.0)
            .show(ctx, |ui| self.inspector(ui, &view));

        if !self.show_all_tasks {
            egui::TopBottomPanel::bottom("composer")
                .resizable(false)
                .min_height(130.0)
                .show(ctx, |ui| {
                    ui.add_space(8.0);
                    ui.add_enabled_ui(!self.confirm_edit && !self.actions.is_busy(), |ui| {
                        self.composer(ui, state, status)
                    });
                    ui.add_space(7.0);
                });
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            if self.show_all_tasks {
                if self.task_composer_open {
                    ui.group(|ui| {
                        ui.add_enabled_ui(!self.confirm_edit && !self.actions.is_busy(), |ui| {
                            self.composer(ui, state, status);
                        });
                    });
                    ui.add_space(8.0);
                } else if state.bots.is_empty() {
                    if ui
                        .add_enabled(!self.actions.is_busy(), egui::Button::new("Create a bot"))
                        .clicked()
                    {
                        self.adding_bot = true;
                    }
                } else if ui
                    .add_enabled(!self.actions.is_busy(), egui::Button::new("New task"))
                    .clicked()
                {
                    self.task_composer_open = true;
                    self.focus_prompt = true;
                    self.edit_mode = false;
                }
                if let Some(task) = self.task_list.show(ui, state, self.selected_task) {
                    self.select_task(Some(task));
                }
            } else {
                self.conversation(ui, state, status);
            }
        });

        if self.confirm_edit {
            let modal = egui::Modal::new(egui::Id::new("confirm-isolated-edit")).show(ctx, |ui| {
                ui.heading("Confirm isolated edit run");
                if let Some(bot) = state
                    .bots
                    .iter()
                    .find(|bot| Some(bot.id) == self.selected_bot)
                {
                    ui.label(format!("Send to {} · #{}", bot.name, bot.id));
                }
                ui.label("Codex may change files inside a separate detached Git worktree.");
                ui.label("This must be a trusted project. No automatic commit, push or merge.");
                ui.colored_label(
                    COLOR_ERROR,
                    "The workspace-write sandbox is not a complete security boundary.",
                );
                ui.horizontal(|ui| {
                    let approved = ui.button("Confirm and run").clicked();
                    let cancelled = ui.button("Cancel").clicked();
                    (approved, cancelled)
                })
                .inner
            });
            let (approved, cancelled) = modal.inner;
            self.confirm_edit = !(approved || cancelled || modal.should_close());
            if approved {
                self.send_prompt(ctx);
            }
        }
        self.outputs
            .finish_frame(ctx, Instant::now(), move |source| source.read(&log_studio));
    }
}

/// Use an OS-installed CJK font when available; no font files are shipped.
fn install_cjk_fallback(ctx: &egui::Context) {
    let mut candidates = Vec::new();
    if let Some(custom) = std::env::var_os("KOJORA_GUI_FONT") {
        candidates.push(PathBuf::from(custom));
    }
    if cfg!(target_os = "macos") {
        candidates.extend([
            PathBuf::from("/System/Library/Fonts/ヒラギノ角ゴシック W3.ttc"),
            PathBuf::from("/System/Library/Fonts/Hiragino Sans GB.ttc"),
            PathBuf::from("/Library/Fonts/Arial Unicode.ttf"),
        ]);
    }
    if cfg!(target_os = "linux") {
        candidates.extend([
            PathBuf::from("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc"),
            PathBuf::from("/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc"),
            PathBuf::from("/usr/share/fonts/opentype/noto/NotoSansJP-Regular.otf"),
        ]);
    }
    let font = candidates.into_iter().find_map(|path| {
        let metadata = std::fs::metadata(&path).ok()?;
        if !metadata.is_file() || metadata.len() > 40 * 1024 * 1024 {
            return None;
        }
        std::fs::read(path).ok()
    });
    if let Some(font) = font {
        let mut fonts = egui::FontDefinitions::default();
        fonts
            .font_data
            .insert("kojora-cjk".into(), egui::FontData::from_owned(font).into());
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts
                .families
                .entry(family)
                .or_default()
                .push("kojora-cjk".to_owned());
        }
        ctx.set_fonts(fonts);
    }
}

fn task_output_is_complete(status: TaskStatus) -> bool {
    matches!(
        status,
        TaskStatus::Succeeded | TaskStatus::Failed | TaskStatus::Cancelled
    )
}

fn status_label(ui: &mut egui::Ui, status: TaskStatus) {
    let color = match status {
        TaskStatus::Succeeded => COLOR_SUCCESS,
        TaskStatus::Running => COLOR_ACCENT,
        TaskStatus::Cancelled => egui::Color32::GRAY,
        TaskStatus::Failed | TaskStatus::Interrupted => COLOR_ERROR,
    };
    ui.colored_label(color, status.label());
}

const USAGE: &str =
    "Usage: kojora-desktop [--data-dir ABSOLUTE_DIR] [--worker-socket ABSOLUTE_SOCKET]";

#[derive(Debug, PartialEq, Eq)]
enum LaunchTarget {
    Local(PathBuf),
    Worker(PathBuf),
}

fn launch_target(
    mut args: impl Iterator<Item = OsString>,
    default_path: impl FnOnce() -> io::Result<PathBuf>,
) -> io::Result<Option<LaunchTarget>> {
    let mut data_dir = None;
    let mut worker_socket = None;
    while let Some(arg) = args.next() {
        let destination = match arg.to_string_lossy().as_ref() {
            "--data-dir" => &mut data_dir,
            "--worker-socket" => &mut worker_socket,
            "-h" | "--help" => return Ok(None),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unknown argument {arg:?}; run kojora-desktop --help"),
                ))
            }
        };
        let path = args.next().map(PathBuf::from).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{arg:?} requires an absolute path"),
            )
        })?;
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{arg:?} requires an absolute path"),
            ));
        }
        *destination = Some(path);
    }
    let target = match worker_socket {
        Some(socket) => LaunchTarget::Worker(socket),
        None => LaunchTarget::Local(data_dir.map_or_else(default_path, Ok)?),
    };
    Ok(Some(target))
}

fn main() -> ExitCode {
    let target = match launch_target(std::env::args_os().skip(1), default_data_dir) {
        Ok(Some(target)) => target,
        Ok(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            eprintln!("kojora-desktop: {error}");
            return ExitCode::FAILURE;
        }
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1250.0, 800.0])
            .with_min_inner_size([940.0, 650.0]),
        ..Default::default()
    };
    match eframe::run_native(
        "Kojora Studio",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            install_cjk_fallback(&cc.egui_ctx);
            Ok(Box::new(DesktopApp::new(target)))
        }),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("kojora-desktop: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::DirBuilderExt;

    pub(super) fn edit_inspector_fixture() -> (WorkerStatus, StudioState) {
        let status = WorkerStatus {
            protocol: 3,
            pid: std::process::id(),
            data_dir: PathBuf::new(),
            active_task: None,
            cancellation_requested: false,
            active_tasks: Vec::new(),
            address_space_mib: None,
            cpu_seconds: None,
            concurrency: 1,
            active_count: 0,
            reserved_memory_mib: 0,
            checks_pending: 0,
            checks_enabled: true,
            last_error: None,
        };
        let state = StudioState {
            tasks: vec![TaskRecord {
                id: 1,
                bot_id: 2,
                run_id: 3,
                prompt: "Review this worktree".into(),
                mode: AgentMode::EditWorktree,
                status: TaskStatus::Succeeded,
                created_ms: 0,
            }],
            runs: vec![kojora_studio::RunRecord {
                id: 3,
                task_id: 1,
                session_id: 4,
                status: TaskStatus::Succeeded,
                started_ms: 0,
                finished_ms: Some(1),
                exit_code: Some(0),
                run_dir: None,
                worktree_dir: Some(PathBuf::from("/worktree")),
                post_edit_checks: None,
                error: None,
            }],
            ..StudioState::default()
        };
        (status, state)
    }

    #[test]
    fn opening_an_older_task_in_conversation_selects_its_bot_and_page() {
        let (_, mut state) = edit_inspector_fixture();
        let oldest = state.tasks[0].clone();
        for id in 10..(10 + CONVERSATION_PAGE_SIZE as u64) {
            state.tasks.push(TaskRecord {
                id,
                ..oldest.clone()
            });
        }
        state.tasks.push(TaskRecord {
            id: 99,
            bot_id: 90,
            ..oldest.clone()
        });
        let mut app = DesktopApp::new(LaunchTarget::Worker(PathBuf::new()));
        app.show_all_tasks = true;
        app.select_task(Some(oldest.id));

        app.open_task_conversation(&state, &oldest);

        assert!(!app.show_all_tasks);
        assert_eq!(app.selected_bot, Some(oldest.bot_id));
        assert_eq!(app.selected_task, Some(oldest.id));
        assert_eq!(app.history_page, 1);
        assert_eq!(app.scroll_to_task, Some(oldest.id));
    }

    #[test]
    fn switching_bots_keeps_unsent_text_with_its_destination() {
        let (status, mut state) = edit_inspector_fixture();
        state.bots = [(1, "Product"), (2, "Engineering")]
            .into_iter()
            .map(|(id, name)| kojora_studio::BotRecord {
                id,
                name: name.into(),
                workspace: PathBuf::new(),
                profile_dir: PathBuf::new(),
                provider: AgentProvider::default(),
            })
            .collect();
        let mut app = DesktopApp::new(LaunchTarget::Worker(PathBuf::new()));
        app.drafts.insert(1, "Product acceptance criteria".into());
        app.drafts
            .insert(2, "Engineering implementation notes".into());
        let context = egui::Context::default();
        let mut render = |bot_id| {
            app.selected_bot = Some(bot_id);
            context.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| app.composer(ui, &state, &status));
            })
        };
        let displays = |frame: &egui::FullOutput, expected: &str| {
            frame.shapes.iter().any(|shape| {
                matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == expected)
            })
        };
        let engineering = render(2);
        assert!(displays(&engineering, "Engineering implementation notes"));
        assert!(!displays(&engineering, "Product acceptance criteria"));
        let product = render(1);
        assert!(displays(&product, "Product acceptance criteria"));
        assert!(!displays(&product, "Engineering implementation notes"));
    }

    #[test]
    fn inspector_shows_check_fetch_failure_without_losing_the_selected_task() {
        let mut app = DesktopApp::new(LaunchTarget::Worker(PathBuf::new()));
        app.select_task(Some(1));
        let (status, state) = edit_inspector_fixture();
        let view = StudioOverview::from_snapshot(
            status,
            state,
            Some(|| {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "check history unavailable",
                ))
            }),
        );
        assert!(matches!(
            &view.checks,
            Some(Err(error)) if error.kind() == io::ErrorKind::PermissionDenied
        ));
        let context = egui::Context::default();
        let mut render = |view: &StudioOverview| {
            context.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| app.inspector(ui, view));
            })
        };
        let contains_text = |frame: &egui::FullOutput, expected: &str| {
            frame.shapes.iter().any(|shape| {
                matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == expected)
            })
        };
        let message = "Cannot load checks: check history unavailable";
        let failed = render(&view);
        assert!(contains_text(&failed, "Task #1"));
        assert!(contains_text(&failed, message));

        let recovered = StudioOverview::from_snapshot(view.status, view.state, Some(|| Ok(vec![])));
        assert!(matches!(&recovered.checks, Some(Ok(checks)) if checks.is_empty()));
        let recovered = render(&recovered);
        assert!(contains_text(&recovered, "Task #1"));
        assert!(!contains_text(&recovered, message));
        assert_eq!(app.selected_task, Some(1));
    }

    #[test]
    fn desktop_can_connect_after_starting_before_the_worker() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("kojora-late-worker-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let socket = root.join("worker.sock");
        let app = DesktopApp::new(LaunchTarget::Worker(socket));
        let mut startup = app
            .worker_startup
            .ok_or_else(|| io::Error::other("Worker startup is missing"))?;
        let ctx = egui::Context::default();

        for _ in 0..200 {
            assert!(startup.poll(&ctx, Instant::now()).is_none());
            if startup.error.is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(startup.error.is_some(), "initial connection must fail");

        let worker = kojora_studio::Studio::open(&root)?;
        let server = thread::spawn(|| kojora_studio::worker::serve(worker, Default::default()));
        let mut connected = None;
        for _ in 0..500 {
            connected = startup.poll(&ctx, Instant::now());
            if connected.is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let Some(StudioConnection::Worker(client)) = connected else {
            return Err(io::Error::other(
                "Desktop did not connect after Worker startup",
            ));
        };
        assert!(client.snapshot()?.bots.is_empty());
        client.shutdown()?;
        server
            .join()
            .map_err(|_| io::Error::other("Worker thread panicked"))??;
        fs::remove_dir_all(root)
    }

    #[test]
    fn switching_tasks_resets_the_inspector_to_agent_stdout() {
        let mut app = DesktopApp::new(LaunchTarget::Local(PathBuf::new()));
        app.select_task(Some(1));
        app.inspector_output = InspectorOutput::Check(7);
        app.show_stderr = true;
        app.show_raw_events = true;

        app.select_task(Some(1));
        assert_eq!(app.inspector_output, InspectorOutput::Check(7));

        app.select_task(Some(2));
        assert_eq!(app.selected_task, Some(2));
        assert_eq!(app.inspector_output, InspectorOutput::Agent);
        assert!(!app.show_stderr);
        assert!(!app.show_raw_events);
    }

    #[test]
    fn explicit_directory_and_socket_do_not_require_a_default() {
        let unavailable = || Err(io::Error::new(io::ErrorKind::NotFound, "HOME is unset"));
        for (flag, target) in [
            ("--data-dir", LaunchTarget::Local("/tmp/kojora".into())),
            (
                "--worker-socket",
                LaunchTarget::Worker("/tmp/kojora".into()),
            ),
        ] {
            let result = launch_target(
                [flag, "/tmp/kojora"].into_iter().map(OsString::from),
                unavailable,
            );
            assert!(matches!(result, Ok(Some(actual)) if actual == target));
        }
        assert!(launch_target(std::iter::empty(), unavailable).is_err());
    }
}
