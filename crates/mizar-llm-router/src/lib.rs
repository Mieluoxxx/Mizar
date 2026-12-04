//! 多提供方声明式路由与动态重载服务（兼容 Pi `~/.pi/agent/models.json` 与 `RouterConfig`）。
//!
//! 通过一份配置把多个提供方及单模型覆盖路由分别映射到 `openai-completions`、`openai-responses`、
//! `anthropic-messages` 或 `mock` 协议适配器，支持：
//! - `apiKey` / `apiKeyEnv` 按请求动态读取（支持字面量、`$VAR`、`${VAR}`、`!command`）
//! - 同一 Provider 下不同模型独立覆盖 `api`、`baseUrl`、`headers`、`compat`、`thinkingLevelMap`
//! - 运行时热更新配置（不可变适配器快照：在飞请求不中断，新请求立即生效）
//! - `llm-router/request-headers` waterfall 钩子动态注入请求头
//! - 统一 `provider_infos()` 与远端 `/models` 模型发现

pub mod config;

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

pub use config::{
    CompatConfig, ModelCostConfig, ModelCostTierConfig, ModelOverrideConfig, PromptCacheConfig,
    ProtocolKind, ProviderRouteConfig, RouterConfig, RouterModelConfig, parse_protocol_api,
};
use cordis::{BoxFuture, Cleanup, Context, CordisError, Inject, Service};
use futures::channel::mpsc;
use mizar_llm::{
    BoxChunkStream, EVENT_ADAPTERS_UPDATED, GenerateOptions, LlmAdapter, LlmContextExt, LlmError,
    ModelCatalog, ModelInfo, ModelRouteInfo, ProviderInfo, SessionAffinityMode,
    detect_session_affinity_mode, push_session_affinity_headers,
};
use mizar_llm_completions::{CompletionsAdapter, CompletionsCompat, CompletionsConfig};
pub use mizar_llm_http::resolve_credential;
use mizar_llm_http::{DEFAULT_IDLE_TIMEOUT, PiValue, shared_http_client};
use mizar_llm_messages::{
    DEFAULT_ANTHROPIC_VERSION, DEFAULT_MAX_TOKENS, MessagesAdapter, MessagesConfig,
};
use mizar_llm_mock::MockAdapter;
use mizar_llm_responses::{ResponsesAdapter, ResponsesConfig};

pub const EVENT_ROUTER_HEADERS: &str = "llm-router/request-headers";

#[derive(Debug, Clone)]
pub struct RouterHeaderInput {
    pub provider: String,
    pub protocol: ProtocolKind,
    pub model: Option<String>,
    pub headers: Vec<(String, String)>,
}

struct UnsupportedApiAdapter {
    provider: String,
    api: String,
    display_name: String,
    models: Arc<ModelCatalog>,
}

impl LlmAdapter for UnsupportedApiAdapter {
    fn info(&self) -> Option<ProviderInfo> {
        Some(ProviderInfo {
            id: self.provider.clone(),
            name: self.display_name.clone(),
            protocol: self.api.clone(),
            models: self.models.as_slice().to_vec(),
        })
    }

    fn model_route(&self, model: Option<&str>) -> Option<ModelRouteInfo> {
        Some(self.models.route(&self.api, model, None))
    }

    fn stream(&self, _options: GenerateOptions) -> BoxChunkStream {
        let (tx, rx) = mpsc::unbounded();
        let _ = tx.unbounded_send(Err(LlmError::invalid_request(format!(
            "unsupported api \"{}\" on provider \"{}\"",
            self.api, self.provider
        ))));
        Box::pin(rx)
    }
}

type CompiledHeaders = Arc<[(String, PiValue)]>;

struct ResolvedModelTarget {
    protocol: ProtocolKind,
    adapter: Arc<dyn LlmAdapter>,
    headers: CompiledHeaders,
    base_url: Option<String>,
    compat: Option<CompatConfig>,
    model_cfg: RouterModelConfig,
}

