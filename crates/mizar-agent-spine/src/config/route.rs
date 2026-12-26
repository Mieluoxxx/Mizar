#[cfg(feature = "router")]
use mizar_llm::LlmError;
use mizar_llm::ReasoningEffort;
#[cfg(feature = "router")]
use mizar_llm_router::{ProtocolKind, ProviderRouteConfig, RouterConfig, parse_protocol_api};
#[cfg(feature = "router")]
use thiserror::Error;

#[cfg(feature = "router")]
use crate::config::LoadedMizarConfig;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliLlmOverride {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub protocol: Option<String>,
    pub base_url: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub context_window: Option<u64>,
}

pub fn parse_context_window(source: &str, value: &str) -> Result<u64, String> {
    value
        .trim()
        .parse::<std::num::NonZeroU64>()
        .map(std::num::NonZeroU64::get)
        .map_err(|_| format!("{source} 必须为正整数"))
}

#[cfg(feature = "handoff")]
impl CliLlmOverride {
    pub fn apply_context_window(&self, env: &EnvLlmOverride, spine: &mut crate::AgentSpineConfig) {
        if let Some(cfg) = &mut spine.handoff {
            cfg.context_window_override = self.context_window.or(env.context_window);
        }
    }
}

#[cfg(feature = "router")]
#[derive(Debug, Error)]
pub enum LlmRouteError {
    #[error(
        "no LLM provider or route configured (pass --provider/--protocol/--base-url/--model with credentials, or configure models.json)"
    )]
    NoRouteConfigured,
    #[error(
        "unknown provider \"{0}\" (not in models.json and not a built-in provider; pass --protocol or --base-url to define an explicit route)"
    )]
    UnknownProvider(String),
    #[error("unsupported protocol \"{0}\" (expected completions, responses, or messages)")]
    InvalidProtocol(String),
    #[error("no model configured for provider \"{provider}\" (pass --model or set MODEL)")]
    MissingModel { provider: String },
}

#[cfg(feature = "router")]
fn parse_cli_protocol(raw: &str) -> Result<ProtocolKind, LlmRouteError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(LlmRouteError::InvalidProtocol(raw.to_string()));
    }
    match parse_protocol_api(trimmed) {
        Ok(ProtocolKind::Mock) | Err(_) => Err(LlmRouteError::InvalidProtocol(raw.to_string())),
        Ok(proto) => Ok(proto),
    }
}

#[cfg(feature = "router")]
fn is_builtin_provider(id: &str) -> bool {
    matches!(
        id.trim().to_ascii_lowercase().as_str(),
        "openai" | "openai-responses" | "anthropic" | "deepseek"
    )
}

#[cfg(feature = "router")]
fn apply_cli_overrides_to_route(
    route: &mut ProviderRouteConfig,
    effective_protocol: Option<ProtocolKind>,
    effective_base_url: Option<&str>,
    active_model: &str,
    explicit_api_key: Option<&str>,
) {
    if let Some(proto) = effective_protocol {
        route.protocol = proto;
    }
    if let Some(url) = effective_base_url {
        route.base_url = Some(url.to_string());
    }
    if let Some(key) = explicit_api_key {
        route.api_key = Some(key.to_string());
    }
    route.model = Some(active_model.to_string());
    if let Some(m) = route.models.iter_mut().find(|m| m.id == active_model) {
        if let Some(proto) = effective_protocol {
            m.api = Some(proto);
        }
        if let Some(url) = effective_base_url {
            m.base_url = Some(url.to_string());
        }
    }
}

#[cfg(feature = "router")]
fn route_for_protocol(proto: ProtocolKind, api_key_env: &str) -> ProviderRouteConfig {
    match proto {
        ProtocolKind::AnthropicMessages => ProviderRouteConfig::anthropic_messages(api_key_env),
        ProtocolKind::OpenaiResponses => ProviderRouteConfig::openai_responses(api_key_env),
        ProtocolKind::OpenaiCompletions | ProtocolKind::Mock => {
            ProviderRouteConfig::openai_completions(api_key_env)
        }
    }
}

