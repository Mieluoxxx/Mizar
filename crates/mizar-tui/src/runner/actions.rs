use std::path::Path;
use std::sync::{Arc, RwLock};

use cordis::Context;
use mizar_client::approval::ApprovalSnapshot;
use mizar_client::events::{LoopClientMsg, RunController};
use mizar_client::workspace::{
    WorkspacePanelSnapshot, collect_git_branch_status, collect_mcps_summary, collect_tools_summary,
    collect_workspace_panel_snapshot,
};
use mizar_session::Session;
use mizar_tui_ui::app::{AppAction, AppState};
use tokio::sync::mpsc;

use super::TuiConfig;
use super::job_control::JobControl;
use super::terminal_io::ManagedTerminal;

mod inspect;
mod paste;
mod prompt;
mod reload;
mod session;
mod settings;

pub(super) use paste::{PasteJobs, apply_prepared_paste};
pub use session::resume_session_into_app;

pub(super) struct ActionCtx<'a> {
    pub(super) ctx: &'a Context,
    pub(super) config: &'a TuiConfig,
    pub(super) app: &'a mut AppState,
    pub(super) active_session: &'a mut Arc<Session>,
    pub(super) terminal: &'a mut ManagedTerminal,
    pub(super) job_control: &'a mut JobControl,
    pub(super) terminal_suspended: &'a mut bool,
    pub(super) paste_jobs: &'a mut PasteJobs,
    pub(super) pending_model_action: &'a mut Option<AppAction>,
    pub(super) active_sid: &'a Arc<RwLock<String>>,
    pub(super) loop_tx: &'a mpsc::UnboundedSender<LoopClientMsg>,
    pub(super) approval_snap: &'a Arc<RwLock<ApprovalSnapshot>>,
    pub(super) host_ext: &'a mut crate::runner::HostExtensionsRuntime,
    pub(super) task_state: &'a mut RunController,
    pub(super) jobs: &'a mut tokio::task::JoinSet<()>,
    pub(super) submissions: &'a mut super::tasks::Submissions,
    pub(super) system_jobs: &'a mut tokio::task::JoinSet<()>,
}

pub(super) fn populate_tools_and_mcps(ctx: &Context, app: &mut AppState) {
    if !app.features.side_panel {
        return;
    }
    app.side_panel
        .tab_changed(mizar_tui_ui::side_panel::SidePanelTab::Tools);
    app.side_panel_data.tools = collect_tools_summary(ctx, Some(&app.session_id));
    app.side_panel_data.mcps = collect_mcps_summary(ctx);
}

pub(super) enum WorkspaceUpdate {
    Branch(Option<String>, bool),
    Panel(Box<WorkspacePanelSnapshot>),
}

impl WorkspaceUpdate {
    pub(super) async fn collect(
        ctx: &Context,
        workspace: &Path,
        session: &str,
        open: bool,
    ) -> Self {
        if open {
            Self::Panel(Box::new(
                collect_workspace_panel_snapshot(ctx, workspace, Some(session)).await,
            ))
        } else {
            let (branch, dirty) = collect_git_branch_status(workspace).await;
            Self::Branch(branch, dirty)
        }
    }

    pub(super) fn apply(self, app: &mut AppState) {
        match self {
            Self::Branch(branch, dirty) => {
                app.git_branch = branch;
                app.git_dirty = dirty;
            }
            Self::Panel(snapshot) => {
                app.refresh_context_breakdown();
                app.git_branch.clone_from(&snapshot.git_branch);
                app.git_dirty = !snapshot.git_changes.is_empty();
                snapshot.apply_to_side_panel(&mut app.side_panel_data, &app.anomalies);
                app.side_panel.changed();
            }
        }
    }
}

pub(super) async fn drain_session_jobs(jobs: &mut tokio::task::JoinSet<()>) {
    let drain = async { while jobs.join_next().await.is_some() {} };
    if tokio::time::timeout(std::time::Duration::from_secs(2), drain)
        .await
        .is_err()
    {
        jobs.shutdown().await;
    }
}

