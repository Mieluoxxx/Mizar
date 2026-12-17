use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use cordis::{BoxFuture, Context, CordisError, Service};
use mizar_system_prompt::{PromptSection, SystemPrompt};

pub const SERVICE_MODEL_PROMPTS: &str = "modelPrompts";
pub const PLUGIN_MODEL_PROMPTS: &str = "model-prompts";
pub const MODEL_PROMPTS_SECTION_ID: &str = "model_prompts";
pub const MODEL_PROMPTS_SECTION_ORDER: i32 = 10;
pub const DEFAULT_MAX_FILE_BYTES: usize = 65_536;

pub const BUILTIN_MODEL_PROMPTS: &[(&str, &str)] =
    &[("deepseek", include_str!("../prompts/deepseek.md"))];

#[derive(Debug, Clone)]
pub struct ModelPromptsConfig {
    pub enabled: bool,
    pub include_builtins: bool,
    pub mizar_home: Option<PathBuf>,
    pub include_default_global: bool,
    pub prompt_dir: Option<PathBuf>,
    pub max_file_bytes: usize,
}

impl Default for ModelPromptsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            include_builtins: true,
            mizar_home: None,
            include_default_global: true,
            prompt_dir: None,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelPromptSource {
    Builtin,
    UserFile(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPromptEntry {
    pub id: String,
    pub source: ModelPromptSource,
    pub content: String,
    pub rendered: String,
}

#[derive(Default)]
struct LoadedModelPrompts {
    entries: Vec<ModelPromptEntry>,
    warnings: Vec<String>,
}

pub struct ModelPrompts {
    config: ModelPromptsConfig,
    prompt_dir: Option<PathBuf>,
    loaded: RwLock<LoadedModelPrompts>,
}

impl ModelPrompts {
    pub fn config(&self) -> &ModelPromptsConfig {
        &self.config
    }

    pub fn prompt_dir(&self) -> Option<&Path> {
        self.prompt_dir.as_deref()
    }

    pub fn entries(&self) -> Vec<ModelPromptEntry> {
        self.loaded.read().unwrap().entries.clone()
    }

    pub fn warnings(&self) -> Vec<String> {
        self.loaded.read().unwrap().warnings.clone()
    }

    pub fn match_model(&self, model: &str) -> Option<ModelPromptEntry> {
        let normalized = normalize_model_id(model)?;
        self.loaded
            .read()
            .unwrap()
            .entries
            .iter()
            .find(|entry| matches_model_prefix(&entry.id, &normalized))
            .cloned()
    }

    pub fn reload(&self) -> Vec<String> {
        if !self.config.enabled {
            return Vec::new();
        }
        let (entries, warnings) = load_prompt_entries(
            self.config.include_builtins,
            self.prompt_dir.as_deref(),
            self.config.max_file_bytes,
        );
        *self.loaded.write().unwrap() = LoadedModelPrompts {
            entries,
            warnings: warnings.clone(),
        };
        warnings
    }
}

impl Service for ModelPrompts {
    type Config = ModelPromptsConfig;

    fn service_name() -> &'static str {
        SERVICE_MODEL_PROMPTS
    }

    fn plugin_name() -> &'static str {
        PLUGIN_MODEL_PROMPTS
    }

    fn create(ctx: &Context, config: Self::Config) -> Result<Arc<Self>, CordisError> {
        if !config.enabled {
            return Ok(Arc::new(Self {
                config,
                prompt_dir: None,
                loaded: RwLock::default(),
            }));
        }

        let prompt_dir = resolve_prompt_dir(&config);
        let (entries, warnings) = load_prompt_entries(
            config.include_builtins,
            prompt_dir.as_deref(),
            config.max_file_bytes,
        );

        if !warnings.is_empty() {
            let logger = ctx.logger_named(PLUGIN_MODEL_PROMPTS);
            for warning in &warnings {
                logger.warn(warning.clone());
            }
        }

        Ok(Arc::new(Self {
            config,
            prompt_dir,
            loaded: RwLock::new(LoadedModelPrompts { entries, warnings }),
        }))
    }

    fn init(self: Arc<Self>, ctx: &Context) -> BoxFuture<'static, Result<(), CordisError>> {
        let ctx_clone = ctx.clone();
        Box::pin(async move {
            if !self.config.enabled {
                return Ok(());
            }

            let weak = Arc::downgrade(&self);
            let prompt_fiber = ctx_clone.try_inject(["systemPrompt"], move |c| {
                let weak = weak.clone();
                async move {
                    let sp = c.service::<SystemPrompt>("systemPrompt")?;
                    c.effect("model-prompts.system-prompt", move || {
                        Ok::<_, CordisError>(Some(sp.section(PromptSection::new_contextual(
                            MODEL_PROMPTS_SECTION_ID,
                            MODEL_PROMPTS_SECTION_ORDER,
                            move |render_ctx| {
                                let svc = weak.upgrade()?;
                                let model = render_ctx.model?;
                                svc.match_model(model).map(|entry| entry.rendered)
                            },
                        ))))
                    })?;
                    Ok::<_, CordisError>(())
                }
            })?;
            if ctx_clone.get::<SystemPrompt>("systemPrompt").is_some() {
                prompt_fiber.wait_settled().await?;
            }

            Ok(())
        })
    }
}

pub trait ModelPromptsContextExt {
    fn model_prompts(&self) -> Result<Arc<ModelPrompts>, CordisError>;
}

