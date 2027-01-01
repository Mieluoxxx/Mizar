use clap::{ArgGroup, Args, Parser, Subcommand};
use mizar_acp::{AcpApprovalMode, AcpCliConfig};
use mizar_agent_spine::{CliLlmOverride, host::HostOptions, resolve_default_sessions_dir};
use mizar_bridge::{BridgeCliConfig, BridgeToolsMode};
use mizar_llm::ReasoningEffort;
use mizar_mcp::config::{
    McpExposure, McpProtocol, edit::validate_env_pair, edit::validate_header_pair,
};
use mizar_tools_coding::CodingToolsPreset;
use mizar_tui::{
    ResumeTarget, ThemePreset,
    exec::{ExecConfig, ExecOutputFormat},
    update::{SemVer, current_version},
};
use std::ffi::OsString;
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name="mizar", version=current_version(), args_conflicts_with_subcommands=true,
    about="Terminal-native AI coding workbench. Use exec or -p outside a terminal.")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
    #[command(flatten)]
    pub agent: CommonAgentArgs,
    #[command(flatten)]
    pub input: Prompt,
    #[arg(short='r',long, conflicts_with_all=["session","latest","prompt","prompt_file","isolated","no_persist"])]
    pub resume: bool,
    #[arg(long, value_parser=theme, conflicts_with_all=["prompt","prompt_file"])]
    pub theme: Option<ThemePreset>,
}

