use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::config::{CONFIG_DIR_NAME, resolve_global_config_dir};
use crate::{now_millis, sha256_hex};

pub const PROJECT_TRUST_FILE: &str = "project-trust.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrustPolicy {
    Interactive,
    #[default]
    Headless,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProjectTrustRecord {
    pub canonical_root: PathBuf,
    pub fingerprint: String,
    #[serde(default)]
    pub approved_files: Vec<String>,
    #[serde(default)]
    pub approved_digests: BTreeMap<String, String>,
    #[serde(default)]
    pub updated_at_ms: u128,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustStatus {
    /// No executable project files are present, so trust is not required.
    NotRequired,
    Trusted(ProjectTrustRecord),
    Untrusted {
        canonical_root: PathBuf,
        fingerprint: String,
        files: Vec<String>,
    },
    Modified {
        canonical_root: PathBuf,
        expected: String,
        actual: String,
        files: Vec<String>,
    },
    InvalidStore(String),
}

impl TrustStatus {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::NotRequired | Self::Trusted(_))
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::NotRequired => "not-required",
            Self::Trusted(_) => "trusted",
            Self::Untrusted { .. } => "untrusted",
            Self::Modified { .. } => "modified",
            Self::InvalidStore(_) => "invalid-store",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct TrustStoreFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    projects: BTreeMap<String, ProjectTrustRecord>,
}

fn default_version() -> u32 {
    1
}

pub fn canonical_project_root(workspace: &Path) -> PathBuf {
    std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf())
}

pub fn default_trust_store_path() -> Option<PathBuf> {
    resolve_global_config_dir().map(|dir| dir.join(PROJECT_TRUST_FILE))
}

struct FileFingerprint {
    fingerprint: String,
    files: Vec<String>,
    digests: BTreeMap<String, String>,
}

fn hash_file_entries(root: &Path, files: &[PathBuf]) -> Result<FileFingerprint, String> {
    let canon_root = canonical_project_root(root);
    let mut entries: Vec<(String, String)> = Vec::new();
    for path in files {
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        let rel = canon
            .strip_prefix(&canon_root)
            .unwrap_or(&canon)
            .to_string_lossy()
            .replace('\\', "/");
        let bytes = std::fs::read(&canon).map_err(|e| format!("{}: {e}", canon.display()))?;
        let digest = sha256_hex(&bytes);
        entries.push((rel, digest));
    }
    entries.sort();
    entries.dedup();
    if entries.is_empty() {
        return Ok(FileFingerprint {
            fingerprint: String::new(),
            files: Vec::new(),
            digests: BTreeMap::new(),
        });
    }
    let mut hasher_input = String::new();
    let mut approved_files = Vec::with_capacity(entries.len());
    let mut approved_digests = BTreeMap::new();
    for (rel, digest) in entries {
        hasher_input.push_str(&rel);
        hasher_input.push('\0');
        hasher_input.push_str(&digest);
        hasher_input.push('\n');
        approved_files.push(rel.clone());
        approved_digests.insert(rel, digest);
    }
    Ok(FileFingerprint {
        fingerprint: sha256_hex(hasher_input.as_bytes()),
        files: approved_files,
        digests: approved_digests,
    })
}

pub fn fingerprint_files(root: &Path, files: &[PathBuf]) -> Result<(String, Vec<String>), String> {
    let fp = hash_file_entries(root, files)?;
    Ok((fp.fingerprint, fp.files))
}

pub fn collect_project_mcp_files(workspace: &Path) -> Vec<PathBuf> {
    let path = workspace.join(CONFIG_DIR_NAME).join("mcp.json");
    if path.is_file() {
        vec![path]
    } else {
        Vec::new()
    }
}

#[derive(Debug, Clone)]
pub struct ProjectTrustStore {
    store_path: Option<PathBuf>,
}

impl ProjectTrustStore {
    pub fn from_env() -> Self {
        Self {
            store_path: default_trust_store_path(),
        }
    }

    pub fn new(store_path: impl Into<PathBuf>) -> Self {
        Self {
            store_path: Some(store_path.into()),
        }
    }

    pub fn store_path(&self) -> Option<&Path> {
        self.store_path.as_deref()
    }

    fn load(&self) -> Result<TrustStoreFile, String> {
        let Some(path) = &self.store_path else {
            return Ok(TrustStoreFile::default());
        };
        if !path.exists() {
            return Ok(TrustStoreFile::default());
        }
        let raw = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let no_bom = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
        serde_json::from_str(no_bom).map_err(|e| format!("{}: {e}", path.display()))
    }

    fn with_store_lock<T>(&self, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let Some(path) = &self.store_path else {
            return f();
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let lock_path = path.with_extension("json.lock");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| format!("{}: {e}", lock_path.display()))?;
        file.lock()
            .map_err(|e| format!("{}: {e}", lock_path.display()))?;
        let res = f();
        drop(file);
        res
    }

