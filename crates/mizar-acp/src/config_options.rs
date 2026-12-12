//! ACP v2 会话配置选项（`mode` / `model` / `thought_level`）。

use agent_client_protocol::v2::schema;
use agent_client_protocol::{Error, Result};
use mizar_llm_router::LlmRouter;
use mizar_llm_types::ReasoningEffort;

fn effort_key(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::Off => "off",
        ReasoningEffort::Minimal => "minimal",
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::XHigh => "xhigh",
        ReasoningEffort::Max => "max",
    }
}

fn parse_effort(raw: &str) -> Option<ReasoningEffort> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" => Some(ReasoningEffort::Off),
        "minimal" => Some(ReasoningEffort::Minimal),
        "low" => Some(ReasoningEffort::Low),
        "medium" => Some(ReasoningEffort::Medium),
        "high" => Some(ReasoningEffort::High),
        "xhigh" => Some(ReasoningEffort::XHigh),
        "max" => Some(ReasoningEffort::Max),
        _ => None,
    }
}

pub const CONFIG_ID_MODE: &str = "mode";
pub const CONFIG_ID_MODEL: &str = "model";
pub const CONFIG_ID_THOUGHT_LEVEL: &str = "thought_level";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AcpApprovalMode {
    #[default]
    Auto,
    Ask,
    ReadOnly,
}

impl AcpApprovalMode {
    pub fn parse(raw: &str) -> std::result::Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "ask" => Ok(Self::Ask),
            "read_only" | "read-only" | "readonly" => Ok(Self::ReadOnly),
            other => Err(format!(
                "invalid approval mode \"{other}\": expected auto, ask, or read_only"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ask => "ask",
            Self::ReadOnly => "read_only",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionRuntimeOptions {
    pub mode: AcpApprovalMode,
    pub provider: String,
    pub model: String,
    pub reasoning_effort: ReasoningEffort,
}

impl SessionRuntimeOptions {
    pub fn model_value_id(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

pub fn build_config_options(
    router: Option<&LlmRouter>,
    opts: &SessionRuntimeOptions,
) -> Vec<schema::SessionConfigOption> {
    let mut out = Vec::new();

    // 1. mode
    let mode_options = schema::SessionConfigSelectOptions::Ungrouped(vec![
        schema::SessionConfigSelectOption::new("auto", "Auto")
            .description("Execute tools automatically without prompting"),
        schema::SessionConfigSelectOption::new("ask", "Ask")
            .description("Ask permission before running commands or modifying files"),
        schema::SessionConfigSelectOption::new("read_only", "Read-only")
            .description("Allow only read-only inspection and search tools"),
    ]);
    out.push(
        schema::SessionConfigOption::select(
            CONFIG_ID_MODE,
            "Approval Mode",
            opts.mode.as_str(),
            mode_options,
        )
        .category(schema::SessionConfigOptionCategory::Mode)
        .description("Controls tool approval and write permissions"),
    );

    // 2. model（从 LlmRouter 目录按 provider 分组）
    if let Some(router) = router {
        let cfg = router.config();
        let mut groups = Vec::new();
        let mut current_in_catalog = false;
        let current_val = opts.model_value_id();

        for (provider_id, route) in &cfg.providers {
            let models = route.resolved_models();
            let mut select_opts = Vec::new();
            for model in models {
                let value_id = format!("{provider_id}/{}", model.id);
                if value_id == current_val {
                    current_in_catalog = true;
                }
                select_opts.push(schema::SessionConfigSelectOption::new(
                    value_id,
                    model.effective_name().to_owned(),
                ));
            }
            if !select_opts.is_empty() {
                groups.push(schema::SessionConfigSelectGroup::new(
                    provider_id.clone(),
                    provider_id.clone(),
                    select_opts,
                ));
            }
        }
        if !current_in_catalog && !opts.provider.is_empty() && !opts.model.is_empty() {
            groups.push(schema::SessionConfigSelectGroup::new(
                opts.provider.clone(),
                opts.provider.clone(),
                vec![schema::SessionConfigSelectOption::new(
                    current_val.clone(),
                    opts.model.clone(),
                )],
            ));
        }
        if !groups.is_empty() {
            out.push(
                schema::SessionConfigOption::select(
                    CONFIG_ID_MODEL,
                    "Model",
                    current_val,
                    schema::SessionConfigSelectOptions::Grouped(groups),
                )
                .category(schema::SessionConfigOptionCategory::Model)
                .description("Active LLM provider and model for this session"),
            );
        }
    }

    // 3. thought_level（按 ACP v2 规范从低到高排序）
    let efforts = [
        (ReasoningEffort::Off, "Off"),
        (ReasoningEffort::Minimal, "Minimal"),
        (ReasoningEffort::Low, "Low"),
        (ReasoningEffort::Medium, "Medium"),
        (ReasoningEffort::High, "High"),
        (ReasoningEffort::XHigh, "Extra High"),
        (ReasoningEffort::Max, "Max"),
    ];
    let effort_options = schema::SessionConfigSelectOptions::Ungrouped(
        efforts
            .into_iter()
            .map(|(effort, label)| {
                schema::SessionConfigSelectOption::new(effort_key(effort), label)
            })
            .collect(),
    );
    out.push(
        schema::SessionConfigOption::select(
            CONFIG_ID_THOUGHT_LEVEL,
            "Thinking Level",
            effort_key(opts.reasoning_effort),
            effort_options,
        )
        .category(schema::SessionConfigOptionCategory::ThoughtLevel)
        .description("Reasoning effort level from lowest to highest"),
    );

    out
}

pub fn apply_config_option(
    router: Option<&LlmRouter>,
    opts: &mut SessionRuntimeOptions,
    config_id: &schema::SessionConfigId,
    value: &schema::SessionConfigOptionValue,
) -> Result<()> {
    let value_str = match value {
        schema::SessionConfigOptionValue::Id { value } => value.0.as_ref(),
        schema::SessionConfigOptionValue::Boolean { .. } => {
            return Err(Error::invalid_params().data(format!(
                "config option `{}` expects a string value ID",
                config_id.0
            )));
        }
        _ => {
            return Err(Error::invalid_params().data("unsupported config option value type"));
        }
    };

    match config_id.0.as_ref() {
        CONFIG_ID_MODE => {
            let mode =
                AcpApprovalMode::parse(value_str).map_err(|e| Error::invalid_params().data(e))?;
            opts.mode = mode;
            Ok(())
        }
        CONFIG_ID_MODEL => {
            let (provider, model) = value_str.split_once('/').ok_or_else(|| {
                Error::invalid_params().data(format!(
                    "invalid model config value `{value_str}`: expected `<provider>/<model>`"
                ))
            })?;
            if let Some(router) = router {
                let cfg = router.config();
                let route = cfg.providers.get(provider).ok_or_else(|| {
                    Error::invalid_params().data(format!("unknown provider `{provider}`"))
                })?;
                let known = route.resolved_models().iter().any(|m| m.id == model);
                if !known && route.model.as_deref() != Some(model) {
                    return Err(Error::invalid_params()
                        .data(format!("unknown model `{model}` for provider `{provider}`")));
                }
            }
            opts.provider = provider.to_owned();
            opts.model = model.to_owned();
            Ok(())
        }
        CONFIG_ID_THOUGHT_LEVEL => {
            let effort = parse_effort(value_str).ok_or_else(|| {
                Error::invalid_params().data(format!("invalid thought_level value `{value_str}`"))
            })?;
            opts.reasoning_effort = effort;
            Ok(())
        }
        unknown => Err(Error::invalid_params().data(format!("unknown configId `{unknown}`"))),
    }
}