#[derive(Subcommand)]
pub enum Command {
    #[command(visible_alias = "e")]
    Exec(Box<ExecArgs>),
    Bridge(BridgeArgs),
    Acp(AcpArgs),
    Mcp(McpArgs),
    Update {
        #[arg(short='v', long, value_parser=release_version)]
        version: Option<String>,
        #[arg(short = 'f', long)]
        force: bool,
        #[arg(long)]
        check: bool,
    },
    InstallTools {
        #[arg(long)]
        force: bool,
        #[arg(value_parser=["rg", "fd"])]
        names: Vec<String>,
    },
    Trust {
        #[arg(value_enum, default_value = "status")]
        action: TrustAction,
        #[arg(short = 'C', long)]
        workspace: Option<PathBuf>,
    },
    Plugins {
        #[arg(short = 'C', long)]
        workspace: Option<PathBuf>,
    },
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustAction {
    Status,
    Approve,
    Revoke,
}

#[derive(Args, Default)]
pub struct Prompt {
    #[arg(short, long, conflicts_with = "prompt_file")]
    pub prompt: Option<String>,
    #[arg(long)]
    pub prompt_file: Option<PathBuf>,
}

#[derive(Args, Default)]
pub struct CommonAgentArgs {
    #[arg(short = 'C', long)]
    workspace: Option<PathBuf>,
    #[arg(long,value_parser=nonempty)]
    provider: Option<String>,
    #[arg(long,value_parser=nonempty)]
    model: Option<String>,
    #[arg(long,value_parser=["completions","responses","messages","openai-completions","openai-responses","anthropic-messages","anthropic"])]
    protocol: Option<String>,
    #[arg(long,value_parser=nonempty)]
    base_url: Option<String>,
    #[arg(long,value_parser=effort)]
    reasoning_effort: Option<ReasoningEffort>,
    #[arg(long)]
    max_steps: Option<NonZeroUsize>,
    #[arg(long)]
    max_tokens: Option<NonZeroU32>,
    #[arg(long)]
    context_window: Option<NonZeroU64>,
    #[arg(long)]
    isolated: bool,
    #[cfg(feature = "mock")]
    #[arg(long)]
    mock: bool,
    #[arg(long, conflicts_with = "read_only")]
    minimal: bool,
    #[arg(long)]
    read_only: bool,
    #[arg(short='t',long,value_delimiter=',',allow_hyphen_values=true,value_parser=nonempty)]
    tools: Vec<String>,
    #[arg(long,value_delimiter=',',value_parser=nonempty)]
    exclude_tools: Vec<String>,
    #[arg(long, hide = true)]
    no_codemode: bool,
    #[arg(long, conflicts_with = "only_mcp")]
    no_mcp: bool,
    #[arg(long,value_delimiter=',',value_parser=nonempty)]
    only_mcp: Vec<String>,
    #[arg(long)]
    no_skills: bool,
    #[arg(long)]
    no_mentions: bool,
    #[arg(long)]
    no_instructions: bool,
    #[arg(long)]
    no_persist: bool,
    #[arg(long, conflicts_with = "no_approve")]
    approve: bool,
    #[arg(long)]
    no_approve: bool,
    #[arg(short='c',long="continue",conflicts_with_all=["session","no_persist","isolated"])]
    latest: bool,
    #[arg(short='s',long,value_name="ID",value_parser=nonempty,conflicts_with_all=["no_persist","isolated"])]
    session: Option<String>,
}

#[derive(Args, Default)]
pub struct ExecArgs {
    #[command(flatten)]
    pub agent: CommonAgentArgs,
    #[command(flatten)]
    pub input: Prompt,
    #[arg(value_name="PROMPT",conflicts_with_all=["prompt","prompt_file"])]
    positional: Option<String>,
    #[arg(long, value_enum, default_value = "text")]
    output_format: ExecOutputFormat,
    #[arg(long, visible_alias = "json", conflicts_with = "output_format")]
    ndjson: bool,
    #[arg(short = 'o', long)]
    output_file: Option<PathBuf>,
    #[arg(long)]
    timeout: Option<NonZeroU64>,
    #[arg(long)]
    trace_out: Option<PathBuf>,
    #[arg(long)]
    system_prompt: Option<String>,
    #[arg(long)]
    append_system_prompt: Option<String>,
    #[arg(short, long, conflicts_with = "verbose")]
    quiet: bool,
    #[arg(short, long)]
    verbose: bool,
}

#[derive(Args)]
pub struct BridgeArgs {
    #[arg(short = 'C', long)]
    workspace: Option<PathBuf>,
    #[arg(long)]
    sessions_dir: Option<String>,
    #[arg(long)]
    isolated: bool,
    /// Skip automatic discovery of global and project instruction files.
    #[arg(long)]
    no_instructions: bool,
    #[cfg(feature = "mock")]
    #[arg(long)]
    mock: bool,
    #[arg(long,value_parser=BridgeToolsMode::parse,default_value="none")]
    tools_mode: BridgeToolsMode,
    #[arg(long, overrides_with = "identity_file", allow_hyphen_values = true)]
    identity: Option<String>,
    #[arg(long, overrides_with = "identity")]
    identity_file: Option<PathBuf>,
    #[arg(long, allow_hyphen_values = true)]
    personality: Option<String>,
    #[arg(long)]
    pub protocol_version: bool,
    #[arg(short = 'V', long)]
    pub version: bool,
}

#[derive(Args)]
pub struct AcpArgs {
    #[arg(short = 'C', long)]
    workspace: Option<PathBuf>,
    #[arg(long)]
    sessions_dir: Option<String>,
    #[arg(long)]
    isolated: bool,
    #[cfg(feature = "mock")]
    #[arg(long)]
    mock: bool,
    #[arg(long, value_parser = preset_parser)]
    tools_preset: Option<CodingToolsPreset>,
    #[arg(long, value_parser = AcpApprovalMode::parse)]
    approval_mode: Option<AcpApprovalMode>,
    #[arg(long)]
    pub protocol_version: bool,
    #[arg(short = 'V', long)]
    pub version: bool,
}

#[derive(Args)]
pub struct McpArgs {
    #[command(subcommand)]
    pub action: McpCommand,
}

#[derive(Subcommand)]
pub enum McpCommand {
    #[command(about = "Add or update an MCP server configuration")]
    Add(Box<McpAddArgs>),
    #[command(about = "Remove an MCP server from the selected scope")]
    Remove(McpTargetArgs),
    #[command(about = "List configured MCP servers (optionally probe connectivity)")]
    List(McpListArgs),
    #[command(about = "Enable an MCP server in the selected scope")]
    Enable(McpTargetArgs),
    #[command(about = "Disable an MCP server in the selected scope")]
    Disable(McpTargetArgs),
}

#[derive(Args)]
#[command(group(
    ArgGroup::new("transport")
        .required(true)
        .args(["url", "command"])
))]
pub struct McpAddArgs {
    #[arg(value_parser = nonempty)]
    pub name: String,
    #[arg(
        short = 'l',
        long,
        help = "Write to project .mizar/mcp.json instead of global config"
    )]
    pub local: bool,
    #[arg(short = 'C', long)]
    pub workspace: Option<PathBuf>,
    #[arg(
        short = 'f',
        long,
        help = "Overwrite an existing server with the same name"
    )]
    pub force: bool,
    #[arg(long, value_parser = nonempty)]
    pub url: Option<String>,
    #[arg(
        long = "header",
        value_name = "HEADER",
        requires = "url",
        conflicts_with = "command",
        value_parser = parse_header_kv,
        help = "HTTP header as 'Key: Value' or 'KEY=VALUE' (repeatable)"
    )]
    pub headers: Vec<(String, String)>,
    #[arg(
        long = "bearer-token-env-var",
        value_name = "ENV_VAR",
        requires = "url",
        conflicts_with = "command",
        value_parser = parse_env_var_name,
        help = "Set Authorization: Bearer ${ENV_VAR} header"
    )]
    pub bearer_token_env_var: Option<String>,
    #[arg(
        long = "env",
        value_name = "KEY=VALUE",
        conflicts_with = "url",
        value_parser = parse_env_kv,
        help = "Environment variable for stdio server (repeatable)"
    )]
    pub env: Vec<(String, String)>,
    #[arg(long, conflicts_with = "url")]
    pub cwd: Option<PathBuf>,
    #[arg(long, value_parser = mcp_exposure_parser)]
    pub exposure: Option<McpExposure>,
    #[arg(long)]
    pub description: Option<String>,
    #[arg(long)]
    pub timeout_ms: Option<NonZeroU64>,
    #[arg(long, value_parser = mcp_protocol_parser)]
    pub protocol: Option<McpProtocol>,
    #[arg(last = true, value_name = "COMMAND")]
    pub command: Vec<String>,
}