#[cfg(feature = "router")]
fn route_for_env_hint(hint: EnvProviderKind) -> ProviderRouteConfig {
    match hint {
        EnvProviderKind::Anthropic => ProviderRouteConfig::anthropic_messages("ANTHROPIC_API_KEY"),
        EnvProviderKind::Deepseek => ProviderRouteConfig::deepseek_completions("DEEPSEEK_API_KEY"),
        EnvProviderKind::Openai => ProviderRouteConfig::openai_completions("OPENAI_API_KEY"),
    }
}

#[cfg(feature = "router")]
fn select_configured_provider(
    router: &RouterConfig,
    default_provider: Option<&str>,
    target_model: Option<&str>,
) -> Option<String> {
    default_provider
        .filter(|name| router.providers.contains_key(*name))
        .map(ToOwned::to_owned)
        .or_else(|| {
            let target = target_model?;
            router
                .providers
                .iter()
                .find(|(_, r)| r.models.iter().any(|m| m.id == target))
                .map(|(k, _)| k.clone())
        })
        .or_else(|| {
            router
                .providers
                .contains_key("default")
                .then(|| "default".to_string())
        })
        .or_else(|| router.providers.keys().next().cloned())
}

#[cfg(feature = "router")]
fn resolve_required_model(
    provider: &str,
    explicit_model: Option<String>,
    route: &ProviderRouteConfig,
) -> Result<String, LlmRouteError> {
    explicit_model
        .or_else(|| route.default_model_id())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| LlmRouteError::MissingModel {
            provider: provider.to_string(),
        })
}

#[cfg(feature = "router")]
fn finalize_configured_route(
    mut router: RouterConfig,
    provider: String,
    explicit_model: Option<String>,
    validate_settings_default: bool,
    effective_protocol: Option<ProtocolKind>,
    effective_base_url: Option<&str>,
    explicit_api_key: Option<&str>,
) -> Result<ResolvedLlmRouter, LlmRouteError> {
    let route = router.providers.get_mut(&provider).unwrap();
    // Only declared providers own a catalog. Check it before copying a settings
    // default into route.model and applying the selected model's URL/protocol.
    let explicit_model = explicit_model.filter(|id| {
        !validate_settings_default
            || route.models.is_empty()
            || route.model.as_ref() == Some(id)
            || route.models.iter().any(|m| &m.id == id)
    });
    let active_model = resolve_required_model(&provider, explicit_model, route)?;
    apply_cli_overrides_to_route(
        route,
        effective_protocol,
        effective_base_url,
        &active_model,
        explicit_api_key,
    );
    Ok(ResolvedLlmRouter {
        router,
        active_provider: provider,
        active_model: Some(active_model),
    })
}

#[cfg(feature = "router")]
fn build_adhoc_provider_route(
    provider: &str,
    is_builtin: bool,
    effective_protocol: Option<ProtocolKind>,
    env: &EnvLlmOverride,
) -> ProviderRouteConfig {
    let lower = provider.trim().to_ascii_lowercase();
    if is_builtin {
        let (mut route, provider_key) = match lower.as_str() {
            "anthropic" => (
                ProviderRouteConfig::anthropic_messages("ANTHROPIC_API_KEY"),
                &env.anthropic_api_key,
            ),
            "deepseek" => (
                ProviderRouteConfig::deepseek_completions("DEEPSEEK_API_KEY"),
                &env.deepseek_api_key,
            ),
            "openai-responses" => (
                ProviderRouteConfig::openai_responses("OPENAI_API_KEY"),
                &env.openai_api_key,
            ),
            _ => (
                ProviderRouteConfig::openai_completions("OPENAI_API_KEY"),
                &env.openai_api_key,
            ),
        };
        route.api_key = env
            .explicit_api_key
            .clone()
            .or_else(|| provider_key.clone());
        if let Some(proto) = effective_protocol {
            route.protocol = proto;
            if proto == ProtocolKind::AnthropicMessages && route.anthropic_version.is_none() {
                route = ProviderRouteConfig {
                    api_key: route.api_key,
                    api_key_env: route.api_key_env,
                    ..ProviderRouteConfig::anthropic_messages("ANTHROPIC_API_KEY")
                };
            }
        }
        return route;
    }

    let proto = effective_protocol.unwrap_or(ProtocolKind::OpenaiCompletions);
    let mut route = route_for_protocol(proto, "API_KEY");
    route.api_key = env
        .explicit_api_key
        .clone()
        .or_else(|| match proto {
            ProtocolKind::AnthropicMessages => env.anthropic_api_key.clone(),
            ProtocolKind::OpenaiResponses | ProtocolKind::OpenaiCompletions => env
                .openai_api_key
                .clone()
                .or_else(|| env.deepseek_api_key.clone()),
            ProtocolKind::Mock => None,
        })
        .or_else(|| env.provider_api_key.clone());
    route
}

