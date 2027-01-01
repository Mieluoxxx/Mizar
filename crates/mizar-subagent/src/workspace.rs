//! A child always reopens its original workspace. Missing checkouts, failed
//! mounts and changed project bindings must never fall back to the parent cwd.
use super::{Delegation, SubagentMode, SubagentSettings, WorkspaceKind};
use serde::Deserialize;
use serde_json::Value;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SpawnOptions {
    pub mode: Option<SubagentMode>,
    pub workspace: Option<WorkspaceKind>,
    pub write_scope: Option<Vec<String>>,
}

fn validate_scope(d: &Delegation) -> Result<(), String> {
    if !d.write_scope.is_empty() && d.mode != SubagentMode::Edit {
        return Err(
            "writeScope requires edit mode. Shell and external tools cannot be path-scoped".into(),
        );
    }
    if d.write_scope.len() > 128
        || d.write_scope.iter().any(|s| {
            s.trim().is_empty()
                || s.len() > 4096
                || s.contains('\0')
                || Path::new(s)
                    .components()
                    .any(|part| !matches!(part, Component::Normal(_)))
        })
    {
        return Err(
            "writeScope expects up to 128 relative file or directory paths without '..'".into(),
        );
    }
    Ok(())
}

impl SpawnOptions {
    pub(crate) fn resolve(
        self,
        settings: &SubagentSettings,
        parent: &Path,
    ) -> Result<Delegation, String> {
        if self.write_scope.as_ref().is_some_and(Vec::is_empty) {
            return Err("Omit writeScope or supply at least one path".into());
        }
        let workspace = self.workspace.unwrap_or(settings.workspace);
        let d = Delegation {
            mode: self.mode.unwrap_or(settings.default_mode),
            workspace,
            parent_cwd: parent
                .to_str()
                .ok_or("Workspace must be valid UTF-8")?
                .to_owned(),
            write_scope: self.write_scope.unwrap_or_default(),
            layerfs_project: if workspace == WorkspaceKind::Layerfs {
                settings.layerfs_project.clone()
            } else {
                None
            },
        };
        validate(&d, settings, parent)?;
        Ok(d)
    }
}

pub(crate) fn validate(
    d: &Delegation,
    settings: &SubagentSettings,
    parent: &Path,
) -> Result<(), String> {
    if d.mode > settings.max_mode {
        return Err(format!(
            "Requested mode exceeds subagent.maxMode ({})",
            settings.max_mode.as_str()
        ));
    }
    if !d.parent_cwd.is_empty() && Path::new(&d.parent_cwd) != parent {
        return Err("Parent workspace changed. Start a new subagent".into());
    }
    if d.workspace == WorkspaceKind::Layerfs {
        let project = d
            .layerfs_project
            .as_deref()
            .ok_or("Set subagent.layerfsProject and layerfsSource in global settings")?;
        if !project.contains('/')
            || project.starts_with('-')
            || Some(project) != settings.layerfs_project.as_deref()
            || settings
                .layerfs_source
                .as_ref()
                .filter(|p| p.is_absolute())
                .and_then(|p| p.canonicalize().ok())
                .as_deref()
                != Some(parent)
        {
            return Err(
                "LayerFS project must match the configured parent workspace (layerfsSource)".into(),
            );
        }
    }
    validate_scope(d)
}