impl ModelPromptsContextExt for Context {
    fn model_prompts(&self) -> Result<Arc<ModelPrompts>, CordisError> {
        self.service::<ModelPrompts>(SERVICE_MODEL_PROMPTS)
    }
}

pub fn resolve_mizar_home(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = explicit {
        return Some(dir.to_path_buf());
    }
    if let Ok(raw) = std::env::var("MIZAR_HOME") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    dirs::home_dir().map(|home| home.join(".mizar"))
}

fn resolve_prompt_dir(config: &ModelPromptsConfig) -> Option<PathBuf> {
    if let Some(dir) = &config.prompt_dir {
        return Some(dir.clone());
    }
    if !config.include_default_global {
        return None;
    }
    resolve_mizar_home(config.mizar_home.as_deref()).map(|home| home.join("prompt"))
}

fn normalize_model_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let tail = trimmed.rsplit('/').next().unwrap_or(trimmed).trim();
    if tail.is_empty() {
        return None;
    }
    Some(tail.to_ascii_lowercase())
}

fn matches_model_prefix(pattern_id: &str, normalized_model: &str) -> bool {
    if normalized_model == pattern_id {
        return true;
    }
    let Some(rest) = normalized_model.strip_prefix(pattern_id) else {
        return false;
    };
    matches!(
        rest.as_bytes().first(),
        Some(b'-' | b'_' | b'.' | b':' | b'@')
    )
}

fn escape_xml_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn render_model_instructions(id: &str, content: &str) -> String {
    format!(
        "<model_instructions id=\"{}\">\n{}\n</model_instructions>",
        escape_xml_attr(id),
        content
    )
}

fn load_prompt_entries(
    include_builtins: bool,
    dir: Option<&Path>,
    max_file_bytes: usize,
) -> (Vec<ModelPromptEntry>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut by_id: BTreeMap<String, ModelPromptEntry> = BTreeMap::new();

    if include_builtins {
        for &(raw_id, raw_content) in BUILTIN_MODEL_PROMPTS {
            let id = raw_id.trim().to_ascii_lowercase();
            let trimmed = raw_content.trim();
            if id.is_empty() || trimmed.is_empty() {
                continue;
            }
            let rendered = render_model_instructions(&id, trimmed);
            by_id.insert(
                id.clone(),
                ModelPromptEntry {
                    id,
                    source: ModelPromptSource::Builtin,
                    content: trimmed.to_owned(),
                    rendered,
                },
            );
        }
    }

    if let Some(dir) = dir {
        load_user_dir(dir, max_file_bytes, &mut by_id, &mut warnings);
    }

    let mut entries: Vec<ModelPromptEntry> = by_id.into_values().collect();
    entries.sort_unstable_by(|a, b| b.id.len().cmp(&a.id.len()).then_with(|| a.id.cmp(&b.id)));
    (entries, warnings)
}

fn load_user_dir(
    dir: &Path,
    max_file_bytes: usize,
    by_id: &mut BTreeMap<String, ModelPromptEntry>,
    warnings: &mut Vec<String>,
) {
    let read_dir = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => {
            warnings.push(format!("无法读取模型提示词目录 `{}`: {err}", dir.display()));
            return;
        }
    };

    let mut paths = Vec::new();
    for entry in read_dir {
        match entry {
            Ok(item) => paths.push(item.path()),
            Err(err) => warnings.push(format!(
                "遍历模型提示词目录 `{}` 失败: {err}",
                dir.display()
            )),
        }
    }
    paths.sort();

    let mut seen_user_ids: BTreeSet<String> = BTreeSet::new();
    for path in paths {
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if !ext.eq_ignore_ascii_case("md") {
            continue;
        }
        let Ok(meta) = fs::metadata(&path) else {
            warnings.push(format!("无法读取模型提示词元数据 `{}`", path.display()));
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Some(raw_stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let id = raw_stem.trim().to_ascii_lowercase();
        if id.is_empty() || id.starts_with('.') || id.chars().any(char::is_whitespace) {
            warnings.push(format!(
                "忽略非法模型提示词文件名 `{}`（文件名需为不含空白的模型 ID 前缀）",
                path.display()
            ));
            continue;
        }
        if meta.len() > max_file_bytes as u64 {
            warnings.push(format!(
                "忽略过大的模型提示词文件 `{}`（{} 字节，上限 {} 字节）",
                path.display(),
                meta.len(),
                max_file_bytes
            ));
            continue;
        }
        let raw_content = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) => {
                warnings.push(format!(
                    "读取模型提示词文件 `{}` 失败: {err}",
                    path.display()
                ));
                continue;
            }
        };

        let is_user_dup = !seen_user_ids.insert(id.clone());
        let trimmed = raw_content.trim();
        if trimmed.is_empty() {
            by_id.remove(&id);
            continue;
        }
        let rendered = render_model_instructions(&id, trimmed);
        let entry = ModelPromptEntry {
            id: id.clone(),
            source: ModelPromptSource::UserFile(path.clone()),
            content: trimmed.to_owned(),
            rendered,
        };
        let prev = by_id.insert(id, entry);
        if is_user_dup
            && let Some(prev) = prev
            && let ModelPromptSource::UserFile(prev_path) = prev.source
        {
            warnings.push(format!(
                "检测到同名模型提示词前缀 `{}`，已用 `{}` 覆盖 `{}`",
                prev.id,
                path.display(),
                prev_path.display()
            ));
        }
    }
}
