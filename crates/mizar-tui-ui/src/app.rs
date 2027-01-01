use mizar_client_core::ui_format;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Instant;

pub use mizar_client_core::tool_format::{
    abbreviate_home_path, abbreviate_home_with, bash_inline_meta, bash_scope_label,
    clean_bash_output_lines, count_diff_stats, extract_inline_meta, format_bash_display,
    format_diff_stat, format_expanded_tool_args, format_tokens, is_path_arg_tool,
    is_read_only_compact_tool, short_id, single_line_text, summarize_live_preview,
    summarize_tool_args, summarize_tool_result, truncate_display,
};
pub use mizar_client_core::{
    ActivityState, ApprovalMode, BashInputMode, LocalBashOutput, NoticeLevel, PromptQueue,
    QueuedPrompt, SessionReplayItem, SessionSelection, SessionViewData, ToolExtraMeta, ToolState,
    UiAgentStatus, UiLogLevel, UiLogRecord, UiStepOutcome, UiTurnEndReason,
};
use mizar_llm_types::{
    ImageAttachment, MAX_IMAGES_PER_MESSAGE, ModelInfo, ProviderInfo, ReasoningEffort,
};
use mizar_trajectory_core::TrajectoryReport;
use serde_json::Value;

use crate::editor::TextInput;
use crate::emphasis::EmphasisConfig;
use crate::features::TuiFeatures;
use crate::image_preview::ImagePreviewStore;
use crate::overlay::{OverlayState, WorkspaceFileCache};
use crate::selection::{DragScrollDir, SelectionPane, SelectionState};
use crate::side_panel::{
    ContextBreakdownSnapshot, FileTouchRow, SidePanelData, SidePanelState, SidePanelTab,
};
use crate::terminal::{ProgramStatusState, emit_program_status};
use crate::theme::{Rgb8, TerminalColors, Theme, ThemePreset};
use crate::trajectory_scene::TrajectorySceneState;

mod cache;
mod events;
mod input;
mod queue;
mod session;
mod state;

pub(crate) use cache::{AssistantRows, TableSelection, TextAnchor};
pub use cache::{CachedItemLines, ItemRenderKey, MAX_CACHED_RENDER_ITEMS, TranscriptRenderCache};
pub use state::{
    AppAction, ChatItem, FrameGeometry, IGNITION_DURATION, MetricsState, PendingSettingsModelPick,
    RevisionCounters, ViewportState, turn_end_program_status,
};

pub type UiEvent = mizar_client_core::ClientEvent;

#[derive(Default)]
enum DraftTtft {
    #[default]
    Pending,
    Sampled {
        evicted_ms: Option<u64>,
    },
}

#[derive(Default)]
struct StepDraft {
    first_item: Option<usize>,
    ttft: DraftTtft,
}

#[derive(Default)]
struct ContextBytes {
    user: usize,
    assistant: usize,
    reasoning: usize,
    tools: usize,
}

#[derive(Default)]
pub(crate) struct ItemMeta {
    pub generation: u64,
    pub(crate) revision: u64,
    pub reasoning_newlines: usize,
    pub diagram_sources: Vec<(bool, usize)>,
    warned_diagrams: Vec<(bool, usize)>,
    tool_bytes: usize,
}

#[derive(Default)]
pub(crate) struct PendingInbox {
    pub background: HashMap<String, (String, Option<String>)>,
    prompts: PromptQueue,
}

pub struct AppState {
    pub workspace: PathBuf,
    pub restrict_to_workspace: bool,
    pub max_steps: Option<usize>,
    pub session_id: String,
    pub session_title: Option<String>,
    pub(crate) items: Vec<ChatItem>,
    welcome_notice_count: usize,
    draft: StepDraft,
    next_generation: u64,
    pub(crate) item_meta: Vec<ItemMeta>,
    pub(crate) user_items: Vec<usize>,
    call_indices: HashMap<String, usize>,
    context_bytes: ContextBytes,
    pub revisions: RevisionCounters,
    pub(crate) starfield: crate::ui::StarfieldState,
    pub tool_extras: HashMap<String, ToolExtraMeta>,
    pub item_cache: TranscriptRenderCache,