async fn run(cmd: &mut Command) -> Result<String, String> {
    let name = cmd.as_std().get_program().to_string_lossy().into_owned();
    let output = cmd.stdin(Stdio::null()).kill_on_drop(true).output();
    let out = tokio::time::timeout(Duration::from_secs(60), output)
        .await
        .map_err(|_| format!("{name} timed out after 60 seconds"))?
        .map_err(|e| {
            if name == "layerfs" && e.kind() == std::io::ErrorKind::NotFound {
                "LayerFS requires your own layerfs 2.x CLI on PATH. Mizar does not install it. Choose shared or worktree to run without LayerFS.".to_owned()
            } else {
                format!("Cannot run {name}: {e}")
            }
        })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let error = serde_json::from_str::<Value>(&stderr).ok();
        let message = error
            .as_ref()
            .and_then(|e| e["message"].as_str())
            .unwrap_or(&stderr);
        return Err(format!(
            "{name} failed ({}): {}",
            out.status,
            message.trim().chars().take(600).collect::<String>()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

async fn layerfs(args: &[&str]) -> Result<Value, String> {
    let mut cmd = Command::new("layerfs");
    if std::env::var_os("LAYERFS_CALLER").is_none() {
        cmd.env("LAYERFS_CALLER", "mizar");
    }
    let output = run(cmd.args(args).arg("--json")).await?;
    serde_json::from_str(&output).map_err(|e| format!("Invalid LayerFS 2.x response: {e}"))
}

fn git(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
        ]);
    cmd
}

fn checkout_path(id: &str, settings: &SubagentSettings) -> Result<PathBuf, String> {
    if !id.starts_with("subagent-") || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Err("Invalid child workspace identifier".into());
    }
    let base = settings.workspace_root.as_deref()
        .ok_or("Persistent workspaces require a Mizar home and are disabled in --isolated mode. Use shared.")?;
    std::fs::create_dir_all(base).map_err(|e| e.to_string())?;
    Ok(base.canonicalize().map_err(|e| e.to_string())?.join(id))
}

async fn setup<T>(
    stop: &CancellationToken,
    operation: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    stop.run_until_cancelled(operation)
        .await
        .ok_or("Subagent service closed")?
}

pub(crate) async fn open(
    id: &str,
    d: &Delegation,
    parent: &Path,
    saved: Option<&str>,
    settings: &SubagentSettings,
    stop: &CancellationToken,
) -> Result<PathBuf, String> {
    if d.workspace == WorkspaceKind::Shared {
        return Ok(parent.to_owned());
    }
    let path = checkout_path(id, settings)?;
    let dest = path.to_str().ok_or("Workspace must be valid UTF-8")?;
    if let Some(saved) = saved
        && saved != dest
    {
        return Err("Isolated workspace path changed. Refusing to redirect child".into());
    }
    if path.is_symlink() {
        return Err("Child workspace cannot be a symlink".into());
    }
    match d.workspace {
        WorkspaceKind::Shared => unreachable!(),
        WorkspaceKind::Worktree => {
            let root = setup(
                stop,
                run(git(parent).args(["rev-parse", "--show-toplevel"])),
            )
            .await?;
            if Path::new(&root) != parent {
                return Err("Start worktree agents at the Git repository root".into());
            }
            if saved.is_none() {
                if path.try_exists().map_err(|e| e.to_string())? {
                    return Err("Child workspace already exists".into());
                }
                // Split registration from checkout. Cancelling a slow checkout must stop
                // the Git process doing the writes, not just its worktree-add parent.
                let result = async {
                    setup(
                        stop,
                        run(git(parent).args([
                            "worktree",
                            "add",
                            "--detach",
                            "--no-checkout",
                            dest,
                            "HEAD",
                        ])),
                    )
                    .await?;
                    setup(
                        stop,
                        run(git(&path).args(["read-tree", "--reset", "-u", "HEAD"])),
                    )
                    .await
                }
                .await;
                if let Err(err) = result {
                    if path.exists()
                        && let Err(cleanup) = remove_unpublished_tree(parent, &path).await
                    {
                        return Err(format!("{err}. Could not remove {dest}: {cleanup}"));
                    }
                    return Err(err);
                }
            } else {
                let list = setup(
                    stop,
                    run(git(parent).args(["worktree", "list", "--porcelain", "-z"])),
                )
                .await?;
                if !path.join(".git").is_file()
                    || !list
                        .split('\0')
                        .any(|s| s.strip_prefix("worktree ") == Some(dest))
                {
                    return Err("Original Git worktree is unavailable".into());
                }
            }
        }
        WorkspaceKind::Layerfs => {
            let project = d
                .layerfs_project
                .as_deref()
                .ok_or("Missing LayerFS project")?;
            if saved.is_some() && path.is_dir() {
                let mounts = setup(
                    stop,
                    layerfs(&[
                        "workspace",
                        "list",
                        "--project",
                        project,
                        "--detail",
                        "--limit",
                        "1000",
                    ]),
                )
                .await?;
                let handle = format!("host:{id}");
                if let Some(item) = mounts["items"]
                    .as_array()
                    .ok_or("Invalid LayerFS workspace list")?
                    .iter()
                    .find(|m| m["workspace"] == handle)
                {
                    if item["path"] != dest || item["branch"] != id || item["project"] != project {
                        return Err("LayerFS workspace does not match the saved session".into());
                    }
                    setup(stop, layerfs(&["workspace", "status", &handle])).await?;
                    return Ok(path);
                }
            }
            if saved.is_some() && path.exists() {
                if std::fs::read_dir(&path)
                    .map_err(|e| e.to_string())?
                    .next()
                    .is_some()
                {
                    return Err("LayerFS mount point must be empty".into());
                }
            } else {
                std::fs::create_dir(&path)
                    .map_err(|e| format!("Cannot create LayerFS mount point: {e}"))?;
            }
            if saved.is_none()
                && let Err(err) =
                    setup(stop, layerfs(&["branch", "fork", project, id, "main"])).await
            {
                let _ = std::fs::remove_dir(&path);
                return Err(err);
            }
            let mounted = setup(
                stop,
                layerfs(&["workspace", "mount", project, id, "--host", "--path", dest]),
            )
            .await
            .and_then(|mounted| {
                if mounted["path"] != dest || mounted["workspace"] != format!("host:{id}") {
                    return Err("LayerFS returned an unexpected workspace or path".to_owned());
                }
                Ok(())
            });
            if let Err(err) = mounted {
                // A daemon can finish mounting even if the calling CLI was cancelled.
                // Only a fresh fork is owned exclusively by this failed submission.
                if saved.is_none() {
                    let _ = layerfs(&["workspace", "unmount", &format!("host:{id}")]).await;
                    let removed = layerfs(&["branch", "remove", project, id]).await;
                    let _ = std::fs::remove_dir(&path);
                    if let Err(cleanup) = removed {
                        return Err(format!("{err}. Check LayerFS branch {id}: {cleanup}"));
                    }
                }
                return Err(err);
            }
        }
    }
    if !path.is_dir() {
        return Err("Isolated workspace was not created".into());
    }
    Ok(path)
}

