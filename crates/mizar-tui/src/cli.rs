//! 唯一的命令树；只有终端宿主需要知道 clap。
use clap::{Args, Parser, Subcommand};
use mizar_acp::{AcpApprovalMode, AcpCliConfig};
use mizar_agent_spine::{CliLlmOverride, host::HostOptions, resolve_default_sessions_dir};
use mizar_bridge::{BridgeCliConfig, BridgeToolsMode};
use mizar_llm::ReasoningEffort;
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
    /// Open the interactive session picker
    #[arg(short='r',long, conflicts_with_all=["session","latest","prompt","prompt_file","isolated","no_persist"])]
    pub resume: bool,
    /// Theme: auto, mist-dark, mist-light, sakura-dark, system, ansi16
    #[arg(long, value_parser=theme, conflicts_with_all=["prompt","prompt_file"])]
    pub theme: Option<ThemePreset>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Run one headless task (stdin is read when piped)
    #[command(visible_alias = "e")]
    Exec(Box<ExecArgs>),
    /// Long-lived NDJSON JSON-RPC 2.0 bridge over stdio
    Bridge(BridgeArgs),
    /// Agent Client Protocol v2 (ACP v2) server over stdio
    Acp(AcpArgs),
    /// Check or install a release
    Update {
        /// Install a specific release (e.g. v1.2.3)
        #[arg(short='v', long, value_parser=release_version)]
        version: Option<String>,
        /// Reinstall even if already current
        #[arg(short = 'f', long)]
        force: bool,
        /// Check only; do not install
        #[arg(long)]
        check: bool,
    },
    /// Install or locate rg and fd (both by default)
    InstallTools {
        #[arg(long)]
        force: bool,
        #[arg(value_parser=["rg", "fd"])]
        names: Vec<String>,
    },
}

#[derive(Args, Default)]
pub struct Prompt {
    /// Run a headless task with this prompt
    #[arg(short, long, conflicts_with = "prompt_file")]
    pub prompt: Option<String>,
    /// Run a headless task with a UTF-8 prompt file
    #[arg(long)]
    pub prompt_file: Option<PathBuf>,
}

#[derive(Args, Default)]
pub struct CommonAgentArgs {
    /// Existing workspace (default: WORKSPACE or cwd)
    #[arg(short = 'C', long)]
    workspace: Option<PathBuf>,
    /// Select a configured or built-in provider
    #[arg(long,value_parser=nonempty)]
    provider: Option<String>,
    /// Select the model ID
    #[arg(long,value_parser=nonempty)]
    model: Option<String>,
    #[arg(long,value_parser=["completions","responses","messages","openai-completions","openai-responses","anthropic-messages","anthropic"])]
    protocol: Option<String>,
    /// Override the provider endpoint
    #[arg(long,value_parser=nonempty)]
    base_url: Option<String>,
    /// off, minimal, low, medium, high, xhigh or max
    #[arg(long,value_parser=effort)]
    reasoning_effort: Option<ReasoningEffort>,
    /// Per-turn model request budget, including handoff
    #[arg(long)]
    max_steps: Option<NonZeroUsize>,
    /// Maximum output tokens per request
    #[arg(long)]
    max_tokens: Option<NonZeroU32>,
    /// Override context window size in tokens
    #[arg(long)]
    context_window: Option<NonZeroU64>,
    /// Skip personal configuration and disable persistence
    #[arg(long)]
    isolated: bool,
    /// Use the offline model
    #[cfg(feature = "mock")]
    #[arg(long)]
    mock: bool,
    /// Start with read, bash, edit and write
    #[arg(long, conflicts_with = "read_only")]
    minimal: bool,
    /// Only read, grep and find. No codemode; MCP requires --only-mcp
    #[arg(long)]
    read_only: bool,
    /// Absolute allowlist (supports *) or relative +name,-name changes, never mixed
    #[arg(short='t',long,value_delimiter=',',allow_hyphen_values=true,value_parser=nonempty)]
    tools: Vec<String>,
    /// Tool denylist (-xt, repeatable, comma-separated, supports *)
    #[arg(long,value_delimiter=',',value_parser=nonempty)]
    exclude_tools: Vec<String>,
    /// Do not connect to MCP servers
    #[arg(long, conflicts_with = "only_mcp")]
    no_mcp: bool,
    /// Connect only these MCP servers
    #[arg(long,value_delimiter=',',value_parser=nonempty)]
    only_mcp: Vec<String>,
    /// Disable JavaScript tool orchestration
    #[arg(long)]
    no_codemode: bool,
    /// Disable skill discovery and invocation
    #[arg(long)]
    no_skills: bool,
    /// Disable @path expansion
    #[arg(long)]
    no_mentions: bool,
    /// Skip AGENTS.md and CLAUDE.md discovery
    #[arg(long)]
    no_instructions: bool,
    /// Keep sessions in memory only
    #[arg(long)]
    no_persist: bool,
    /// Require approval for risky tools (denied in exec)
    #[arg(long, conflicts_with = "no_approve")]
    approve: bool,
    /// Disable approval for this invocation only
    #[arg(long)]
    no_approve: bool,
    /// Resume the latest session in this workspace
    #[arg(short='c',long="continue",conflicts_with_all=["session","no_persist","isolated"])]
    latest: bool,
    /// Resume an exact session ID
    #[arg(short='s',long,value_name="ID",value_parser=nonempty,conflicts_with_all=["no_persist","isolated"])]
    session: Option<String>,
}