struct RoutedAdapter {
    ctx: Context,
    provider: String,
    display_name: Option<String>,
    protocol: ProtocolKind,
    default_model: Option<String>,
    base_url: Option<String>,
    compat: Option<CompatConfig>,
    provider_headers: CompiledHeaders,
    models: Arc<ModelCatalog>,
    inner: Arc<dyn LlmAdapter>,
    model_routes: HashMap<String, ResolvedModelTarget>,
}

fn error_stream(err: LlmError) -> BoxChunkStream {
    let (tx, rx) = mpsc::unbounded();
    let _ = tx.unbounded_send(Err(err));
    Box::pin(rx)
}

fn compile_headers(
    base: &BTreeMap<String, String>,
    overlay: Option<&BTreeMap<String, String>>,
) -> CompiledHeaders {
    let mut merged: BTreeMap<_, _> = base.iter().collect();
    if let Some(overlay) = overlay {
        merged.extend(overlay);
    }
    merged
        .into_iter()
        .map(|(k, raw)| (k.clone(), PiValue::parse(raw)))
        .collect()
}

fn resolve_headers(
    provider: &str,
    headers: &CompiledHeaders,
) -> Result<Vec<(String, String)>, LlmError> {
    headers
        .iter()
        .map(|(k, template)| {
            let (value, _) = template.resolve(provider)?;
            Ok((k.clone(), value))
        })
        .collect()
}

impl LlmAdapter for RoutedAdapter {
    fn model_route(&self, model: Option<&str>) -> Option<ModelRouteInfo> {
        let model = model.or(self.default_model.as_deref());
        let adapter = model
            .and_then(|id| self.model_routes.get(id))
            .map_or(&self.inner, |target| &target.adapter);
        adapter.model_route(model)
    }

    fn find_model_info(&self, model: &str) -> Option<ModelInfo> {
        self.models.get(model).cloned()
    }

    fn model_supports_images(&self, model: &str) -> Option<bool> {
        self.models.get(model).map(ModelInfo::supports_images)
    }

    fn default_model(&self) -> Option<&str> {
        self.default_model
            .as_deref()
            .or_else(|| self.inner.default_model())
    }

    fn info(&self) -> Option<ProviderInfo> {
        Some(ProviderInfo {
            id: self.provider.clone(),
            name: self
                .display_name
                .clone()
                .unwrap_or_else(|| self.provider.clone()),
            protocol: self.protocol.as_str().to_string(),
            models: self.models.as_slice().to_vec(),
        })
    }