#[derive(Args)]
pub struct McpTargetArgs {
    #[arg(value_parser = nonempty)]
    pub name: String,
    #[arg(
        short = 'l',
        long,
        help = "Target project .mizar/mcp.json instead of global config"
    )]
    pub local: bool,
    #[arg(short = 'C', long)]
    pub workspace: Option<PathBuf>,
}

#[derive(Args)]
pub struct McpListArgs {
    #[arg(short = 'C', long)]
    pub workspace: Option<PathBuf>,
    #[arg(long)]
    pub json: bool,
    #[arg(
        long,
        help = "Connect to enabled servers to verify handshake and tool count"
    )]
    pub probe: bool,
    #[arg(long, requires = "probe")]
    pub timeout_ms: Option<NonZeroU64>,
}

fn mcp_exposure_parser(raw: &str) -> Result<McpExposure, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "codemode" => Ok(McpExposure::Codemode),
        "deferred" => Ok(McpExposure::Deferred),
        "direct" => Ok(McpExposure::Direct),
        "hidden" => Ok(McpExposure::Hidden),
        other => Err(format!(
            "invalid --exposure \"{other}\": expected codemode, deferred, direct, or hidden"
        )),
    }
}

fn mcp_protocol_parser(raw: &str) -> Result<McpProtocol, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(McpProtocol::Auto),
        "2026-07-28" | "stateless" => Ok(McpProtocol::Stateless),
        other => Err(format!(
            "invalid --protocol \"{other}\": expected auto or 2026-07-28"
        )),
    }
}

fn parse_header_kv(raw: &str) -> Result<(String, String), String> {
    // Split on whichever delimiter appears first so values like `Bearer abc=` or URLs with `:` stay intact.
    let colon = raw.find(':');
    let eq = raw.find('=');
    let idx = match (colon, eq) {
        (Some(c), Some(e)) => c.min(e),
        (Some(c), None) => c,
        (None, Some(e)) => e,
        (None, None) => return Err("expected header in 'Key: Value' or 'KEY=VALUE' form".into()),
    };
    let key = raw[..idx].trim();
    let value = raw[idx + 1..].trim();
    validate_header_pair(key, value)?;
    Ok((key.to_string(), value.to_string()))
}

fn parse_env_kv(raw: &str) -> Result<(String, String), String> {
    let Some((key, value)) = raw.split_once('=') else {
        return Err("expected environment variable in 'KEY=VALUE' form".into());
    };
    validate_env_pair(key, value)?;
    Ok((key.to_string(), value.to_string()))
}

fn parse_env_var_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err("environment variable name must be non-empty".into());
    };
    if !(first.is_ascii_alphabetic() || first == '_')
        || !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return Err(format!(
            "invalid environment variable name `{name}`: expected [A-Za-z_][A-Za-z0-9_]*"
        ));
    }
    Ok(name.to_string())
}

fn preset_parser(raw: &str) -> Result<CodingToolsPreset, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "minimal" | "minimal-coding" => Ok(CodingToolsPreset::MinimalCoding),
        "all" => Ok(CodingToolsPreset::All),
        "read-only" | "readonly" | "read_only" => Ok(CodingToolsPreset::ReadOnly),
        other => Err(format!(
            "invalid --tools-preset \"{other}\": expected minimal, all, or read-only"
        )),
    }
}

