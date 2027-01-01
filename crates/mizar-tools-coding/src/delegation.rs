use mizar_tools::{ToolCallContext, delegation::DelegatedTools};
use std::io::{Error, ErrorKind, Result};
use std::path::Path;

fn guard(call: &ToolCallContext) -> Option<&DelegatedTools> {
    call.session_config
        .as_ref()?
        .delegation
        .as_deref()
        .filter(|d| d.guarded_edits)
}

pub(crate) fn observe(call: &ToolCallContext, path: &Path, meta: &std::fs::Metadata) {
    if let Some(d) = guard(call) {
        d.observe(path, meta);
    }
}

// Called inside the same per-file mutation queue as parent edits. A scope is a
// relative path, never a glob. Reject link aliases even if their target is in-tree.
pub(crate) async fn check(call: &ToolCallContext, root: &Path, target: &Path) -> Result<()> {
    let Some(d) = guard(call) else {
        return Ok(());
    };
    let denied = || {
        Error::new(
            ErrorKind::PermissionDenied,
            "Path outside delegated write scope or unsafe link",
        )
    };
    let relative = target.strip_prefix(root).map_err(|_| denied())?;
    if relative.components().any(|segment| {
        let name = segment.as_os_str();
        name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(".mizar")
    }) || relative.as_os_str().is_empty()
        || (!d.write_scope.is_empty() && !d.write_scope.iter().any(|p| relative.starts_with(p)))
    {
        return Err(denied());
    }
    let mut current = root.to_owned();
    for segment in relative.components() {
        current.push(segment);
        match tokio::fs::symlink_metadata(&current).await {
            Ok(m) if m.is_symlink() => return Err(denied()),
            Ok(m) if current == target => {
                if !m.is_file() {
                    return Err(denied());
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if m.nlink() != 1 {
                        return Err(denied());
                    }
                }
                if !d.unchanged(target, &m) {
                    return Err(Error::other(
                        "File changed or not yet read by this subagent. Read it again before writing.",
                    ));
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if d.was_read(target) {
                    return Err(Error::other(
                        "File was removed since it was read. Refusing to recreate it.",
                    ));
                }
                break;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub(crate) async fn written(call: &ToolCallContext, path: &Path) {
    if let Some(cfg) = &call.session_config
        && let Some(d) = &cfg.delegation
    {
        let relative = cfg
            .cwd
            .as_deref()
            .and_then(|root| path.strip_prefix(root).ok())
            .unwrap_or(path);
        d.record_write(relative);
        if d.guarded_edits
            && let Ok(meta) = tokio::fs::metadata(path).await
        {
            d.observe(path, &meta);
        }
    }
}
