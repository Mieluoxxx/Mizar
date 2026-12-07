//! 路径规范化与解析辅助函数（兼容 `~`、`@` 前缀及 macOS 常见 Unicode 空格变体）。

use std::path::{Path, PathBuf};

pub use mizar_tools::normalize_lexical;
use mizar_tools::resolve_canonical_target;

fn normalize_unicode_spaces(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\u{00A0}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            _ => c,
        })
        .collect()
}

pub fn expand_user_path(raw: &str) -> PathBuf {
    let trimmed = normalize_unicode_spaces(raw.trim());
    let without_at = trimmed.strip_prefix('@').unwrap_or(&trimmed);
    if without_at == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from("~"));
    }
    if let Some(rest) = without_at.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(without_at)
}

pub fn resolve_to_cwd(
    cwd: &Path,
    raw: &str,
    restrict_to_workspace: bool,
) -> Result<PathBuf, String> {
    resolve_to_cwd_with_extra(cwd, raw, restrict_to_workspace, &[])
}

pub fn resolve_to_cwd_with_extra(
    cwd: &Path,
    raw: &str,
    restrict_to_workspace: bool,
    extra_dirs: &[PathBuf],
) -> Result<PathBuf, String> {
    let abs_cwd = if cwd.is_absolute() {
        cwd.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| e.to_string())?
            .join(cwd)
    };
    let norm_root = normalize_lexical(&abs_cwd);
    let expanded = expand_user_path(raw);
    let candidate = if expanded.is_absolute() {
        expanded
    } else {
        norm_root.join(expanded)
    };
    let norm_target = normalize_lexical(&candidate);

    if restrict_to_workspace {
        let allowed_roots = collect_allowed_roots(&norm_root, extra_dirs);
        if !is_within_any_root(&allowed_roots, &norm_target) {
            return Err(format!("不允许访问工作区以外的路径：{raw}"));
        }
    }

    Ok(norm_target)
}

pub async fn resolve_read_path(
    cwd: &Path,
    raw: &str,
    restrict_to_workspace: bool,
) -> Result<PathBuf, String> {
    resolve_read_path_with_extra(cwd, raw, restrict_to_workspace, &[]).await
}

pub async fn resolve_read_path_with_extra(
    cwd: &Path,
    raw: &str,
    restrict_to_workspace: bool,
    extra_dirs: &[PathBuf],
) -> Result<PathBuf, String> {
    let primary = resolve_to_cwd_with_extra(cwd, raw, restrict_to_workspace, extra_dirs)?;
    if tokio::fs::try_exists(&primary).await.unwrap_or(false) {
        return Ok(primary);
    }

    let s = primary.to_string_lossy();
    let am_pm = s
        .replace(" AM.", "\u{202F}AM.")
        .replace(" PM.", "\u{202F}PM.");
    if am_pm != s {
        let alt = PathBuf::from(&am_pm);
        let abs_cwd = if cwd.is_absolute() {
            normalize_lexical(cwd)
        } else {
            std::env::current_dir()
                .map(|c| normalize_lexical(&c.join(cwd)))
                .unwrap_or_else(|_| normalize_lexical(cwd))
        };
        let allowed_roots = collect_allowed_roots(&abs_cwd, extra_dirs);
        if tokio::fs::try_exists(&alt).await.unwrap_or(false)
            && (!restrict_to_workspace || is_within_any_root(&allowed_roots, &alt))
        {
            return Ok(alt);
        }
    }

    Ok(primary)
}

fn collect_allowed_roots(norm_root: &Path, extra_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut roots = Vec::with_capacity(1 + extra_dirs.len());
    roots.push(norm_root.to_path_buf());
    for extra in extra_dirs {
        let expanded = expand_user_path(&extra.to_string_lossy());
        let resolved = if expanded.is_absolute() {
            expanded
        } else {
            norm_root.join(expanded)
        };
        roots.push(normalize_lexical(&resolved));
    }
    roots
}

fn is_within_any_root(roots: &[PathBuf], target: &Path) -> bool {
    let norm_target = normalize_lexical(target);
    for root in roots {
        if !norm_target.starts_with(root) {
            continue;
        }
        if let Ok(canon_root) = std::fs::canonicalize(root) {
            match resolve_canonical_target(&norm_target) {
                Ok(Some(canon_target)) if canon_target.starts_with(&canon_root) => return true,
                Ok(None) => return true,
                _ => continue,
            }
        } else {
            return true;
        }
    }
    false
}
