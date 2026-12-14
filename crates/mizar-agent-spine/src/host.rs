//! 宿主共用的配置管线。只构造配置，不打印、不挂载插件。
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
    /// CLI 和环境显式指定的路由优先于持久化的 provider/model 对。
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
        // Bridge 继承路由和任务策略，身份、工具与存储由连接宿主决定。
        let mut spine = AgentSpineConfig::new(workspace);
        loaded.apply_jobs(&mut spine);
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
        apply_resources(&mut spine, opts);
        spine.agent.max_steps = opts.max_steps.or(spine.agent.max_steps);
        spine.agent.max_tokens = opts.max_tokens.or(spine.agent.max_tokens);
        spine.agent.reasoning_effort = opts.llm.reasoning_effort.or(spine.agent.reasoning_effort);
        spine
    };
    #[cfg(feature = "session-title")]
    if !matches!(profile, HostProfile::InteractiveTui | HostProfile::Acp) {
        spine.session_title = None;
    }
    let ask = profile != HostProfile::Bridge
        && opts.approve.unwrap_or_else(|| {
            loaded
                .settings
                .ui
                .as_ref()
                .and_then(|ui| ui.approval_mode.as_deref())
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("ask"))
        });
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

fn apply_resources(spine: &mut AgentSpineConfig, opts: &HostOptions) {
    let AgentToolsMode::Coding { coding, mcp, .. } = &mut spine.tools_mode else {
        return;
    };
    if let Some(preset) = opts.preset {
        coding.preset = preset;
    }
    let read_only = coding.preset == CodingToolsPreset::ReadOnly;
    if !opts.only_mcp.is_empty() {
        mcp.only_servers = Some(opts.only_mcp.clone());
    }
    if opts
        .tools
        .first()
        .is_some_and(|name| name.starts_with(['+', '-']))
    {
        for modifier in &opts.tools {
            let name = &modifier[1..];
            if modifier.starts_with('+') {
                spine.enable_tools.push(name.to_owned());
            } else {
                spine.exclude_tools.push(name.to_owned());
            }
        }
    } else if !opts.tools.is_empty() {
        spine.include_tools = Some(opts.tools.clone());
    }
    if read_only {
        let mut allowed: Vec<_> = ["read", "grep", "find", "handoff"]
            .into_iter()
            .filter(|name| {
                spine.include_tools.as_ref().is_none_or(|patterns| {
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
        spine.include_tools = Some(allowed);
        spine.disabled_plugins.push("local-bash".into());
    }
    spine
        .exclude_tools
        .extend(opts.exclude_tools.iter().cloned());
    if opts.no_mentions {
        spine.disabled_plugins.push("file-mentions".into());
    }
    mcp.auto_enable_codemode &= !(read_only || opts.no_codemode);
    for (id, blocked) in [
        (
            "mcp",
            opts.no_mcp || (read_only && opts.only_mcp.is_empty()),
        ),
        ("codemode", read_only || opts.no_codemode),
        ("skills", opts.no_skills),
        ("instructions", opts.no_instructions),
    ] {
        if blocked {
            spine.blocked_modules.push(id);
        }
    }
}