    fn discover_models(&self) -> BoxFuture<'static, Result<Vec<ModelInfo>, LlmError>> {
        self.discover_models_with_headers(&[])
    }

    fn discover_models_with_headers(
        &self,
        extra_headers: &[(String, String)],
    ) -> BoxFuture<'static, Result<Vec<ModelInfo>, LlmError>> {
        if !self.models.as_slice().is_empty() {
            let models = self.models.as_slice().to_vec();
            return Box::pin(async move { Ok(models) });
        }
        let mut resolved_headers = match resolve_headers(&self.provider, &self.provider_headers) {
            Ok(h) => h,
            Err(err) => return Box::pin(async move { Err(err) }),
        };
        resolved_headers.extend(extra_headers.iter().cloned());
        let out = self.ctx.waterfall(
            EVENT_ROUTER_HEADERS,
            RouterHeaderInput {
                provider: self.provider.clone(),
                protocol: self.protocol,
                model: None,
                headers: resolved_headers,
            },
            |input| input,
        );
        self.inner.discover_models_with_headers(&out.headers)
    }

    fn stream(&self, mut options: GenerateOptions) -> BoxChunkStream {
        let model = options.model.clone().or_else(|| self.default_model.clone());
        if options.model.is_none() {
            options.model = model.clone();
        }

        let target = model.as_deref().and_then(|id| self.model_routes.get(id));

        let (protocol, adapter, headers, target_base_url, target_compat) = match target {
            Some(t) => {
                if let Some(effort) = options.reasoning_effort {
                    options.reasoning_effort = t.model_cfg.resolve_thinking_level(effort);
                }
                if options.max_tokens.is_none() {
                    options.max_tokens = t.model_cfg.max_tokens;
                }
                if options.temperature.is_none() {
                    options.temperature =
                        t.model_cfg.effective_temperature(options.reasoning_effort);
                }
                if options.cache_retention.is_none()
                    && let Some(cache) = &t.model_cfg.prompt_cache
                {
                    options.cache_retention = cache.default_retention();
                }
                (
                    t.protocol,
                    &t.adapter,
                    &t.headers,
                    t.base_url.as_deref(),
                    t.compat.as_ref(),
                )
            }
            None => (
                self.protocol,
                &self.inner,
                &self.provider_headers,
                self.base_url.as_deref(),
                self.compat.as_ref(),
            ),
        };

        let resolved_headers = match resolve_headers(&self.provider, headers) {
            Ok(h) => h,
            Err(err) => return error_stream(err),
        };
        if !resolved_headers.is_empty() {
            let mut combined = resolved_headers;
            combined.append(&mut options.headers);
            options.headers = combined;
        }

        let eff_mode = target_compat
            .and_then(CompatConfig::parsed_session_affinity_mode)
            .unwrap_or_else(|| detect_session_affinity_mode(&self.provider, target_base_url));
        let default_send = match protocol {
            ProtocolKind::OpenaiResponses => true,
            ProtocolKind::OpenaiCompletions => eff_mode == SessionAffinityMode::OpenRouter,
            ProtocolKind::AnthropicMessages | ProtocolKind::Mock => false,
        };
        if target_compat
            .and_then(|c| c.send_session_affinity_headers)
            .unwrap_or(default_send)
        {
            push_session_affinity_headers(
                &mut options.headers,
                eff_mode,
                options.session_id.as_deref(),
                protocol == ProtocolKind::OpenaiCompletions,
            );
        }

        let out = self.ctx.waterfall(
            EVENT_ROUTER_HEADERS,
            RouterHeaderInput {
                provider: self.provider.clone(),
                protocol,
                model,
                headers: std::mem::take(&mut options.headers),
            },
            |input| input,
        );
        options.headers = out.headers;
        adapter.stream(options)
    }
}

struct AdapterBuildSpec<'a> {
    provider: &'a str,
    display_name: Option<&'a str>,
    protocol: ProtocolKind,
    unsupported_api: Option<&'a str>,
    base_url: Option<&'a str>,
    api_key: Option<&'a str>,
    api_key_env: Option<&'a str>,
    default_model: Option<&'a str>,
    max_tokens: Option<u32>,
    anthropic_version: Option<&'a str>,
    use_bearer_auth: bool,
    thinking_budget_tokens: Option<u32>,
    compat: Option<&'a CompatConfig>,
    prompt_cache: Option<&'a PromptCacheConfig>,
    supports_max_output_tokens: Option<bool>,
    models: Arc<ModelCatalog>,
}

