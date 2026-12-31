pub mod app;
pub mod diff_view;
pub mod editor;
pub mod emphasis;
pub mod features;
pub mod hyperlink;
pub mod image_preview;
pub mod markdown;
pub mod overlay;
pub mod selection;
pub mod side_panel;
pub mod terminal;
pub mod theme;
pub mod timeline_rail;
pub mod trajectory_scene;
pub mod ui;

pub use mizar_client_core::{HostExtensionFlags, PromptQueue, mentions, reveal, tps};

pub use app::{
    AppAction, AppState, ApprovalMode, BashInputMode, ChatItem, LocalBashOutput, NoticeLevel,
    PendingSettingsModelPick, QueuedPrompt, SessionReplayItem, SessionSelection, SessionViewData,
    ToolState, UiAgentStatus, UiEvent, UiLogLevel, UiLogRecord, UiStepOutcome, UiTurnEndReason,
    turn_end_program_status,
};
pub use emphasis::EmphasisConfig;
pub use features::TuiFeatures;
pub use image_preview::ImagePreviewStore;
pub use overlay::SessionPickerItem;
pub use theme::{TerminalColors, Theme, ThemePreset};
pub use tps::{TpsLedger, estimate_tokens_fraction};
pub use ui::render;

pub fn current_version() -> &'static str {
    option_env!("MIZAR_VERSION")
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(env!("CARGO_PKG_VERSION"))
}
