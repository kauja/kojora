use eframe::egui;
use kojora_studio::{StudioState, TaskRecord, TaskStatus};
use std::collections::BTreeMap;

const PAGE_SIZE: usize = 40;

#[derive(Default)]
pub(super) struct TaskList {
    query: String,
    status: Option<TaskStatus>,
    page: usize,
}

impl TaskList {
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        state: &StudioState,
        selected: Option<u64>,
    ) -> Option<u64> {
        let previous_status = self.status;
        let search_changed = ui
            .horizontal_wrapped(|ui| {
                let search = ui.add(
                    egui::TextEdit::singleline(&mut self.query)
                        .hint_text("Search task prompts, bot names or #ID")
                        .char_limit(128)
                        .desired_width(280.0),
                );
                egui::ComboBox::from_id_salt("task-status-filter")
                    .selected_text(self.status.map_or("All statuses", TaskStatus::label))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.status, None, "All statuses");
                        for status in [
                            TaskStatus::Running,
                            TaskStatus::Succeeded,
                            TaskStatus::Failed,
                            TaskStatus::Interrupted,
                            TaskStatus::Cancelled,
                        ] {
                            ui.selectable_value(&mut self.status, Some(status), status.label());
                        }
                    });
                search.changed()
            })
            .inner;
        if search_changed || self.status != previous_status {
            self.page = 0;
        }

        let tasks = matching_tasks(state, self.status, self.query.trim());
        if tasks.is_empty() {
            ui.add_space(8.0);
            ui.label(if state.tasks.is_empty() {
                "No tasks yet. Choose or create a bot to start a task."
            } else {
                "No tasks match. Change the search or status filter."
            });
            return None;
        }

        let last_page = (tasks.len() - 1) / PAGE_SIZE;
        self.page = self.page.min(last_page);
        ui.horizontal(|ui| {
            if ui
                .add_enabled(self.page > 0, egui::Button::new("Newer"))
                .clicked()
            {
                self.page -= 1;
            }
            ui.label(format!(
                "Page {} of {} · {} tasks",
                self.page + 1,
                last_page + 1,
                tasks.len()
            ));
            if ui
                .add_enabled(self.page < last_page, egui::Button::new("Older"))
                .clicked()
            {
                self.page += 1;
            }
        });
        let start = self.page * PAGE_SIZE;
        let end = (start + PAGE_SIZE).min(tasks.len());
        let mut opened = None;
        egui::ScrollArea::vertical()
            .id_salt(("all-tasks", self.page))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for &(task, bot_name) in &tasks[start..end] {
                    let title = task
                        .prompt
                        .lines()
                        .find(|line| !line.trim().is_empty())
                        .unwrap_or("Untitled task");
                    ui.horizontal(|ui| {
                        if ui
                            .selectable_label(
                                selected == Some(task.id),
                                format!("Task #{}", task.id),
                            )
                            .clicked()
                        {
                            opened = Some(task.id);
                        }
                        super::status_label(ui, task.status);
                        ui.add(egui::Label::new(egui::RichText::new(bot_name).weak()).truncate());
                    });
                    ui.add(egui::Label::new(title.trim()).truncate());
                    ui.separator();
                }
            });
        opened
    }
}

fn matching_tasks<'a>(
    state: &'a StudioState,
    status: Option<TaskStatus>,
    query: &str,
) -> Vec<(&'a TaskRecord, &'a str)> {
    let names = state
        .bots
        .iter()
        .map(|bot| (bot.id, bot.name.as_str()))
        .collect::<BTreeMap<_, _>>();
    let task_id = query
        .strip_prefix('#')
        .and_then(|id| id.parse::<u64>().ok());
    let query = query.to_lowercase();
    state
        .tasks
        .iter()
        .rev()
        .filter(|task| status.is_none_or(|status| status == task.status))
        .filter_map(|task| {
            let bot = names.get(&task.bot_id).copied().unwrap_or("Unknown bot");
            let matches = if let Some(id) = task_id {
                task.id == id
            } else {
                query.is_empty()
                    || bot.to_lowercase().contains(&query)
                    || task.prompt.to_lowercase().contains(&query)
            };
            matches.then_some((task, bot))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use kojora_studio::{AgentMode, AgentProvider, BotRecord};

    #[test]
    fn finds_tasks_across_bots_by_prompt_bot_status_and_id() {
        let (_, mut state) = crate::tests::edit_inspector_fixture();
        state.bots.push(BotRecord {
            id: 2,
            name: "Design Réview".into(),
            workspace: Default::default(),
            profile_dir: Default::default(),
            provider: AgentProvider::default(),
        });
        state.tasks.push(TaskRecord {
            id: 10,
            bot_id: 9,
            run_id: 11,
            prompt: "Inspect the checkout for issue #1".into(),
            mode: AgentMode::Inspect,
            status: TaskStatus::Failed,
            created_ms: 0,
        });
        let ids = |status, query| {
            matching_tasks(&state, status, query)
                .into_iter()
                .map(|(task, _)| task.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(None, ""), [10, 1]);
        assert_eq!(ids(None, "RÉVIEW"), [1]);
        assert_eq!(ids(Some(TaskStatus::Failed), "CHECKOUT"), [10]);
        assert_eq!(ids(None, "#1"), [1]);
        assert!(ids(Some(TaskStatus::Running), "").is_empty());
    }
}