fn release_version(s: &str) -> Result<String, String> {
    SemVer::parse(s)
        .map(|_| s.to_owned())
        .ok_or_else(|| "expected a release version like v1.2.3".into())
}

fn nonempty(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        Err("expected a non-empty value".into())
    } else {
        Ok(raw.into())
    }
}
fn theme(s: &str) -> Result<ThemePreset, String> {
    ThemePreset::parse(s)
        .ok_or_else(|| "expected auto, mist-dark, mist-light, sakura-dark, system or ansi16".into())
}
fn effort(s: &str) -> Result<ReasoningEffort, String> {
    serde_json::from_value(s.to_lowercase().into()).map_err(|e| e.to_string())
}
pub(crate) fn workspace(path: Option<PathBuf>) -> Result<PathBuf, String> {
    let path = path
        .or_else(|| {
            std::env::var_os("WORKSPACE")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| PathBuf::from("."));
    if !path.is_dir() {
        return Err(format!("workspace is not a directory: {}", path.display()));
    }
    path.canonicalize()
        .map_err(|e| format!("{}: {e}", path.display()))
}

pub struct Launch {
    pub workspace: PathBuf,
    pub host: HostOptions,
    pub resume: Option<ResumeTarget>,
    pub flags: Vec<String>,
}
impl CommonAgentArgs {
    pub fn launch(mut self) -> Result<Launch, String> {
        let workspace = workspace(self.workspace)?;
        if self.no_codemode {
            eprintln!(
                "[config] --no-codemode 已弃用，模块仍常驻，已隐藏工具。请改用 --exclude-tools codemode"
            );
            self.exclude_tools.push("codemode".to_owned());
        }
        let mut flags = vec!["-C".into(), workspace.display().to_string()];
        #[cfg(feature = "mock")]
        let mock = self.mock;
        #[cfg(not(feature = "mock"))]
        let mock = false;
        for (on, flag) in [
            (self.read_only, "--read-only"),
            (self.minimal, "--minimal"),
            (self.no_mcp, "--no-mcp"),
            (self.no_skills, "--no-skills"),
            (self.no_mentions, "--no-mentions"),
            (self.no_instructions, "--no-instructions"),
            (self.approve, "--approve"),
            (self.no_approve, "--no-approve"),
            (mock, "--mock"),
            (self.isolated, "--isolated"),
            (self.no_persist, "--no-persist"),
        ] {
            if on {
                flags.push(flag.into());
            }
        }
        for (flag, names) in [
            ("-t", &self.tools),
            ("-xt", &self.exclude_tools),
            ("--only-mcp", &self.only_mcp),
        ] {
            if !names.is_empty() {
                flags.extend([flag.into(), names.join(",")]);
            }
        }
        let resume = self
            .session
            .map(ResumeTarget::Id)
            .or_else(|| self.latest.then_some(ResumeTarget::LatestInWorkspace));
        let host = HostOptions {
            llm: CliLlmOverride {
                provider: self.provider,
                model: self.model,
                protocol: self.protocol,
                base_url: self.base_url,
                reasoning_effort: self.reasoning_effort,
                context_window: self.context_window.map(Into::into),
            },
            mock,
            isolated: self.isolated,
            no_persist: self.no_persist,
            max_steps: self.max_steps.map(Into::into),
            max_tokens: self.max_tokens.map(Into::into),
            preset: if self.read_only {
                Some(CodingToolsPreset::ReadOnly)
            } else {
                self.minimal.then_some(CodingToolsPreset::MinimalCoding)
            },
            tools: self.tools,
            exclude_tools: self.exclude_tools,
            only_mcp: self.only_mcp,
            no_mcp: self.no_mcp,
            no_mentions: self.no_mentions,
            no_skills: self.no_skills,
            no_instructions: self.no_instructions,
            approve: self
                .approve
                .then_some(true)
                .or(self.no_approve.then_some(false)),
        };
        Ok(Launch {
            workspace,
            host,
            resume,
            flags,
        })
    }
}
impl ExecArgs {
    pub fn shortcut(agent: CommonAgentArgs, input: Prompt) -> Self {
        Self {
            agent,
            input,
            ..Default::default()
        }
    }
    pub fn format(&self) -> ExecOutputFormat {
        if self.ndjson {
            ExecOutputFormat::Ndjson
        } else {
            self.output_format
        }
    }
    pub fn config(self) -> Result<ExecConfig, String> {
        let output_format = self.format();
        let Launch {
            workspace,
            host,
            resume,
            flags,
        } = self.agent.launch()?;
        Ok(ExecConfig {
            workspace,
            host,
            resume_session: resume,
            resume_flags: flags,
            output_format,
            prompt: self.input.prompt.or(self.positional),
            prompt_file: self.input.prompt_file,
            timeout_secs: self.timeout.map(Into::into),
            trace_out: self.trace_out.or_else(|| {
                std::env::var_os("MIZAR_TRACE_OUT")
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
            }),
            output_file: self.output_file,
            quiet: self.quiet,
            verbose: self.verbose,
            system_prompt: self.system_prompt,
            append_system_prompt: self.append_system_prompt,
        })
    }
}
impl BridgeArgs {
    pub fn config(self) -> Result<BridgeCliConfig, String> {
        let workspace = workspace(self.workspace)?;
        let sessions_dir = match self.sessions_dir {
            _ if self.isolated => None,
            Some(s)
                if matches!(
                    s.trim().to_ascii_lowercase().as_str(),
                    "none" | "off" | "memory"
                ) =>
            {
                None
            }
            Some(s) => Some(s.into()),
            None => resolve_default_sessions_dir(),
        };
        let identity = match self.identity_file {
            Some(p) => {
                Some(std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?)
            }
            None => self.identity,
        };
        Ok(BridgeCliConfig {
            workspace,
            sessions_dir,
            no_instructions: self.no_instructions,
            isolated: self.isolated,
            #[cfg(feature = "mock")]
            mock: self.mock,
            #[cfg(not(feature = "mock"))]
            mock: false,
            tools_mode: self.tools_mode,
            identity,
            personality: self.personality,
        })
    }
}

impl AcpArgs {
    pub fn config(self) -> Result<AcpCliConfig, String> {
        let workspace = workspace(self.workspace)?;
        let sessions_dir = match self.sessions_dir {
            _ if self.isolated => None,
            Some(s)
                if matches!(
                    s.trim().to_ascii_lowercase().as_str(),
                    "none" | "off" | "memory"
                ) =>
            {
                None
            }
            Some(s) => Some(s.into()),
            None => resolve_default_sessions_dir(),
        };
        Ok(AcpCliConfig {
            workspace,
            sessions_dir,
            isolated: self.isolated,
            #[cfg(feature = "mock")]
            mock: self.mock,
            #[cfg(not(feature = "mock"))]
            mock: false,
            preset: self.tools_preset,
            approval_mode: self.approval_mode,
        })
    }
}

pub fn parse() -> Result<Cli, i32> {
    let mut args: Vec<OsString> = std::env::args_os().collect();
    for arg in args.iter_mut().skip(1).take_while(|a| *a != "--") {
        if *arg == "-xt" {
            *arg = "--exclude-tools".into();
        } else if let Some(v) = arg.to_str().and_then(|s| s.strip_prefix("-xt=")) {
            *arg = format!("--exclude-tools={v}").into();
        }
    }
    Cli::try_parse_from(&args).and_then(|cli| {
        let agent = match &cli.command { Some(Command::Exec(exec)) => &exec.agent, _ => &cli.agent };
        let relative = |s: &String| s.starts_with(['+', '-']);
        if agent.tools.iter().any(relative) && agent.tools.iter().any(|s| !relative(s) || s.len() == 1 || s[1..].starts_with(['+', '-']) || s.contains('*')) {
            return Err(clap::Error::raw(clap::error::ErrorKind::ArgumentConflict, "--tools: use either an absolute allowlist or +name/-name modifiers, without mixing or relative wildcards\n"));
        }
        Ok(cli)
    }).map_err(|e| {
        if !e.use_stderr() {
            return if e.print().is_ok() { 0 } else { 141 };
        }
        let opts: Vec<_> = args
            .iter()
            .take_while(|s| *s != "--")
            .map(|s| s.to_str().unwrap_or_default())
            .collect();
        if matches!(opts.get(1), Some(&"exec" | &"e")) {
            let requested = |f: &str| {
                opts.windows(2).any(|w| w == ["--output-format", f])
                    || opts.contains(&format!("--output-format={f}").as_str())
            };
            let format = if requested("json") {
                ExecOutputFormat::Json
            } else if requested("ndjson") || opts.contains(&"--json") || opts.contains(&"--ndjson")
            {
                ExecOutputFormat::Ndjson
            } else {
                ExecOutputFormat::Text
            };
            return mizar_tui::exec::report_exec_input_error(format, &e.to_string());
        }
        let _ = e.print();
        2
    })
}
