use crate::{
    AgentSpineConfig, AgentToolsMode, CliLlmOverride, EnvLlmOverride, LoadedMizarConfig,
    ResolvedLlmRouter, load_mizar_config, load_mizar_config_isolated, resolve_default_sessions_dir,
};
use mizar_tools_coding::CodingToolsPreset;
use std::path::Path;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HostProfile {
    InteractiveTui,
    HeadlessExec,
    Bridge,
    Acp,
}

#[derive(Default, Clone, Debug)]
pub struct HostOptions {
    pub llm: CliLlmOverride,
    pub max_steps: Option<usize>,
    pub max_tokens: Option<u32>,
    pub isolated: bool,
    pub mock: bool,
    pub no_persist: bool,
    pub preset: Option<CodingToolsPreset>,
    pub tools: Vec<String>,
    pub exclude_tools: Vec<String>,
    pub no_mcp: bool,
    pub only_mcp: Vec<String>,
    pub no_codemode: bool,
    pub no_skills: bool,
    pub no_mentions: bool,
    pub no_instructions: bool,
    pub approve: Option<bool>,
}

impl HostOptions {
    pub fn has_route_override(&self) -> bool {
        self.mock
            || self.llm.provider.is_some()
            || self.llm.model.is_some()
            || self.llm.protocol.is_some()
            || self.llm.base_url.is_some()
            || ["MODEL", "PROTOCOL", "BASE_URL"]
                .iter()
                .any(|key| std::env::var(key).is_ok_and(|s| !s.trim().is_empty()))
    }
}

pub struct HostDiagnostic {
    pub source: &'static str,
    pub message: String,
}

pub struct HostConfig {
    pub loaded: LoadedMizarConfig,
    pub spine: AgentSpineConfig,
    pub resolved: ResolvedLlmRouter,
    pub ask: bool,
    pub diagnostics: Vec<HostDiagnostic>,
}

pub fn approval_requested(opts: &HostOptions, ui: Option<&crate::config::UiSettings>) -> bool {
    opts.approve.unwrap_or_else(|| {
        ui.and_then(|ui| ui.approval_mode.as_deref())
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("ask"))
    })
}

pub fn cli_disabled_plugins(opts: &HostOptions) -> Vec<String> {
    let mut out = Vec::new();
    let read_only = opts.preset == Some(CodingToolsPreset::ReadOnly);
    if read_only {
        out.push("local-bash".to_string());
        out.push("codemode".to_string());
        if opts.only_mcp.is_empty() {
            out.push("mcp".to_string());
        }
    }
    if opts.no_mentions {
        out.push("file-mentions".to_string());
    }
    if opts.no_mcp {
        out.push("mcp".to_string());
    }
    if opts.no_codemode {
        out.push("codemode".to_string());
    }
    if opts.no_skills {
        out.push("skills".to_string());
    }
    if opts.no_instructions {
        out.push("instructions".to_string());
    }
    crate::config::normalize_disabled_plugins(out)
}

pub fn assemble_host(
    workspace: &Path,
    profile: HostProfile,
    opts: &HostOptions,
) -> Result<HostConfig, Vec<HostDiagnostic>> {
    let mut loaded = if opts.isolated {
        load_mizar_config_isolated(workspace)
    } else {
        load_mizar_config(workspace)
    };
    let mut diagnostics: Vec<_> = loaded
        .errors
        .drain(..)
        .map(|message| HostDiagnostic {
            source: "config",
            message,
        })
        .collect();
    if profile == HostProfile::HeadlessExec && !diagnostics.is_empty() {
        return Err(diagnostics);
    }
    let mut spine = if profile == HostProfile::Bridge {
        let mut spine = AgentSpineConfig::new(workspace);
        loaded.apply_jobs(&mut spine);
        // Mirror mizar-bridge's isolated mode, which also skips project mcp.json.
        #[cfg(feature = "hooks")]
        if opts.isolated {
            spine.hooks = None;
        }
        #[cfg(feature = "model-prompts")]
        if let Some(dst) = spine.model_prompts.as_mut() {
            dst.mizar_home = loaded.global_dir.clone();
            dst.include_default_global = !opts.isolated;
        }
        #[cfg(feature = "plugins")]
        if opts.isolated {
            spine.plugins = None;
        } else if let Some(dst) = spine.plugins.as_mut() {
            dst.global_plugins_dir = loaded.global_dir.as_ref().map(|d| d.join("plugins"));
        }
        spine
    } else {
        let mut spine = AgentSpineConfig::coding(workspace);
        if !opts.isolated && !opts.no_persist {
            spine.sessions_dir = resolve_default_sessions_dir();
        }
        loaded.apply_to_spine(&mut spine);
        if opts.isolated || opts.no_persist {
            spine.sessions_dir = None;
        }
        apply_resources(&mut spine, &loaded, opts);
        spine.agent.max_steps = opts.max_steps.or(spine.agent.max_steps);
        spine.agent.max_tokens = opts.max_tokens.or(spine.agent.max_tokens);
        spine.agent.reasoning_effort = opts.llm.reasoning_effort.or(spine.agent.reasoning_effort);
        spine
    };
    #[cfg(feature = "session-title")]
    if !matches!(profile, HostProfile::InteractiveTui | HostProfile::Acp) {
        spine.session_title = None;
    }
    let ask =
        profile != HostProfile::Bridge && approval_requested(opts, loaded.settings.ui.as_ref());
    if ask {
        spine.disabled_plugins.retain(|s| s != "approval-gate");
    }
    let resolve = (|| -> Result<ResolvedLlmRouter, String> {
        if profile == HostProfile::Bridge && opts.mock {
            return Ok(ResolvedLlmRouter::mock());
        }
        let env = EnvLlmOverride::from_env(&opts.llm)?;
        #[cfg(feature = "handoff")]
        if profile != HostProfile::Bridge {
            opts.llm.apply_context_window(&env, &mut spine);
        }
        if opts.mock {
            return Ok(ResolvedLlmRouter::mock());
        }
        loaded
            .resolve_llm_router_with_cli(env, opts.llm.clone())
            .map_err(|e| e.to_string())
    })();
    let resolved = match resolve {
        Ok(r) => r,
        Err(message) => {
            diagnostics.push(HostDiagnostic {
                source: "route",
                message,
            });
            return Err(diagnostics);
        }
    };
    spine.agent.provider = Some(resolved.active_provider.clone());
    spine.agent.model = resolved.active_model.clone();
    Ok(HostConfig {
        loaded,
        spine,
        resolved,
        ask,
        diagnostics,
    })
}

