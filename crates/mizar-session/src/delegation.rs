//! The immutable delegation attached to a child session survives host restarts.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentMode {
    #[default]
    ReadOnly,
    Edit,
    Inherit,
}

impl SubagentMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::Edit => "edit",
            Self::Inherit => "inherit",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceKind {
    #[default]
    Shared,
    Worktree,
    Layerfs,
}

impl WorkspaceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Worktree => "worktree",
            Self::Layerfs => "layerfs",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Delegation {
    pub mode: SubagentMode,
    pub workspace: WorkspaceKind,
    pub write_scope: Vec<String>,
    pub parent_cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layerfs_project: Option<String>,
}

/// Host limits. Project-controlled settings cannot grant delegation rights.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct SubagentSettings {
    /// Host-owned persistence location. Settings files cannot supply this path.
    #[serde(skip)]
    pub workspace_root: Option<std::path::PathBuf>,
    pub default_mode: SubagentMode,
    pub max_mode: SubagentMode,
    pub max_active: usize,
    pub max_writers: usize,
    pub workspace: WorkspaceKind,
    pub layerfs_project: Option<String>,
    pub layerfs_source: Option<std::path::PathBuf>,
}

impl Default for SubagentSettings {
    fn default() -> Self {
        Self {
            workspace_root: None,
            default_mode: SubagentMode::ReadOnly,
            max_mode: SubagentMode::Edit,
            max_active: 128,
            max_writers: 8,
            workspace: WorkspaceKind::Shared,
            layerfs_project: None,
            layerfs_source: None,
        }
    }
}
