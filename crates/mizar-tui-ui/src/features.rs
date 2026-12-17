use mizar_client_core::HostExtensionFlags;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TuiFeatures {
    pub emphasis: bool,
    pub side_panel: bool,
    pub timeline_rail: bool,
    pub trajectory_view: bool,
    pub selection: bool,
    pub clipboard: bool,
    pub local_bash: bool,
    pub file_mentions: bool,
}

impl Default for TuiFeatures {
    fn default() -> Self {
        Self {
            emphasis: true,
            side_panel: true,
            timeline_rail: true,
            trajectory_view: true,
            selection: true,
            clipboard: true,
            local_bash: true,
            file_mentions: true,
        }
    }
}

impl From<&HostExtensionFlags> for TuiFeatures {
    fn from(flags: &HostExtensionFlags) -> Self {
        Self {
            emphasis: flags.tui && flags.tui_emphasis,
            side_panel: flags.tui && flags.tui_side_panel,
            timeline_rail: flags.tui && flags.tui_timeline_rail,
            trajectory_view: flags.tui && flags.tui_trajectory_view,
            selection: flags.tui && flags.tui_selection,
            clipboard: flags.tui && flags.tui_clipboard,
            local_bash: flags.local_bash,
            file_mentions: flags.file_mentions,
        }
    }
}

impl From<HostExtensionFlags> for TuiFeatures {
    fn from(flags: HostExtensionFlags) -> Self {
        Self::from(&flags)
    }
}