pub(crate) async fn checkpoint(id: &str) -> Result<String, String> {
    let data = layerfs(&[
        "workspace",
        "commit",
        &format!("host:{id}"),
        "-m",
        "Mizar child turn",
    ])
    .await?;
    data["commit"]
        .as_str()
        .map(str::to_owned)
        .ok_or("Missing LayerFS commit".into())
}

// An unsuccessful checkpoint leaves the live mount available for manual recovery.
pub(crate) async fn close_layer(id: &str) -> Result<(), String> {
    checkpoint(id).await?;
    layerfs(&["workspace", "unmount", &format!("host:{id}")]).await?;
    Ok(())
}

// Only used with a freshly allocated ID before any child has entered the tree.
// Git requires the second --force to remove an interrupted "initializing" registration.
async fn remove_unpublished_tree(parent: &Path, path: &Path) -> Result<String, String> {
    run(git(parent)
        .args(["worktree", "remove", "--force", "--force"])
        .arg(path))
    .await
}

pub(crate) async fn discard_empty(id: &str, d: &Delegation, path: &Path) {
    match d.workspace {
        WorkspaceKind::Worktree => {
            let _ = remove_unpublished_tree(Path::new(&d.parent_cwd), path).await;
        }
        WorkspaceKind::Layerfs => {
            if close_layer(id).await.is_ok()
                && let Some(project) = d.layerfs_project.as_deref()
            {
                let _ = layerfs(&["branch", "remove", project, id]).await;
            }
        }
        WorkspaceKind::Shared => {}
    }
}