pub(super) fn request_panel_refresh(app: &mut AppState) {
    app.revisions.workspace = app.revisions.workspace.wrapping_add(1);
}

impl ActionCtx<'_> {
    pub(super) async fn handle(&mut self, action: AppAction) {
        match action {
            AppAction::None => {}
            AppAction::Quit => {
                self.app.should_quit = true;
            }
            AppAction::PasteClipboard => self.start_paste(None),
            AppAction::PastePathCandidate(text) => self.start_paste(Some(text)),
            AppAction::SubmitPrompt(text) => self.submit_text(text, false).await,
            AppAction::SteerPrompt(text) => self.submit_text(text, true).await,
            AppAction::SubmitPromptWithImages { text, images } => {
                self.submit_images(text, images, false)
            }
            AppAction::SteerPromptWithImages { text, images } => {
                self.submit_images(text, images, true)
            }
            AppAction::ResumeInterruptedTurn => self.resume_interrupted_turn(),
            AppAction::ResolveProviderSwitch { decision, pending } => {
                self.resolve_provider_switch(decision, pending).await
            }
            AppAction::RunLocalBash {
                command,
                exclude_from_context,
            } => self.spawn_local_bash_run(command, exclude_from_context),
            AppAction::StopJob(id) => {
                super::background_jobs::stop(self.ctx, self.active_session, self.app, &id)
            }
            AppAction::RecallPrompt(id) => self.recall_prompt(&id),
            AppAction::DiscardPrompt(id) => self.discard_prompt(&id),
            AppAction::PromotePrompt(id) => self.promote_prompt(&id),
            AppAction::Task(cmd) => {
                self.active_session.record_selection(
                    self.app.provider.clone(),
                    self.app.model.clone(),
                    self.app.reasoning_effort,
                );
                super::tasks::execute(self, cmd);
            }
            AppAction::CancelRun => self.cancel_run(),
            AppAction::OpenExternalEditor => self.open_external_editor().await,
            AppAction::CompactSession(focus) => self.compact_session(focus),
            AppAction::NewSession => self.new_session().await,
            AppAction::OpenSessionPicker => self.open_session_picker(),
            AppAction::ResumeSession(target_id) => self.resume_session(target_id).await,
            AppAction::RenameSession(Some(new_title)) => self.rename_session(new_title),
            AppAction::RenameSession(None) => self.regenerate_title(),
            AppAction::OpenSessionTree => self.open_session_tree(),
            AppAction::ForkSessionAtSeq(target_seq) => self.fork_session(target_seq).await,
            AppAction::ShowStats => self.show_stats(),
            AppAction::ShowSessionInfo => self.show_session_info(),
            AppAction::ShowTools => self.show_tools(),
            AppAction::ShowMcp => self.show_mcp(),
            AppAction::ShowSkills => self.show_skills().await,
            AppAction::ShowInstructions => self.show_instructions(),
            AppAction::ExportTrajectory(custom_path) => self.export_trajectory(custom_path).await,
            AppAction::ShowOrSwitchModel(target) => self.show_or_switch_model(target),
            AppAction::RefreshSidePanelTools => self.refresh_side_panel_tools().await,
            AppAction::OpenTrajectoryScene(mode) => self.open_trajectory_scene(mode),
            AppAction::OpenSkillPicker => self.open_skill_picker().await,
            AppAction::RefreshSidePanelData => request_panel_refresh(self.app),
            AppAction::OpenSettings(initial_query) => self.open_settings(initial_query).await,
            AppAction::ReloadRuntime => self.reload_runtime().await,
            AppAction::ApplySetting { key, value } => self.apply_setting(key, value).await,
            AppAction::SetMouseCapture(enabled) => self.set_mouse_capture(enabled),
            AppAction::OpenUrl(raw_url) => settings::open_external_link(self.app, &raw_url),
        }
    }
}