fn build_protocol_adapter(spec: AdapterBuildSpec<'_>) -> Arc<dyn LlmAdapter> {
    if let Some(api) = spec.unsupported_api {
        return Arc::new(UnsupportedApiAdapter {
            provider: spec.provider.to_string(),
            api: api.to_string(),
            display_name: spec.display_name.unwrap_or(spec.provider).to_string(),
            models: spec.models,
        });
    }

    let compat_cfg = spec.compat.cloned().unwrap_or_default();
    let default_cache_retention = spec
        .prompt_cache
        .and_then(PromptCacheConfig::default_retention);
    match spec.protocol {
        ProtocolKind::OpenaiCompletions => {
            let compat = compat_cfg.to_completions_compat(CompletionsCompat::openai());
            Arc::new(CompletionsAdapter::with_model_catalog(
                CompletionsConfig {
                    provider: spec.provider.to_string(),
                    display_name: spec.display_name.map(ToString::to_string),
                    api_key: spec.api_key.map(ToString::to_string),
                    api_key_env: spec.api_key_env.map(ToString::to_string),
                    base_url: spec
                        .base_url
                        .unwrap_or("https://api.openai.com/v1")
                        .to_string(),
                    model: spec.default_model.unwrap_or("gpt-4o").to_string(),
                    compat,
                    headers: Vec::new(),
                    default_cache_retention,
                    models: Vec::new(),
                    idle_timeout: DEFAULT_IDLE_TIMEOUT,
                },
                spec.models,
                shared_http_client(),
            ))
        }
        ProtocolKind::OpenaiResponses => {
            let supports_max_output = spec
                .compat
                .and_then(|c| c.supports_max_output_tokens)
                .or(spec.supports_max_output_tokens)
                .unwrap_or(true);
            Arc::new(ResponsesAdapter::with_model_catalog(
                ResponsesConfig {
                    provider: spec.provider.to_string(),
                    display_name: spec.display_name.map(ToString::to_string),
                    api_key: spec.api_key.map(ToString::to_string),
                    api_key_env: spec.api_key_env.map(ToString::to_string),
                    base_url: spec.base_url.map(ToString::to_string),
                    model: spec.default_model.map(ToString::to_string),
                    headers: Default::default(),
                    supports_max_output_tokens: supports_max_output,
                    supports_developer_role: compat_cfg.supports_developer_role.unwrap_or(true),
                    use_top_level_instructions: compat_cfg
                        .use_top_level_instructions
                        .unwrap_or(false),
                    supports_strict_mode: compat_cfg.supports_strict_mode.unwrap_or(false),
                    supports_store: compat_cfg.supports_store.unwrap_or(true),
                    supports_temperature: compat_cfg.supports_temperature.unwrap_or(true),
                    supports_reasoning_effort: compat_cfg.supports_reasoning_effort.unwrap_or(true),
                    supports_prompt_cache_key: compat_cfg.supports_prompt_cache_key.unwrap_or(true),
                    send_session_affinity_headers: compat_cfg.send_session_affinity_headers,
                    session_affinity_mode: compat_cfg.parsed_session_affinity_mode(),
                    supports_long_cache_retention: compat_cfg
                        .supports_long_cache_retention
                        .unwrap_or(true),
                    default_cache_retention,
                    models: Vec::new(),
                    idle_timeout: DEFAULT_IDLE_TIMEOUT,
                },
                spec.models,
                shared_http_client(),
            ))
        }
        ProtocolKind::AnthropicMessages => Arc::new(MessagesAdapter::with_model_catalog(
            MessagesConfig {
                provider: spec.provider.to_string(),
                display_name: spec.display_name.map(ToString::to_string),
                api_key: spec.api_key.map(ToString::to_string),
                api_key_env: spec.api_key_env.map(ToString::to_string),
                base_url: spec
                    .base_url
                    .unwrap_or("https://api.anthropic.com")
                    .to_string(),
                model: spec
                    .default_model
                    .unwrap_or("claude-sonnet-4-5")
                    .to_string(),
                default_max_tokens: spec.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
                anthropic_version: spec
                    .anthropic_version
                    .unwrap_or(DEFAULT_ANTHROPIC_VERSION)
                    .to_string(),
                use_bearer_auth: spec.use_bearer_auth,
                force_adaptive_thinking: compat_cfg.force_adaptive_thinking.unwrap_or(false),
                thinking_budget_tokens: spec.thinking_budget_tokens,
                supports_cache_control_on_tools: compat_cfg
                    .supports_cache_control_on_tools
                    .unwrap_or(true),
                supports_long_cache_retention: compat_cfg
                    .supports_long_cache_retention
                    .unwrap_or(true),
                supports_temperature: compat_cfg.supports_temperature.unwrap_or(true),
                supports_reasoning_effort: compat_cfg.supports_reasoning_effort.unwrap_or(true),
                default_cache_retention,
                headers: Vec::new(),
                models: Vec::new(),
                idle_timeout: DEFAULT_IDLE_TIMEOUT,
            },
            spec.models,
            shared_http_client(),
        )),
        ProtocolKind::Mock => Arc::new(MockAdapter),
    }
}