#[cfg(feature = "router")]
fn build_unnamed_route(
    effective_protocol: Option<ProtocolKind>,
    effective_base_url: Option<&str>,
    env: &EnvLlmOverride,
) -> Result<ProviderRouteConfig, LlmRouteError> {
    if let Some(proto) = effective_protocol {
        let mut route = match proto {
            ProtocolKind::AnthropicMessages => {
                ProviderRouteConfig::anthropic_messages("ANTHROPIC_API_KEY")
            }
            ProtocolKind::OpenaiResponses => {
                ProviderRouteConfig::openai_responses("OPENAI_API_KEY")
            }
            ProtocolKind::OpenaiCompletions | ProtocolKind::Mock => {
                if effective_base_url.is_none()
                    && env.explicit_api_key.is_none()
                    && env.provider_hint == Some(EnvProviderKind::Deepseek)
                {
                    ProviderRouteConfig::deepseek_completions("DEEPSEEK_API_KEY")
                } else {
                    ProviderRouteConfig::openai_completions(if effective_base_url.is_some() {
                        "API_KEY"
                    } else {
                        "OPENAI_API_KEY"
                    })
                }
            }
        };
        route.api_key = env.explicit_api_key.clone().or_else(|| match proto {
            ProtocolKind::AnthropicMessages => env.anthropic_api_key.clone(),
            ProtocolKind::OpenaiResponses | ProtocolKind::OpenaiCompletions => {
                env.openai_api_key.clone().or_else(|| {
                    if effective_base_url.is_some()
                        || env.provider_hint == Some(EnvProviderKind::Deepseek)
                    {
                        env.deepseek_api_key.clone()
                    } else {
                        None
                    }
                })
            }
            ProtocolKind::Mock => None,
        });
        return Ok(route);
    }

    if effective_base_url.is_some() {
        let mut route = ProviderRouteConfig::openai_completions("API_KEY");
        route.api_key = env
            .explicit_api_key
            .clone()
            .or_else(|| env.openai_api_key.clone())
            .or_else(|| env.deepseek_api_key.clone())
            .or_else(|| env.provider_api_key.clone());
        return Ok(route);
    }

    if let Some(k) = env.explicit_api_key.clone() {
        let mut route = ProviderRouteConfig::openai_completions("API_KEY");
        route.api_key = Some(k);
        return Ok(route);
    }

    let Some(hint) = env.provider_hint else {
        return Err(LlmRouteError::NoRouteConfigured);
    };
    let mut route = route_for_env_hint(hint);
    route.api_key = match hint {
        EnvProviderKind::Anthropic => env.anthropic_api_key.clone(),
        EnvProviderKind::Deepseek => env.deepseek_api_key.clone(),
        EnvProviderKind::Openai => env.openai_api_key.clone(),
    };
    Ok(route)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvProviderKind {
    Openai,
    Anthropic,
    Deepseek,
}

#[derive(Debug, Clone, Default)]
pub struct EnvLlmOverride {
    pub explicit_api_key: Option<String>,
    pub provider_api_key: Option<String>,
    pub provider_hint: Option<EnvProviderKind>,
    pub protocol: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub context_window: Option<u64>,
    pub openai_api_key: Option<String>,
    pub anthropic_api_key: Option<String>,
    pub deepseek_api_key: Option<String>,
}

impl EnvLlmOverride {
    pub fn from_env(cli: &CliLlmOverride) -> Result<Self, String> {
        Self::from_lookup(|key| match key {
            "MIZAR_CONTEXT_WINDOW" if cli.context_window.is_some() => None,
            "MIZAR_CONTEXT_WINDOW" => {
                std::env::var_os(key).map(|v| v.to_string_lossy().into_owned())
            }
            _ => std::env::var(key).ok(),
        })
    }

    pub fn from_lookup<F>(mut lookup: F) -> Result<Self, String>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let context_window = lookup("MIZAR_CONTEXT_WINDOW")
            .map(|v| parse_context_window("MIZAR_CONTEXT_WINDOW", &v))
            .transpose()?;
        let mut clean = |k: &str| lookup(k).filter(|s| !s.trim().is_empty());
        let openai_api_key = clean("OPENAI_API_KEY");
        let anthropic_api_key = clean("ANTHROPIC_API_KEY");
        let deepseek_api_key = clean("DEEPSEEK_API_KEY");
        let (provider_api_key, provider_hint) = if let Some(k) = openai_api_key.clone() {
            (Some(k), Some(EnvProviderKind::Openai))
        } else if let Some(k) = anthropic_api_key.clone() {
            (Some(k), Some(EnvProviderKind::Anthropic))
        } else if let Some(k) = deepseek_api_key.clone() {
            (Some(k), Some(EnvProviderKind::Deepseek))
        } else {
            (None, None)
        };
        Ok(Self {
            explicit_api_key: clean("API_KEY"),
            provider_api_key,
            provider_hint,
            protocol: clean("PROTOCOL"),
            base_url: clean("BASE_URL"),
            model: clean("MODEL"),
            context_window,
            openai_api_key,
            anthropic_api_key,
            deepseek_api_key,
        })
    }
}