#[derive(Args, Default)]
pub struct ExecArgs {
    #[command(flatten)]
    pub agent: CommonAgentArgs,
    #[command(flatten)]
    pub input: Prompt,
    /// Use - to force reading stdin
    #[arg(value_name="PROMPT",conflicts_with_all=["prompt","prompt_file"])]
    positional: Option<String>,
    /// Final text, one JSON object, or streamed NDJSON
    #[arg(long, value_enum, default_value = "text")]
    output_format: ExecOutputFormat,
    /// Stream NDJSON events, ending with result
    #[arg(long, visible_alias = "json", conflicts_with = "output_format")]
    ndjson: bool,
    /// Write the final answer to a file
    #[arg(short = 'o', long)]
    output_file: Option<PathBuf>,
    /// Total timeout including stdin, in seconds
    #[arg(long)]
    timeout: Option<NonZeroU64>,
    /// Export trajectory JSON (overrides MIZAR_TRACE_OUT)
    #[arg(long)]
    trace_out: Option<PathBuf>,
    /// Replace the identity (text or UTF-8 file path)
    #[arg(long)]
    system_prompt: Option<String>,
    /// Append system instructions (text or UTF-8 file path)
    #[arg(long)]
    append_system_prompt: Option<String>,
    /// Suppress progress
    #[arg(short, long, conflicts_with = "verbose")]
    quiet: bool,
    /// Show detailed progress on stderr
    #[arg(short, long)]
    verbose: bool,
}

#[derive(Args)]
pub struct BridgeArgs {
    /// Existing workspace (default: WORKSPACE or cwd)
    #[arg(short = 'C', long)]
    workspace: Option<PathBuf>,
    /// JSONL directory, or none/off/memory
    #[arg(long)]
    sessions_dir: Option<String>,
    /// Skip personal configuration and keep sessions in memory
    #[arg(long)]
    isolated: bool,
    /// Use the offline model
    #[cfg(feature = "mock")]
    #[arg(long)]
    mock: bool,
    /// Built-in tool suite: none or coding
    #[arg(long,value_parser=BridgeToolsMode::parse,default_value="none")]
    tools_mode: BridgeToolsMode,
    /// Override system identity
    #[arg(long, overrides_with = "identity_file", allow_hyphen_values = true)]
    identity: Option<String>,
    /// Read system identity from a UTF-8 file
    #[arg(long, overrides_with = "identity")]
    identity_file: Option<PathBuf>,
    /// Additional system personality
    #[arg(long, allow_hyphen_values = true)]
    personality: Option<String>,
    /// Print bridge protocol version and exit
    #[arg(long)]
    pub protocol_version: bool,
    /// Print binary version and exit
    #[arg(short = 'V', long)]
    pub version: bool,
}

#[derive(Args)]
pub struct AcpArgs {
    /// Existing workspace (default: WORKSPACE or cwd)
    #[arg(short = 'C', long)]
    workspace: Option<PathBuf>,
    /// JSONL directory, or none/off/memory
    #[arg(long)]
    sessions_dir: Option<String>,
    /// Skip personal configuration and keep sessions in memory
    #[arg(long)]
    isolated: bool,
    /// Use the offline model
    #[cfg(feature = "mock")]
    #[arg(long)]
    mock: bool,
    /// Built-in coding tools preset: minimal, all, read-only
    #[arg(long, value_parser = preset_parser)]
    tools_preset: Option<CodingToolsPreset>,
    /// Default tool approval mode: auto, ask, read_only
    #[arg(long, value_parser = AcpApprovalMode::parse)]
    approval_mode: Option<AcpApprovalMode>,
    /// Print ACP protocol version and exit
    #[arg(long)]
    pub protocol_version: bool,
    /// Print binary version and exit
    #[arg(short = 'V', long)]
    pub version: bool,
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
fn workspace(path: Option<PathBuf>) -> Result<PathBuf, String> {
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
    pub fn launch(self) -> Result<Launch, String> {
        let workspace = workspace(self.workspace)?;
        let mut flags = vec!["-C".into(), workspace.display().to_string()];
        #[cfg(feature = "mock")]
        let mock = self.mock;
        #[cfg(not(feature = "mock"))]
        let mock = false;
        for (on, flag) in [
            (self.read_only, "--read-only"),
            (self.minimal, "--minimal"),
            (self.no_mcp, "--no-mcp"),
            (self.no_codemode, "--no-codemode"),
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
            no_codemode: self.no_codemode,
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
    // clap 的 short 只能是单字符；只规范化这个复合拼写，不消费值。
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
        // clap 可能在读到输出选项之前失败；仅探测诊断编码，不恢复解析。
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
