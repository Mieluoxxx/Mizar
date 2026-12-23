use std::path::PathBuf;
use std::time::{Duration, Instant};

use mizar_client_core::{NoticeLevel, UiTurnEndReason};
use mizar_llm_types::{ImageAttachment, TokenUsage};
use mizar_trajectory_core::TimelineMode;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use crate::hyperlink::ScreenLinkMap;
use crate::overlay::SettingEntry;
use crate::reveal::RevealController;
use crate::selection::SelectionGeometry;
use crate::terminal::ProgramStatusState;
use crate::timeline_rail::{RailGeometry, TimelineSnapshot};
use crate::tps::TpsLedger;

pub const IGNITION_DURATION: Duration = Duration::from_millis(1200);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatItem {
    User {
        text: String,
    },
    Assistant {
        reasoning: String,
        text: String,
    },
    ToolCall {
        id: String,
        name: String,
        args_summary: String,
        status: mizar_client_core::ToolState,
        output_preview: String,
    },
    Notice {
        level: NoticeLevel,
        text: String,
    },
}

pub fn turn_end_program_status(reason: &UiTurnEndReason) -> (ProgramStatusState, &'static str) {
    match reason {
        UiTurnEndReason::Completed => (ProgramStatusState::Done, "Turn completed"),
        UiTurnEndReason::Yielded => (ProgramStatusState::Idle, "Turn yielded"),
        UiTurnEndReason::Truncated => (ProgramStatusState::Idle, "Output truncated"),
        UiTurnEndReason::MaxSteps => (ProgramStatusState::Idle, "Max steps reached"),
        UiTurnEndReason::Cancelled => (ProgramStatusState::Idle, "Cancelled"),
        UiTurnEndReason::Error { .. } => (ProgramStatusState::Error, "Request failed"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchpadQuickAction {
    ModelPicker,
    ThemePicker,
    SkillPicker,
    TrajectoryScene,
    ToggleSidePanel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSettingsModelPick {
    pub setting_key: String,
    pub items: Vec<SettingEntry>,
    pub query: String,
    pub active_tab: usize,
    pub selected: usize,
    pub save_path_hint: String,
}

impl PendingSettingsModelPick {
    pub fn refresh_settings(&mut self, new_items: Vec<SettingEntry>) {
        crate::overlay::refresh_settings_items(
            &mut self.items,
            &self.query,
            &mut self.active_tab,
            &mut self.selected,
            new_items,
        );
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppAction {
    None,
    PasteClipboard,
    PastePathCandidate(String),
    SubmitPrompt(String),
    SubmitPromptWithImages {
        text: String,
        images: Vec<ImageAttachment>,
    },
    SteerPrompt(String),
    SteerPromptWithImages {
        text: String,
        images: Vec<ImageAttachment>,
    },
    ResumeInterruptedTurn,
    ResolveProviderSwitch {
        decision: crate::overlay::ProviderSwitchDecision,
        pending: crate::overlay::PendingColdStartSubmit,
    },
    RunLocalBash {
        command: String,
        exclude_from_context: bool,
    },
    CancelRun,
    StopJob(String),
    RecallPrompt(String),
    DiscardPrompt(String),
    PromotePrompt(String),
    Task(crate::overlay::TaskCommand),
    CompactSession(Option<String>),
    NewSession,
    OpenSessionPicker,
    ResumeSession(String),
    RenameSession(Option<String>),
    ShowStats,
    ShowSessionInfo,
    ShowTools,
    ShowMcp,
    ShowSkills,
    ShowInstructions,
    OpenSkillPicker,
    OpenSettings(Option<String>),
    ReloadRuntime,
    ApplySetting {
        key: String,
        value: String,
    },
    OpenSessionTree,
    ForkSessionAtSeq(u64),
    OpenExternalEditor,
    OpenUrl(String),
    SetMouseCapture(bool),
    ExportTrajectory(Option<PathBuf>),
    ShowOrSwitchModel(Option<String>),
    RefreshSidePanelData,
    RefreshSidePanelTools,
    OpenTrajectoryScene(TimelineMode),
    Quit,
}

pub struct FrameGeometry {
    pub jobs_rect: Option<Rect>,
    pub agents_rect: Option<Rect>,
    pub schedule_rect: Option<Rect>,
    pub selection_geom: SelectionGeometry,
    pub(crate) diagram_hits: Vec<(Rect, usize, crate::markdown::DiagramHeader)>,
    pub launchpad_hit_rects: Vec<(LaunchpadQuickAction, Rect)>,
    pub link_map: std::sync::Arc<ScreenLinkMap>,
    pub hovered_link_group: Option<u64>,
    pub rail_geo: Option<RailGeometry>,
    pub hovered_rail_row: Option<u16>,
    pub timeline_snap: TimelineSnapshot,
    pub last_buffer: Option<Buffer>,
    pub last_frame_width: u16,
}

impl Default for FrameGeometry {
    fn default() -> Self {
        Self {
            jobs_rect: None,
            agents_rect: None,
            schedule_rect: None,
            selection_geom: SelectionGeometry::default(),
            launchpad_hit_rects: Vec::new(),
            diagram_hits: Vec::new(),
            link_map: Default::default(),
            hovered_link_group: None,
            rail_geo: None,
            hovered_rail_row: None,
            timeline_snap: TimelineSnapshot::default(),
            last_buffer: None,
            last_frame_width: 120,
        }
    }
}

impl FrameGeometry {
    pub fn begin_frame(&mut self, width: u16) {
        self.last_frame_width = width;
        self.jobs_rect = None;
        self.agents_rect = None;
        self.schedule_rect = None;
        self.selection_geom.clear();
        self.launchpad_hit_rects.clear();
        self.diagram_hits.clear();
        if let Some(map) = std::sync::Arc::get_mut(&mut self.link_map) {
            map.clear();
        } else {
            self.link_map = Default::default();
        }
        self.rail_geo = None;
        self.timeline_snap = TimelineSnapshot::default();
    }

    pub fn hovered_link_url(&self) -> Option<&str> {
        let group = self.hovered_link_group?;
        self.link_map.group_url(group)
    }
}

pub struct ViewportState {
    pub scroll_from_top: usize,
    pub auto_scroll: bool,
    pub last_viewport_height: u16,
    pub last_total_lines: usize,
    pub mouse_capture_enabled: bool,
}

impl Default for ViewportState {
    fn default() -> Self {
        Self {
            scroll_from_top: 0,
            auto_scroll: true,
            last_viewport_height: 0,
            last_total_lines: 0,
            mouse_capture_enabled: true,
        }
    }
}

impl ViewportState {
    pub fn page_step(&self) -> u16 {
        self.last_viewport_height.saturating_sub(2).max(3)
    }

    pub fn scroll_up(&mut self, lines: u16) {
        let max_scroll = self
            .last_total_lines
            .saturating_sub(usize::from(self.last_viewport_height));
        if max_scroll == 0 {
            self.auto_scroll = true;
            self.scroll_from_top = 0;
            return;
        }
        let cur = if self.auto_scroll {
            max_scroll
        } else {
            self.scroll_from_top.min(max_scroll)
        };
        self.auto_scroll = false;
        self.scroll_from_top = cur.saturating_sub(usize::from(lines));
    }

    pub fn scroll_down(&mut self, lines: u16) {
        let max_scroll = self
            .last_total_lines
            .saturating_sub(usize::from(self.last_viewport_height));
        let next = self.scroll_from_top.saturating_add(usize::from(lines));
        if next >= max_scroll {
            self.auto_scroll = true;
            self.scroll_from_top = max_scroll;
        } else {
            self.scroll_from_top = next;
        }
    }

    pub fn scroll_to_bottom(&mut self) {
        self.auto_scroll = true;
        self.scroll_from_top = self
            .last_total_lines
            .saturating_sub(usize::from(self.last_viewport_height));
    }

    pub fn effective_scroll(&mut self, viewport_height: u16, total_lines: usize) -> usize {
        self.last_viewport_height = viewport_height;
        self.last_total_lines = total_lines;
        let max_scroll = total_lines.saturating_sub(usize::from(viewport_height));
        if self.auto_scroll {
            self.scroll_from_top = max_scroll;
        } else if max_scroll == 0 {
            self.scroll_from_top = 0;
            self.auto_scroll = true;
        } else if self.scroll_from_top > max_scroll {
            self.scroll_from_top = max_scroll;
        }
        self.scroll_from_top
    }

    pub fn reset_for_session(&mut self) {
        self.scroll_from_top = 0;
        self.auto_scroll = true;
    }
}

pub struct MetricsState {
    pub total_usage: TokenUsage,
    pub last_prompt_tokens: Option<u64>,
    pub handoff_progress_chars: usize,
    pub last_step_start_ms: Option<u128>,
    pub last_ttft_ms: Option<u64>,
    pub ttft_history: Vec<u64>,
    pub tps: TpsLedger,
    pub tps_history: Vec<f64>,
    pub spinner_tick: usize,
    pub reveal: RevealController,
    pub effort_ignition_at: Option<Instant>,
    pub flash_toast: Option<(String, Instant)>,
}

impl Default for MetricsState {
    fn default() -> Self {
        Self {
            total_usage: TokenUsage::default(),
            last_prompt_tokens: None,
            handoff_progress_chars: 0,
            last_step_start_ms: None,
            last_ttft_ms: None,
            ttft_history: Vec::new(),
            tps: TpsLedger::default(),
            tps_history: Vec::new(),
            spinner_tick: 0,
            reveal: RevealController::new(true),
            effort_ignition_at: None,
            flash_toast: None,
        }
    }
}

impl MetricsState {
    pub fn set_flash(&mut self, msg: impl Into<String>) {
        self.flash_toast = Some((msg.into(), Instant::now()));
    }

    pub fn active_flash(&mut self) -> Option<&str> {
        if let Some((_, at)) = self.flash_toast
            && at.elapsed() > Duration::from_secs(2)
        {
            self.flash_toast = None;
        }
        self.flash_toast.as_ref().map(|(s, _)| s.as_str())
    }

    pub fn advance_animations(&mut self, now: Instant) -> bool {
        if self
            .effort_ignition_at
            .is_some_and(|start| now >= start + IGNITION_DURATION)
        {
            self.effort_ignition_at = None;
            return true;
        }
        false
    }

    pub fn reset_for_session(&mut self) {
        self.reveal.clear();
        self.total_usage = TokenUsage::default();
        self.last_prompt_tokens = None;
        self.handoff_progress_chars = 0;
        self.last_step_start_ms = None;
        self.last_ttft_ms = None;
        self.ttft_history.clear();
        self.tps.reset();
        self.tps_history.clear();
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RevisionCounters {
    pub session: u64,
    pub workspace: u64,
    pub skills: u64,
    pub approval: u64,
    pub welcome: u64,
}

impl RevisionCounters {
    pub fn bump_all_for_session(&mut self) {
        self.session = self.session.wrapping_add(1);
        self.workspace = self.workspace.wrapping_add(1);
        self.skills = self.skills.wrapping_add(1);
        self.approval = self.approval.wrapping_add(1);
        self.welcome = self.welcome.wrapping_add(1);
    }

    pub fn bump_welcome(&mut self) {
        self.welcome = self.welcome.wrapping_add(1);
    }
}