fn build_routed_adapter(
    ctx: &Context,
    provider: &str,
    route: &ProviderRouteConfig,
) -> RoutedAdapter {
    let resolved_models = route.resolved_models();
    let models = Arc::new(ModelCatalog::new(
        resolved_models
            .iter()
            .map(RouterModelConfig::to_model_info)
            .collect(),
    ));
    let default_model = route.default_model_id();
    let default_model_prompt_cache = default_model
        .as_deref()
        .and_then(|id| resolved_models.iter().find(|m| m.id == id))
        .and_then(|m| m.prompt_cache.as_ref());

    let inner = build_protocol_adapter(AdapterBuildSpec {
        provider,
        display_name: route.display_name.as_deref(),
        protocol: route.protocol,
        unsupported_api: route.unsupported_api.as_deref(),
        base_url: route.base_url.as_deref(),
        api_key: route.api_key.as_deref(),
        api_key_env: route.api_key_env.as_deref(),
        default_model: default_model.as_deref(),
        max_tokens: route.max_tokens,
        anthropic_version: route.anthropic_version.as_deref(),
        use_bearer_auth: route.use_bearer_auth,
        thinking_budget_tokens: route.thinking_budget_tokens,
        compat: route.compat.as_ref(),
        prompt_cache: default_model_prompt_cache,
        supports_max_output_tokens: route.supports_max_output_tokens,
        models: Arc::clone(&models),
    });

    let provider_headers = compile_headers(&route.headers, None);
    let mut model_routes = HashMap::with_capacity(resolved_models.len());
    for m in resolved_models {
        let mut unsupported_api = None;
        let model_protocol = match m.api.as_deref() {
            Some(raw_api) => match parse_protocol_api(raw_api) {
                Ok(p) => p,
                Err(unknown) => {
                    unsupported_api = Some(unknown);
                    route.protocol
                }
            },
            None => {
                unsupported_api = route.unsupported_api.clone();
                route.protocol
            }
        };

        let merged_compat = match (&route.compat, &m.compat) {
            (Some(p), Some(ov)) => Some(p.merge_overlay(ov)),
            (Some(p), None) => Some(p.clone()),
            (None, Some(ov)) => Some(ov.clone()),
            (None, None) => None,
        };
        let resolved_base_url = m.base_url.clone().or_else(|| route.base_url.clone());

        let model_adapter = build_protocol_adapter(AdapterBuildSpec {
            provider,
            display_name: route.display_name.as_deref(),
            protocol: model_protocol,
            unsupported_api: unsupported_api.as_deref(),
            base_url: resolved_base_url.as_deref(),
            api_key: route.api_key.as_deref(),
            api_key_env: route.api_key_env.as_deref(),
            default_model: Some(&m.id),
            max_tokens: m.max_tokens.or(route.max_tokens),
            anthropic_version: route.anthropic_version.as_deref(),
            use_bearer_auth: route.use_bearer_auth,
            thinking_budget_tokens: route.thinking_budget_tokens,
            compat: merged_compat.as_ref(),
            prompt_cache: m.prompt_cache.as_ref(),
            supports_max_output_tokens: route.supports_max_output_tokens,
            models: Arc::clone(&models),
        });

        let model_id = m.id.clone();
        let model_headers = if m.headers.is_empty() {
            Arc::clone(&provider_headers)
        } else {
            compile_headers(&route.headers, Some(&m.headers))
        };
        model_routes.insert(
            model_id,
            ResolvedModelTarget {
                protocol: model_protocol,
                adapter: model_adapter,
                headers: model_headers,
                base_url: resolved_base_url,
                compat: merged_compat,
                model_cfg: m,
            },
        );
    }

    RoutedAdapter {
        ctx: ctx.clone(),
        provider: provider.to_string(),
        display_name: route.display_name.clone(),
        protocol: route.protocol,
        default_model,
        base_url: route.base_url.clone(),
        compat: route.compat.clone(),
        provider_headers,
        models,
        inner,
        model_routes,
    }
}