#[cfg(feature = "router")]
#[derive(Debug, Clone)]
pub struct ResolvedLlmRouter {
    pub router: RouterConfig,
    pub active_provider: String,
    pub active_model: Option<String>,
}

#[cfg(feature = "router")]
impl ResolvedLlmRouter {
    pub fn mock() -> Self {
        let route = ProviderRouteConfig::mock();
        Self {
            active_provider: "mock".into(),
            active_model: route.default_model_id(),
            router: RouterConfig {
                providers: [("mock".into(), route)].into(),
            },
        }
    }

    pub fn reselect(router: RouterConfig, previous: &str) -> Option<Self> {
        let active_provider = select_configured_provider(&router, Some(previous), None)?;
        let active_model = router.providers[&active_provider].default_model_id();
        Some(Self {
            router,
            active_provider,
            active_model,
        })
    }
    pub fn validate_active_route(&self) -> Result<Option<String>, LlmError> {
        let Some(route) = self.router.providers.get(&self.active_provider) else {
            return Err(LlmError::new(
                mizar_llm::LlmErrorCode::NoAdapter,
                format!("provider \"{}\" not found in router", self.active_provider),
            ));
        };
        let Some(model_id) = self
            .active_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Err(LlmError::invalid_request(format!(
                "no model selected for provider \"{}\"",
                self.active_provider
            )));
        };
        if route.protocol_for(Some(model_id)) == ProtocolKind::Mock {
            return Err(LlmError::invalid_request(format!(
                "offline routing on provider \"{}\" requires --mock",
                self.active_provider
            )));
        }
        mizar_llm_router::resolve_credential(
            &self.active_provider,
            route.api_key.as_deref(),
            route.api_key_env.as_deref(),
        )
    }
}

#[cfg(feature = "router")]
impl LoadedMizarConfig {
    pub fn resolve_llm_router_with_cli(
        &self,
        env: EnvLlmOverride,
        cli: CliLlmOverride,
    ) -> Result<ResolvedLlmRouter, LlmRouteError> {
        self.resolve_router(env, cli, false)
    }