#[derive(Debug, Clone)]
pub struct ResolvedToolSettings {
    pub preset: CodingToolsPreset,
    pub include_tools: Option<Vec<String>>,
    pub exclude_tools: Vec<String>,
    pub enable_tools: Vec<String>,
    pub read_only: bool,
    pub auto_enable_codemode: bool,
}

pub fn resolve_tool_settings(
    loaded: &LoadedMizarConfig,
    opts: &HostOptions,
) -> ResolvedToolSettings {
    let mut preset = CodingToolsPreset::default();
    if let Some(raw) = loaded.settings.tools_preset.as_deref() {
        preset = match raw.trim().to_ascii_lowercase().as_str() {
            "all" => CodingToolsPreset::All,
            "minimal" | "minimal-coding" => CodingToolsPreset::MinimalCoding,
            "read-only" | "readonly" => CodingToolsPreset::ReadOnly,
            _ => preset,
        };
    }
    if let Some(cli_preset) = opts.preset {
        preset = cli_preset;
    }
    let read_only = preset == CodingToolsPreset::ReadOnly;
    let mut include_tools = loaded.settings.tools.clone();
    let mut exclude_tools = loaded.settings.exclude_tools.clone();
    let mut enable_tools = Vec::new();
    if opts
        .tools
        .first()
        .is_some_and(|name| name.starts_with(['+', '-']))
    {
        for modifier in &opts.tools {
            let name = &modifier[1..];
            if modifier.starts_with('+') {
                enable_tools.push(name.to_owned());
            } else {
                exclude_tools.push(name.to_owned());
            }
        }
    } else if !opts.tools.is_empty() {
        include_tools = Some(opts.tools.clone());
    }
    if read_only {
        let mut allowed: Vec<_> = ["read", "grep", "find"]
            .into_iter()
            .filter(|name| {
                include_tools.as_ref().is_none_or(|patterns| {
                    patterns
                        .iter()
                        .any(|p| mizar_llm::wildcard_matches(p, name))
                })
            })
            .map(String::from)
            .collect();
        allowed.extend(
            opts.only_mcp
                .iter()
                .map(|s| format!("{}__*", mizar_mcp::config::mcp_namespace(s))),
        );
        include_tools = Some(allowed);
    }
    exclude_tools.extend(opts.exclude_tools.iter().cloned());
    ResolvedToolSettings {
        preset,
        include_tools,
        exclude_tools,
        enable_tools,
        read_only,
        auto_enable_codemode: !(read_only || opts.no_codemode),
    }
}

fn apply_resources(spine: &mut AgentSpineConfig, loaded: &LoadedMizarConfig, opts: &HostOptions) {
    let resolved = resolve_tool_settings(loaded, opts);
    {
        let AgentToolsMode::Coding { coding, mcp, .. } = &mut spine.tools_mode else {
            return;
        };
        if !opts.only_mcp.is_empty() {
            mcp.only_servers = Some(opts.only_mcp.clone());
        }
        coding.preset = resolved.preset;
        mcp.auto_enable_codemode = resolved.auto_enable_codemode;
    }
    spine.include_tools = resolved.include_tools;
    spine.exclude_tools = resolved.exclude_tools;
    for name in resolved.enable_tools {
        if !spine.enable_tools.contains(&name) {
            spine.enable_tools.push(name);
        }
    }
    if resolved.read_only {
        spine.disabled_plugins.push("local-bash".into());
        if !opts.no_codemode {
            spine.disabled_plugins.push("codemode".into());
        }
        if !opts.no_mcp && opts.only_mcp.is_empty() {
            spine.disabled_plugins.push("mcp".into());
        }
    }
    if opts.no_mentions {
        spine.disabled_plugins.push("file-mentions".into());
    }
    for (id, blocked) in [
        ("mcp", opts.no_mcp),
        ("codemode", opts.no_codemode),
        ("skills", opts.no_skills),
        ("instructions", opts.no_instructions),
    ] {
        if blocked {
            spine.blocked_modules.push(id);
        }
    }
}
