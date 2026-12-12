//! 纯终端工作台 UI 层：双栏工作台、时间轴导轨、自适应 OKLab 色彩、`pi-emphasis` 视觉语法与词级 Diff。
//!
//! 本 crate 不依赖 `tokio`、`cordis`、`mizar-session`、`mizar-agent-loop` 或任何模型/工具运行时。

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

pub type UiEvent = mizar_client_core::ClientEvent;

pub use app::{
    AppAction, AppState, ApprovalMode, BashInputMode, ChatItem, LaunchpadQuickAction,
    LocalBashOutput, NoticeLevel, PendingSettingsModelPick, QueuedPrompt, SessionReplayItem,
    SessionSelection, SessionViewData, ToolState, UiAgentStatus, UiLogLevel, UiLogRecord,
    UiStepOutcome, UiTurnEndReason, turn_end_program_status,
};
pub use emphasis::EmphasisConfig;
pub use features::TuiFeatures;
pub use image_preview::ImagePreviewStore;
pub use overlay::SessionPickerItem;
pub use terminal::ScreenMode;
pub use theme::{TerminalColors, Theme, ThemePreset};
pub use tps::{TpsLedger, estimate_tokens_fraction};
pub use ui::{
    build_item_lines_for_scrollback, build_item_lines_for_scrollback_at,
    build_welcome_lines_for_scrollback, render,
};