    fn save(&self, file: &TrustStoreFile) -> Result<(), String> {
        let Some(path) = &self.store_path else {
            return Err("cannot resolve global config directory for project trust store".into());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let encoded = serde_json::to_string_pretty(file)
            .map_err(|e| format!("serialize trust store: {e}"))?;
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("project-trust.json");
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp = parent.join(format!(".{name}.tmp.{}.{nanos}", std::process::id()));
        let write_res = (|| -> Result<(), String> {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .map_err(|e| format!("{}: {e}", tmp.display()))?;
            f.write_all(encoded.as_bytes())
                .map_err(|e| format!("{}: {e}", tmp.display()))?;
            f.sync_all()
                .map_err(|e| format!("{}: {e}", tmp.display()))?;
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        std::fs::rename(&tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("{}: {e}", path.display())
        })?;
        Ok(())
    }

    fn evaluate_fingerprint(&self, canonical_root: PathBuf, fp: FileFingerprint) -> TrustStatus {
        let FileFingerprint {
            fingerprint,
            files,
            digests,
        } = fp;
        if files.is_empty() {
            return TrustStatus::NotRequired;
        }
        let store = match self.load() {
            Ok(store) => store,
            Err(err) => return TrustStatus::InvalidStore(err),
        };
        let key = canonical_root.to_string_lossy().to_string();
        let Some(record) = store.projects.get(&key) else {
            return TrustStatus::Untrusted {
                canonical_root,
                fingerprint,
                files,
            };
        };
        if !record.approved_digests.is_empty() {
            let mut missing_or_changed = false;
            let mut any_missing = false;
            for (rel, actual_digest) in &digests {
                match record.approved_digests.get(rel) {
                    Some(expected_digest) if expected_digest == actual_digest => {}
                    Some(_) => missing_or_changed = true,
                    None => any_missing = true,
                }
            }
            if !missing_or_changed && !any_missing {
                return TrustStatus::Trusted(record.clone());
            }
            if missing_or_changed {
                return TrustStatus::Modified {
                    canonical_root,
                    expected: record.fingerprint.clone(),
                    actual: fingerprint,
                    files,
                };
            }
            return TrustStatus::Untrusted {
                canonical_root,
                fingerprint,
                files,
            };
        }
        if record.fingerprint == fingerprint {
            TrustStatus::Trusted(record.clone())
        } else {
            TrustStatus::Modified {
                canonical_root,
                expected: record.fingerprint.clone(),
                actual: fingerprint,
                files,
            }
        }
    }

    pub fn check(&self, workspace: &Path, executable_files: &[PathBuf]) -> TrustStatus {
        let canonical_root = canonical_project_root(workspace);
        let fp = match hash_file_entries(&canonical_root, executable_files) {
            Ok(fp) => fp,
            Err(err) => return TrustStatus::InvalidStore(err),
        };
        self.evaluate_fingerprint(canonical_root, fp)
    }

    /// Evaluates project trust against already-read file contents so callers
    /// bind parsing and trust verification to the same snapshot.
    pub fn check_contents(&self, workspace: &Path, files: &[(PathBuf, Vec<u8>)]) -> TrustStatus {
        let canonical_root = canonical_project_root(workspace);
        let mut entries: Vec<(String, String)> = files
            .iter()
            .map(|(path, bytes)| {
                let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
                let rel = canon
                    .strip_prefix(&canonical_root)
                    .unwrap_or(&canon)
                    .to_string_lossy()
                    .replace('\\', "/");
                (rel, sha256_hex(bytes))
            })
            .collect();
        entries.sort();
        entries.dedup();
        if entries.is_empty() {
            return TrustStatus::NotRequired;
        }
        let mut hasher_input = String::new();
        let mut approved_files = Vec::with_capacity(entries.len());
        let mut approved_digests = BTreeMap::new();
        for (rel, digest) in entries {
            hasher_input.push_str(&rel);
            hasher_input.push('\0');
            hasher_input.push_str(&digest);
            hasher_input.push('\n');
            approved_files.push(rel.clone());
            approved_digests.insert(rel, digest);
        }
        let fp = FileFingerprint {
            fingerprint: sha256_hex(hasher_input.as_bytes()),
            files: approved_files,
            digests: approved_digests,
        };
        self.evaluate_fingerprint(canonical_root, fp)
    }

    pub fn approve(
        &self,
        workspace: &Path,
        executable_files: &[PathBuf],
    ) -> Result<ProjectTrustRecord, String> {
        self.with_store_lock(|| {
            let canonical_root = canonical_project_root(workspace);
            let FileFingerprint {
                fingerprint,
                files: approved_files,
                digests: approved_digests,
            } = hash_file_entries(&canonical_root, executable_files)?;
            if approved_files.is_empty() {
                return Err("no executable project files found to trust".into());
            }
            let mut store = self.load()?;
            let key = canonical_root.to_string_lossy().to_string();
            let record = ProjectTrustRecord {
                canonical_root,
                fingerprint,
                approved_files,
                approved_digests,
                updated_at_ms: now_millis(),
            };
            store.projects.insert(key, record.clone());
            self.save(&store)?;
            Ok(record)
        })
    }

    pub fn revoke(&self, workspace: &Path) -> Result<bool, String> {
        self.with_store_lock(|| {
            let canonical_root = canonical_project_root(workspace);
            let key = canonical_root.to_string_lossy().to_string();
            let mut store = self.load()?;
            let removed = store.projects.remove(&key).is_some();
            if removed {
                self.save(&store)?;
            }
            Ok(removed)
        })
    }

    pub fn list(&self) -> Result<Vec<ProjectTrustRecord>, String> {
        let store = self.load()?;
        Ok(store.projects.into_values().collect())
    }
}