    pub input: TextInput,
    pub wake_source: Option<String>,
    pub activity: ActivityState,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub providers: Vec<ProviderInfo>,
    pub context_window_override: Option<u64>,
    pub default_context_window: u64,
    pub user_skill_names: Vec<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub interaction_mode: mizar_client_core::InteractionMode,
    pub show_thinking: bool,
    pub verbose_expanded: bool,
    pub log_level: mizar_client_core::UiLogFilter,
    pub approval_mode: ApprovalMode,
    pub always_allowed_tools: HashSet<String>,

    pub viewport: ViewportState,
    pub metrics: MetricsState,
    pub frame: FrameGeometry,

    pub theme_preset: ThemePreset,
    pub probed_colors: TerminalColors,
    pub theme: Theme,
    pub emphasis: EmphasisConfig,
    pub features: TuiFeatures,

    pub selection: SelectionState,
    pub image_previews: ImagePreviewStore,

    pub git_branch: Option<String>,
    pub git_dirty: bool,
    pub side_panel: SidePanelState,
    pub side_panel_data: SidePanelData,
    touched_files: HashSet<(String, String)>,
    pub anomalies: Vec<String>,
    pub trajectory_scene: TrajectorySceneState,
    pub overlay: OverlayState,
    pub pending_settings_model_pick: Option<PendingSettingsModelPick>,
    pub file_cache: WorkspaceFileCache,
    dismissed_mention: Option<(usize, String)>,

    pub should_quit: bool,
    pub terminal_focused: bool,
    last_ctrl_c_at: Option<Instant>,
    pub last_turn_end_reason: Option<UiTurnEndReason>,
    pub can_resume_interrupted_turn: bool,
    interrupted_draft_start: Option<usize>,
    failed_draft_tool_ids: HashSet<String>,
    pub last_step_outcome: Option<(usize, UiStepOutcome)>,
    pub last_program_status: Option<(ProgramStatusState, Option<String>)>,
    pub(crate) inbox: HashMap<String, PendingInbox>,
}