    /// Reconcile a running host's stored default with the current provider catalog.
    /// Ad-hoc routes and explicit CLI/environment model overrides remain authoritative.
    pub fn resolve_llm_router_for_refresh(
        &self,
        env: EnvLlmOverride,
        cli: CliLlmOverride,
    ) -> Result<ResolvedLlmRouter, LlmRouteError> {
        self.resolve_router(env, cli, true)
    }

    fn resolve_router(
        &self,
        env: EnvLlmOverride,
        cli: CliLlmOverride,
        refresh: bool,
    ) -> Result<ResolvedLlmRouter, LlmRouteError> {
        let clean = |s: Option<String>| -> Option<String> {
            s.and_then(|v| {
                let t = v.trim();
                (!t.is_empty()).then(|| t.to_string())
            })
        };

        let effective_protocol = cli
            .protocol
            .as_deref()
            .or(env.protocol.as_deref())
            .map(parse_cli_protocol)
            .transpose()?;
        let effective_base_url = clean(cli.base_url).or_else(|| clean(env.base_url.clone()));
        let pinned_model = clean(cli.model).or_else(|| clean(env.model.clone()));
        let validate_settings_default = refresh && pinned_model.is_none();
        let explicit_model = pinned_model.or_else(|| clean(self.settings.default_model.clone()));

        let mut router = self.router.clone();

        if let Some(raw_provider) = cli.provider {
            let prov = raw_provider.trim().to_string();
            if prov.is_empty() {
                return Err(LlmRouteError::UnknownProvider(raw_provider));
            }
            if router.providers.contains_key(&prov) {
                return finalize_configured_route(
                    router,
                    prov,
                    explicit_model,
                    validate_settings_default,
                    effective_protocol,
                    effective_base_url.as_deref(),
                    env.explicit_api_key.as_deref(),
                );
            }

            let is_builtin = is_builtin_provider(&prov);
            if !is_builtin && effective_protocol.is_none() && effective_base_url.is_none() {
                return Err(LlmRouteError::UnknownProvider(prov));
            }

            let mut route = build_adhoc_provider_route(&prov, is_builtin, effective_protocol, &env);
            if let Some(url) = effective_base_url {
                route.base_url = Some(url);
                route.model = None;
            }
            if !is_builtin {
                route.model = None;
            }
            let active_model = resolve_required_model(&prov, explicit_model, &route)?;
            route.model = Some(active_model.clone());
            router.providers.insert(prov.clone(), route);
            return Ok(ResolvedLlmRouter {
                router,
                active_provider: prov,
                active_model: Some(active_model),
            });
        }

        let adhoc_route_override = env.explicit_api_key.is_some()
            && (effective_protocol.is_some() || effective_base_url.is_some());
        if router.providers.is_empty() || adhoc_route_override {
            let has_any_signal = env.explicit_api_key.is_some()
                || env.provider_api_key.is_some()
                || effective_protocol.is_some()
                || effective_base_url.is_some();
            if !has_any_signal {
                return Err(LlmRouteError::NoRouteConfigured);
            }

            let mut route =
                build_unnamed_route(effective_protocol, effective_base_url.as_deref(), &env)?;
            if let Some(url) = effective_base_url {
                route.base_url = Some(url);
                route.model = None;
            }
            let active_model = resolve_required_model("default", explicit_model, &route)?;
            route.model = Some(active_model.clone());
            router.providers.insert("default".to_string(), route);
            return Ok(ResolvedLlmRouter {
                router,
                active_provider: "default".to_string(),
                active_model: Some(active_model),
            });
        }

        let active_provider = select_configured_provider(
            &router,
            self.settings.default_provider.as_deref(),
            explicit_model.as_deref(),
        )
        .ok_or(LlmRouteError::NoRouteConfigured)?;

        finalize_configured_route(
            router,
            active_provider,
            explicit_model,
            validate_settings_default,
            effective_protocol,
            effective_base_url.as_deref(),
            env.explicit_api_key.as_deref(),
        )
    }
}