struct RouterState {
    config: RouterConfig,
    active: BTreeMap<String, Arc<dyn LlmAdapter>>,
}

pub struct LlmRouter {
    ctx: Context,
    state: Mutex<RouterState>,
}

impl LlmRouter {
    pub fn config(&self) -> RouterConfig {
        self.state.lock().unwrap().config.clone()
    }

    /// 配置与注册表在同一临界区发布，监听器在解锁后可以重入。
    pub fn apply_config(&self, next: RouterConfig) -> Result<(), CordisError> {
        let llm = self.ctx.llm()?;
        let changed = {
            let mut state = self.state.lock().unwrap();
            let mut removed = Vec::new();
            state.active.retain(|id, _| {
                let keep = next.providers.contains_key(id);
                if !keep {
                    removed.push(id.clone());
                }
                keep
            });
            for (provider, route) in &next.providers {
                if state.active.contains_key(provider)
                    && state.config.providers.get(provider) == Some(route)
                {
                    continue;
                }
                state.active.insert(
                    provider.clone(),
                    Arc::new(build_routed_adapter(&self.ctx, provider, route)),
                );
            }
            let changed = llm.reconcile_adapters(&removed, &state.active);
            state.config = next;
            changed
        };
        if changed {
            self.ctx.emit(EVENT_ADAPTERS_UPDATED, ());
        }
        Ok(())
    }

    pub fn clear(&self) {
        let mut state = self.state.lock().unwrap();
        let keys: Vec<_> = std::mem::take(&mut state.active).into_keys().collect();
        if let Ok(llm) = self.ctx.llm() {
            let changed = llm.reconcile_adapters(&keys, &state.active);
            drop(state);
            if changed {
                self.ctx.emit(EVENT_ADAPTERS_UPDATED, ());
            }
        }
    }
}

impl Service for LlmRouter {
    type Config = RouterConfig;

    fn service_name() -> &'static str {
        "llmRouter"
    }

    fn plugin_name() -> &'static str {
        "LlmRouter"
    }

    fn inject() -> Inject {
        Inject::from(["llm"])
    }

    fn create(ctx: &Context, config: Self::Config) -> Result<Arc<Self>, CordisError> {
        Ok(Arc::new(Self {
            ctx: ctx.clone(),
            state: Mutex::new(RouterState {
                config,
                active: BTreeMap::new(),
            }),
        }))
    }

    fn init(self: Arc<Self>, ctx: &Context) -> BoxFuture<'static, Result<(), CordisError>> {
        let router = Arc::clone(&self);
        let ctx = ctx.clone();
        Box::pin(async move {
            let initial = router.config();
            router.apply_config(initial)?;

            let weak = Arc::downgrade(&router);
            ctx.effect("llmRouter.routes", move || {
                Ok::<_, CordisError>(Some(Cleanup::sync(move || {
                    if let Some(r) = weak.upgrade() {
                        r.clear();
                    }
                })))
            })?;
            Ok(())
        })
    }
}

pub trait LlmRouterContextExt {
    fn llm_router(&self) -> Result<Arc<LlmRouter>, CordisError>;
}

impl LlmRouterContextExt for Context {
    fn llm_router(&self) -> Result<Arc<LlmRouter>, CordisError> {
        self.service::<LlmRouter>("llmRouter")
    }
}