impl AppState {
    /// Report a failed preview once per fence, even after scrolling or resizing.
    pub fn report_diagram_warnings(&mut self, mut report: impl FnMut(&'static str)) {
        // A visible log notice closes the current streaming assistant item.
        if self.is_busy() {
            return;
        }
        for (_, idx, header) in &self.frame.diagram_hits {
            if let Some(reason) = header.warning {
                let key = (header.thinking, header.source.start);
                let warned = &mut self.item_meta[*idx].warned_diagrams;
                if !warned.contains(&key) {
                    warned.push(key);
                    report(reason);
                }
            }
        }
    }

    pub fn new(
        workspace: PathBuf,
        session_id: impl Into<String>,
        providers: Vec<ProviderInfo>,
        provider: Option<String>,
        model: Option<String>,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Self {
        let theme_preset = ThemePreset::Auto;
        let probed_colors = TerminalColors::default();
        let theme = Theme::from_preset(theme_preset, Some(&probed_colors));
        Self {
            workspace,
            restrict_to_workspace: false,
            max_steps: None,
            session_id: session_id.into(),
            session_title: None,
            items: Vec::new(),
            welcome_notice_count: 0,
            draft: StepDraft::default(),
            next_generation: 0,
            item_meta: Vec::new(),
            user_items: Vec::new(),
            call_indices: HashMap::new(),
            context_bytes: ContextBytes::default(),
            revisions: RevisionCounters::default(),
            starfield: crate::ui::StarfieldState::default(),
            tool_extras: HashMap::new(),
            item_cache: TranscriptRenderCache::default(),
            input: TextInput::new(),
            wake_source: None,
            activity: ActivityState::Idle,
            provider,
            model,
            default_provider: None,
            default_model: None,
            providers,
            context_window_override: None,
            default_context_window: 128_000,
            user_skill_names: Vec::new(),
            reasoning_effort,
            interaction_mode: Default::default(),
            show_thinking: true,
            verbose_expanded: false,
            log_level: Default::default(),
            approval_mode: ApprovalMode::Auto,
            always_allowed_tools: HashSet::new(),
            viewport: ViewportState::default(),
            metrics: MetricsState::default(),
            frame: FrameGeometry::default(),
            theme_preset,
            probed_colors,
            theme,
            emphasis: EmphasisConfig::from_env(),
            features: TuiFeatures::default(),
            selection: SelectionState::default(),
            image_previews: ImagePreviewStore::default(),
            git_branch: None,
            git_dirty: false,
            side_panel: SidePanelState::default(),
            side_panel_data: SidePanelData {
                context: ContextBreakdownSnapshot {
                    context_window: 128_000,
                    ..Default::default()
                },
                ..Default::default()
            },
            touched_files: HashSet::new(),
            anomalies: Vec::new(),
            trajectory_scene: TrajectorySceneState::default(),
            overlay: OverlayState::default(),
            pending_settings_model_pick: None,
            file_cache: WorkspaceFileCache::default(),
            dismissed_mention: None,
            should_quit: false,
            terminal_focused: true,
            last_ctrl_c_at: None,
            last_turn_end_reason: None,
            can_resume_interrupted_turn: false,
            interrupted_draft_start: None,
            failed_draft_tool_ids: HashSet::new(),
            last_step_outcome: None,
            last_program_status: None,
            inbox: HashMap::new(),
        }
    }

    pub fn active_background_pending_count(&self) -> usize {
        self.inbox
            .get(&self.session_id)
            .map_or(0, |p| p.background.len())
    }

    pub fn inactive_background_pending(&self) -> (usize, usize) {
        self.inbox
            .iter()
            .filter(|(sid, pending)| {
                sid.as_str() != self.session_id && !pending.background.is_empty()
            })
            .fold((0, 0), |(sessions, messages), (_, pending)| {
                (sessions + 1, messages + pending.background.len())
            })
    }

    fn remove_pending(&mut self, session_id: &str, message_ids: &[String]) {
        let Some(pending) = self.inbox.get_mut(session_id) else {
            return;
        };
        pending.prompts.removed(message_ids);
        for id in message_ids {
            pending.background.remove(id);
        }
        if pending.background.is_empty() && pending.prompts.is_empty() {
            self.inbox.remove(session_id);
        }
    }

    pub fn set_features(&mut self, features: TuiFeatures) {
        self.features = features;
        self.emphasis.enabled = features.emphasis && EmphasisConfig::from_env().enabled;
        if !features.side_panel && self.side_panel.open {
            self.side_panel.open = false;
            self.side_panel.dragging_divider = false;
            self.side_panel.hovered_divider = false;
            self.selection.clear();
        }
        if !features.trajectory_view && self.trajectory_scene.open {
            self.trajectory_scene.open = false;
        }
        if !features.selection {
            self.selection.clear();
        }
        if !features.timeline_rail {
            self.frame.rail_geo = None;
            self.frame.hovered_rail_row = None;
        }
        self.item_cache.invalidate_layout();
    }

    pub fn refresh_transcript_layout(&mut self) {
        self.item_cache.invalidate_layout();
    }

    pub fn is_welcome_screen(&self) -> bool {
        !(self.features.trajectory_view && self.trajectory_scene.open)
            && self.items.len() == self.welcome_notice_count
            && !self.is_running_activity()
            && self.prompts().is_none_or(|q| q.rows() == 0)
    }

    pub fn needs_starfield_animation(&self) -> bool {
        // 开始输入文字或打开浮层后定格当前星河，避免后台重绘冲击中文 IME 预编辑与输入体验。
        self.is_welcome_screen() && self.input.is_empty() && !self.overlay.is_open()
    }

    pub fn needs_visual_animation(&self) -> bool {
        self.is_running_activity() || self.metrics.effort_ignition_at.is_some()
    }

    pub fn is_busy(&self) -> bool {
        matches!(self.activity, ActivityState::Agent { .. })
    }

    pub fn hovered_link_url(&self) -> Option<&str> {
        self.frame.hovered_link_url()
    }

    pub fn is_bash_running(&self) -> bool {
        matches!(self.activity, ActivityState::LocalBash)
    }

    pub fn is_handing_off(&self) -> bool {
        matches!(
            self.activity,
            ActivityState::HandingOff { .. }
                | ActivityState::Agent {
                    handoff_status: Some(_),
                    ..
                }
        )
    }

    pub fn is_running_activity(&self) -> bool {
        !matches!(self.activity, ActivityState::Idle)
    }

    pub fn handoff_status(&self) -> Option<&str> {
        match &self.activity {
            ActivityState::HandingOff { status } => Some(status.as_str()),
            ActivityState::Agent {
                handoff_status: Some(status),
                ..
            } => Some(status.as_str()),
            _ => None,
        }
    }

    pub fn set_busy_state(&mut self, busy: bool) {
        if busy {
            if !matches!(self.activity, ActivityState::Agent { .. }) {
                self.activity = ActivityState::Agent {
                    streaming_assistant_open: false,
                    handoff_status: None,
                    retry_status: None,
                };
            }
        } else if matches!(self.activity, ActivityState::Agent { .. }) {
            self.set_idle_state();
        }
    }

    pub fn set_handoff_state(&mut self, status: impl Into<String>) {
        let status = status.into();
        match &mut self.activity {
            ActivityState::Agent { handoff_status, .. } => *handoff_status = Some(status),
            _ => self.activity = ActivityState::HandingOff { status },
        }
    }

    pub fn set_idle_state(&mut self) {
        self.activity = ActivityState::Idle;
        self.metrics.reveal.snap_all();
    }

    pub(super) fn close_streaming_assistant(&mut self) {
        if let ActivityState::Agent {
            streaming_assistant_open,
            ..
        } = &mut self.activity
        {
            *streaming_assistant_open = false;
        }
    }

    pub(super) fn promote_next_approval(&mut self) -> bool {
        if let Some(tool_name) = self.overlay.promote_next_approval() {
            self.record_program_status(
                ProgramStatusState::Blocked,
                Some("permission"),
                Some(&format!("Approve {tool_name}")),
            );
            true
        } else {
            false
        }
    }

    pub(super) fn record_touched_file(&mut self, name: &str, arguments: &str) {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(arguments)
            && let Some(p) = map
                .get("path")
                .or_else(|| map.get("file"))
                .and_then(Value::as_str)
        {
            let op = name.to_string();
            if self.touched_files.insert((p.to_owned(), op.clone())) {
                self.side_panel.tab_changed(SidePanelTab::Files);
                self.side_panel_data.files.push(FileTouchRow {
                    path: p.to_string(),
                    op,
                });
            }
        }
    }

    pub(super) fn record_program_status(
        &mut self,
        state: ProgramStatusState,
        kind: Option<&str>,
        message: Option<&str>,
    ) {
        self.last_program_status = Some((state, message.map(str::to_string)));
        emit_program_status(state, kind, message);
    }

    pub fn prepare_full_redraw(&mut self) {
        self.frame.last_buffer = None;
        self.item_cache.invalidate_layout();
        self.image_previews.clear();
        crate::terminal::emit_terminal_progress(self.is_running_activity());
        if let Some((state, ref message)) = self.last_program_status {
            emit_program_status(state, None, message.as_deref());
        }
    }

    fn refresh_theme(&mut self) {
        self.theme = Theme::from_preset(self.theme_preset, Some(&self.probed_colors));
        let panel_bg = match self.theme.panel_bg {
            ratatui::style::Color::Rgb(r, g, b) => Some(Rgb8::new(r, g, b)),
            _ => None,
        };
        self.image_previews
            .set_background_rgb(panel_bg, self.probed_colors.background);
        self.item_cache.invalidate_layout();
    }

    pub fn apply_terminal_colors(&mut self, probed: TerminalColors) {
        self.probed_colors = probed;
        self.refresh_theme();
    }

    pub fn set_theme_preset(&mut self, preset: ThemePreset) {
        self.theme_preset = preset;
        self.refresh_theme();
    }

    pub fn set_flash(&mut self, msg: impl Into<String>) {
        self.metrics.set_flash(msg);
    }

    pub fn active_flash(&mut self) -> Option<&str> {
        self.metrics.active_flash()
    }

    pub fn active_model_label(&self) -> String {
        let p = self
            .provider
            .as_deref()
            .or_else(|| self.providers.first().map(|p| p.id.as_str()));
        let m = self.model.as_deref().or_else(|| {
            let target = p?;
            self.providers
                .iter()
                .find(|info| info.id == target)
                .and_then(|info| info.models.first().map(|m| m.id.as_str()))
        });
        match (p, m) {
            (Some(p), Some(m)) if p != "default" => format!("{p}/{m}"),
            (_, Some(m)) => m.to_string(),
            (Some(p), None) => p.to_string(),
            (None, None) => "default".to_string(),
        }
    }

    pub fn active_model_info(&self) -> Option<&ModelInfo> {
        let p = self.provider.as_deref();
        let m = self.model.as_deref();
        for prov in &self.providers {
            if p.is_some_and(|pid| pid != prov.id) {
                continue;
            }
            for model in &prov.models {
                if m.is_none() || m == Some(model.id.as_str()) {
                    return Some(model);
                }
            }
        }
        None
    }

    pub fn active_model_supports_images(&self) -> bool {
        self.active_model_info()
            .is_none_or(ModelInfo::supports_images)
    }

    pub fn insert_pasted_image(
        &mut self,
        summary_suffix: Option<&str>,
        image: ImageAttachment,
    ) -> Option<String> {
        if self.input.image_count() >= MAX_IMAGES_PER_MESSAGE {
            let msg = ui_format!(
                "单条消息最多附加 {MAX_IMAGES_PER_MESSAGE} 张图片（已达上限，无法继续添加）",
                "Maximum {MAX_IMAGES_PER_MESSAGE} images per message"
            );
            self.set_flash(msg.clone());
            self.push_notice(NoticeLevel::Warn, msg);
            return None;
        }
        if self.selection.pane == Some(crate::selection::SelectionPane::Input) {
            self.selection.clear();
        }
        let token = self.input.insert_image(summary_suffix, image);
        self.sync_input_completion_overlay();
        self.set_flash(ui_format!("已插入图片 {token}", "Inserted image {token}"));
        Some(token)
    }

    pub fn active_context_window(&self) -> u64 {
        self.context_window_override
            .or_else(|| {
                self.active_model_info()
                    .and_then(|model| model.context_window)
            })
            .unwrap_or(self.default_context_window)
            .max(4_096)
    }

    pub fn context_usage_pct(&self) -> Option<u64> {
        let used = self.metrics.last_prompt_tokens.filter(|v| *v > 0)?;
        let window = self.active_context_window().max(used).max(1);
        Some(
            ((used as f64 / window as f64) * 100.0)
                .round()
                .clamp(0.0, 100.0) as u64,
        )
    }

    pub fn available_efforts(&self) -> Vec<ReasoningEffort> {
        if let Some(model) = self.active_model_info()
            && !model.reasoning_efforts.is_empty()
        {
            return model.reasoning_efforts.clone();
        }
        crate::overlay::all_efforts().to_vec()
    }

    pub fn bash_mode(&self) -> Option<BashInputMode> {
        if !self.features.local_bash {
            return None;
        }
        BashInputMode::from_input(self.input.text())
    }

    pub fn items(&self) -> &[ChatItem] {
        &self.items
    }

    pub(super) fn push_item(&mut self, item: ChatItem) {
        let idx = self.items.len();
        if let Some(prev) = idx.checked_sub(1) {
            match &self.items[prev] {
                ChatItem::Assistant { .. } => {
                    self.metrics.reveal.remove_item(prev);
                    self.item_changed(prev);
                }
                ChatItem::ToolCall { .. } if matches!(item, ChatItem::ToolCall { .. }) => {
                    self.item_changed(prev)
                }
                _ => {}
            }
        }
        self.items.push(item);
        self.index_item(idx);
    }

    fn index_item(&mut self, idx: usize) {
        self.next_generation = self.next_generation.wrapping_add(1);
        let mut meta = ItemMeta {
            generation: self.next_generation,
            ..Default::default()
        };
        match &self.items[idx] {
            ChatItem::User { text } => {
                self.context_bytes.user += text.len();
                self.user_items.push(idx);
            }
            ChatItem::Assistant { reasoning, text } => {
                self.context_bytes.assistant += text.len();
                self.context_bytes.reasoning += reasoning.len();
                meta.reasoning_newlines = reasoning.bytes().filter(|&b| b == b'\n').count();
            }
            ChatItem::ToolCall { id, .. } => {
                self.call_indices.insert(id.clone(), idx);
            }
            ChatItem::Notice { .. } => {}
        }
        self.item_meta.push(meta);
        self.update_tool_size(idx);
    }

    pub(super) fn item_changed(&mut self, idx: usize) {
        self.item_meta[idx].revision = self.item_meta[idx].revision.wrapping_add(1);
        self.item_cache.invalidate_item(idx);
    }

    pub(super) fn update_tool_size(&mut self, idx: usize) {
        if let ChatItem::ToolCall {
            id,
            args_summary,
            output_preview,
            ..
        } = &self.items[idx]
        {
            let extra = self.tool_extras.get(id);
            let bytes = if extra.is_some_and(|e| e.exclude_from_context) {
                0
            } else {
                args_summary.len() + extra.map_or(output_preview.len(), |e| e.full_content.len())
            };
            self.context_bytes.tools =
                self.context_bytes.tools - self.item_meta[idx].tool_bytes + bytes;
            self.item_meta[idx].tool_bytes = bytes;
        }
    }

    pub(super) fn remove_draft_assistants(&mut self, start: usize) {
        let prev_was_group_end = !matches!(self.items.get(start), Some(ChatItem::ToolCall { .. }));
        self.item_cache.truncate(start);
        for (idx, meta) in self.item_meta.drain(start..).enumerate() {
            let idx = start + idx;
            self.metrics.reveal.remove_item(idx);
            match &self.items[idx] {
                ChatItem::Assistant { reasoning, text } => {
                    self.context_bytes.reasoning -= reasoning.len();
                    self.context_bytes.assistant -= text.len();
                }
                ChatItem::User { text } => self.context_bytes.user -= text.len(),
                ChatItem::ToolCall { id, .. } => {
                    self.call_indices.remove(id);
                    self.context_bytes.tools -= meta.tool_bytes;
                }
                ChatItem::Notice { .. } => {}
            }
        }
        self.user_items
            .truncate(self.user_items.partition_point(|&i| i < start));
        for item in self.items.extract_if(start.., |item| {
            matches!(
                item,
                ChatItem::Assistant { .. }
                    | ChatItem::ToolCall {
                        status: ToolState::Drafting,
                        ..
                    }
            )
        }) {
            if let ChatItem::ToolCall { id, .. } = item {
                self.tool_extras.remove(&id);
            }
        }
        for idx in start..self.items.len() {
            self.index_item(idx);
        }
        if start > 0
            && matches!(self.items[start - 1], ChatItem::ToolCall { .. })
            && prev_was_group_end
                == matches!(self.items.get(start), Some(ChatItem::ToolCall { .. }))
        {
            self.item_changed(start - 1);
        }
    }

    pub(super) fn remove_uncommitted_interrupted_draft(&mut self) {
        let Some(start) = self.interrupted_draft_start.take() else {
            self.failed_draft_tool_ids.clear();
            return;
        };
        let failed_drafts = std::mem::take(&mut self.failed_draft_tool_ids);
        if start >= self.items.len() {
            return;
        }
        let prev_was_group_end = !matches!(self.items.get(start), Some(ChatItem::ToolCall { .. }));
        self.item_cache.truncate(start);
        for (offset, meta) in self.item_meta.drain(start..).enumerate() {
            let idx = start + offset;
            self.metrics.reveal.remove_item(idx);
            match &self.items[idx] {
                ChatItem::Assistant { reasoning, text } => {
                    self.context_bytes.reasoning -= reasoning.len();
                    self.context_bytes.assistant -= text.len();
                }
                ChatItem::User { text } => self.context_bytes.user -= text.len(),
                ChatItem::ToolCall { id, .. } => {
                    self.call_indices.remove(id);
                    self.context_bytes.tools -= meta.tool_bytes;
                }
                ChatItem::Notice { .. } => {}
            }
        }
        self.user_items
            .truncate(self.user_items.partition_point(|&i| i < start));
        for id in &failed_drafts {
            self.tool_extras.remove(id);
        }
        self.items
            .extract_if(start.., |item| match item {
                ChatItem::Assistant { .. } => true,
                ChatItem::ToolCall { id, .. } => failed_drafts.contains(id),
                ChatItem::User { .. } | ChatItem::Notice { .. } => false,
            })
            .for_each(drop);
        for idx in start..self.items.len() {
            self.index_item(idx);
        }
        if start > 0
            && matches!(self.items[start - 1], ChatItem::ToolCall { .. })
            && prev_was_group_end
                == matches!(self.items.get(start), Some(ChatItem::ToolCall { .. }))
        {
            self.item_changed(start - 1);
        }
    }

    pub fn push_user_message(&mut self, text: &str) {
        self.push_item(ChatItem::User {
            text: text.to_string(),
        });
        self.close_streaming_assistant();
        self.scroll_to_bottom();
    }

    pub fn start_local_bash(
        &mut self,
        call_id: impl Into<String>,
        command: &str,
        exclude_from_context: bool,
    ) {
        let call_id = call_id.into();
        self.activity = ActivityState::LocalBash;
        self.metrics.reveal.snap_all();
        let args_json = serde_json::json!({ "command": command }).to_string();
        let args_summary = summarize_tool_args(&args_json);
        let inline_meta = bash_scope_label(exclude_from_context).to_string();
        self.tool_extras.insert(
            call_id.clone(),
            ToolExtraMeta {
                full_content: String::new(),
                diff_raw: None,
                full_args: args_json,
                inline_meta: Some(inline_meta),
                exclude_from_context,
            },
        );
        self.push_item(ChatItem::ToolCall {
            id: call_id,
            name: "bash".to_string(),
            args_summary,
            status: ToolState::Running,
            output_preview: String::new(),
        });
        self.scroll_to_bottom();
    }

    pub fn open_model_selector(&mut self) -> AppAction {
        self.pending_settings_model_pick = None;
        if self.providers.iter().any(|p| !p.models.is_empty()) {
            let current_hint = match (self.provider.as_deref(), self.model.as_deref()) {
                (Some(p), Some(m)) => Some(format!("{p}/{m}")),
                (_, Some(m)) => Some(m.to_string()),
                _ => None,
            };
            self.overlay
                .open_model_picker(&self.providers, current_hint.as_deref());
            AppAction::None
        } else {
            AppAction::ShowOrSwitchModel(None)
        }
    }

    pub fn push_startup_notice(&mut self, level: NoticeLevel, text: impl Into<String>) {
        let text = text.into();
        if self.items.len() == self.welcome_notice_count && !text.contains('\n') {
            self.welcome_notice_count += 1;
        }
        self.push_notice(level, text);
    }

    pub fn push_notice(&mut self, level: NoticeLevel, text: impl Into<String>) {
        self.push_item(ChatItem::Notice {
            level,
            text: text.into(),
        });
        self.close_streaming_assistant();
    }

    pub fn open_trajectory_with_report(&mut self, report: Option<TrajectoryReport>) {
        if !self.features.trajectory_view {
            return;
        }
        self.trajectory_scene.set_report(report);
        self.trajectory_scene.open = true;
    }

    pub fn advance_animations(&mut self, now: Instant) -> bool {
        self.metrics.advance_animations(now)
    }

    fn apply_effort(&mut self, effort: ReasoningEffort, with_notice: bool) {
        let changed = self.reasoning_effort != Some(effort);
        self.reasoning_effort = Some(effort);
        if changed
            && matches!(
                effort,
                ReasoningEffort::High | ReasoningEffort::XHigh | ReasoningEffort::Max
            )
        {
            self.metrics.effort_ignition_at = Some(Instant::now());
        }
        let label = effort.as_str();
        self.set_flash(ui_format!("思考等级：{label}", "Effort: {label}"));
        if with_notice {
            self.push_notice(
                NoticeLevel::Info,
                ui_format!("推理强度已切换为：{label}", "Reasoning effort: {label}"),
            );
        }
    }

    pub fn set_effort(&mut self, effort: ReasoningEffort) {
        self.apply_effort(effort, true);
    }

    pub fn cycle_reasoning_effort(&mut self) -> ReasoningEffort {
        let efforts = self.available_efforts();
        let next = match self.reasoning_effort {
            Some(cur) => {
                if let Some(pos) = efforts.iter().position(|&e| e == cur) {
                    efforts[(pos + 1) % efforts.len()]
                } else {
                    let order = crate::overlay::all_efforts();
                    let cur_rank = order.iter().position(|&e| e == cur).unwrap_or(0);
                    efforts
                        .iter()
                        .copied()
                        .find(|e| order.iter().position(|o| o == e).unwrap_or(0) > cur_rank)
                        .unwrap_or(efforts[0])
                }
            }
            None => efforts
                .iter()
                .copied()
                .find(|&e| e != ReasoningEffort::Off)
                .unwrap_or(efforts[0]),
        };
        self.apply_effort(next, false);
        next
    }

    pub(super) fn page_step(&self) -> u16 {
        self.viewport.page_step()
    }

    pub fn scroll_up(&mut self, lines: u16) {
        self.viewport.scroll_up(lines);
    }

    pub fn scroll_down(&mut self, lines: u16) {
        self.viewport.scroll_down(lines);
    }

    pub fn scroll_to_bottom(&mut self) {
        self.viewport.scroll_to_bottom();
    }

    pub fn effective_scroll(&mut self, viewport_height: u16, total_lines: usize) -> usize {
        self.viewport.effective_scroll(viewport_height, total_lines)
    }

    pub fn selection_needs_autoscroll(&self) -> bool {
        self.features.selection
            && !self.overlay.is_open()
            && !(self.features.trajectory_view && self.trajectory_scene.open)
            && self.selection.needs_autoscroll(&self.frame.selection_geom)
    }

    pub(crate) fn scroll_drag_pane(&mut self, up: bool, lines: u16) -> bool {
        let Some(pane) = self.selection.pane else {
            return false;
        };
        let moved = match pane {
            SelectionPane::Chat => {
                let max_scroll = self
                    .viewport
                    .last_total_lines
                    .saturating_sub(usize::from(self.viewport.last_viewport_height));
                let cur = if self.viewport.auto_scroll {
                    max_scroll
                } else {
                    self.viewport.scroll_from_top.min(max_scroll)
                };
                let next = if up {
                    cur.saturating_sub(usize::from(lines))
                } else {
                    cur.saturating_add(usize::from(lines)).min(max_scroll)
                };
                if next == cur {
                    false
                } else {
                    self.viewport.auto_scroll = false;
                    self.viewport.scroll_from_top = next;
                    true
                }
            }
            SelectionPane::SidePanel => {
                let max_scroll = self.frame.selection_geom.side_panel_max_scroll;
                let cur = self.side_panel.scroll.min(max_scroll);
                let next = if up {
                    cur.saturating_sub(usize::from(lines))
                } else {
                    cur.saturating_add(usize::from(lines)).min(max_scroll)
                };
                if next == cur {
                    false
                } else {
                    self.side_panel.scroll = next;
                    true
                }
            }
            SelectionPane::Input => false,
        };
        if moved {
            self.selection.mark_pending_drag_sync();
        }
        moved
    }

    pub fn tick_selection_autoscroll(&mut self) -> bool {
        if !self.selection_needs_autoscroll() {
            return false;
        }
        let Some(dir) = self
            .selection
            .advance_autoscroll_step(&self.frame.selection_geom)
        else {
            return false;
        };
        match dir {
            DragScrollDir::Up(lines) => self.scroll_drag_pane(true, lines),
            DragScrollDir::Down(lines) => self.scroll_drag_pane(false, lines),
        }
    }
}
