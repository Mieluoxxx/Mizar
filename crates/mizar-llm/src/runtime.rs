use std::collections::{BTreeMap, HashMap, HashSet};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use cordis::{BoxFuture, Cleanup, Context, CordisError, Service};
use futures::Stream;

use crate::types::{CacheRetention, GenerateOptions, ModelInfo, ProviderInfo, StreamChunk};
use mizar_llm_types::LlmError;

pub const EVENT_ADAPTERS_UPDATED: &str = "llm/adapters-updated";
pub const EVENT_LLM_STREAM: &str = "llm/stream";

pub type BoxChunkStream = Pin<Box<dyn Stream<Item = Result<StreamChunk, LlmError>> + Send>>;

pub struct ModelRouteInfo {
    pub protocol: String,
    pub model: Option<ModelInfo>,
    pub default_cache_retention: Option<CacheRetention>,
}

/// 一个提供方的不可变模型快照，路由和各协议适配器共享同一目录及索引。
pub struct ModelCatalog {
    models: Arc<[ModelInfo]>,
    by_id: HashMap<String, usize>,
}

impl ModelCatalog {
    pub fn new(models: Vec<ModelInfo>) -> Self {
        let mut by_id = HashMap::with_capacity(models.len());
        for (index, model) in models.iter().enumerate() {
            by_id.entry(model.id.clone()).or_insert(index);
        }
        Self {
            models: models.into(),
            by_id,
        }
    }

    pub fn as_slice(&self) -> &[ModelInfo] {
        &self.models
    }

    pub fn get(&self, model: &str) -> Option<&ModelInfo> {
        self.by_id.get(model).map(|&index| &self.models[index])
    }

    pub fn route(
        &self,
        protocol: &str,
        model: Option<&str>,
        default_cache_retention: Option<CacheRetention>,
    ) -> ModelRouteInfo {
        let info = match model {
            Some(id) => self.get(id),
            None => self.models.first(),
        };
        ModelRouteInfo {
            protocol: protocol.to_owned(),
            model: info.cloned(),
            default_cache_retention,
        }
    }
}

/// 模型适配器：把统一的 `GenerateOptions` 翻译成具体模型协议的流式输出。
pub trait LlmAdapter: Send + Sync + 'static {
    fn stream(&self, options: GenerateOptions) -> BoxChunkStream;

    fn default_model(&self) -> Option<&str> {
        None
    }

    /// 返回当前路由的协议与静态模型目录信息（可选）。
    fn info(&self) -> Option<ProviderInfo> {
        None
    }

    fn find_model_info(&self, model: &str) -> Option<ModelInfo> {
        self.info()?.models.into_iter().find(|m| m.id == model)
    }

    fn model_supports_images(&self, model: &str) -> Option<bool> {
        self.find_model_info(model).map(|m| m.supports_images())
    }

    fn model_route(&self, model: Option<&str>) -> Option<ModelRouteInfo> {
        let info = self.info()?;
        let model = model.or_else(|| self.default_model());
        Some(ModelRouteInfo {
            protocol: info.protocol,
            model: info
                .models
                .into_iter()
                .find(|m| model.is_none_or(|id| id == m.id)),
            default_cache_retention: self.default_cache_retention(),
        })
    }

    fn default_cache_retention(&self) -> Option<CacheRetention> {
        None
    }

    /// 异步发现远端或目录中的可用模型（默认返回 `info()` 里的静态列表）。
    fn discover_models(&self) -> BoxFuture<'static, Result<Vec<ModelInfo>, LlmError>> {
        let models = self.info().map(|i| i.models).unwrap_or_default();
        Box::pin(async move { Ok(models) })
    }

    /// 带额外请求头的模型发现（供路由层注入 provider headers）；默认回退到 `discover_models()`。
    fn discover_models_with_headers(
        &self,
        extra_headers: &[(String, String)],
    ) -> BoxFuture<'static, Result<Vec<ModelInfo>, LlmError>> {
        let _ = extra_headers;
        self.discover_models()
    }
}

struct AdapterEntry {
    id: u64,
    provider: String,
    adapter: Arc<dyn LlmAdapter>,
}

pub struct LlmRuntime {
    ctx: Context,
    next_id: AtomicU64,
    adapters: Mutex<Vec<AdapterEntry>>,
    default_provider: Mutex<Option<String>>,
}

impl LlmRuntime {
    /// 适配器插件调用它注册自己。返回的 `Cleanup` 放入 `ctx.effect` 即可随插件卸载自动注销。
    pub fn register_adapter(
        self: &Arc<Self>,
        provider: impl Into<String>,
        adapter: Arc<dyn LlmAdapter>,
    ) -> Result<Cleanup, LlmError> {
        let provider = provider.into();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut list = self.adapters.lock().unwrap();
            if list.iter().any(|e| e.provider == provider) {
                return Err(LlmError::duplicate_provider(&provider));
            }
            list.push(AdapterEntry {
                id,
                provider: provider.clone(),
                adapter,
            });
        }
        self.ctx.emit(EVENT_ADAPTERS_UPDATED, ());

        Ok(self.make_unregister_cleanup(id, provider))
    }

    /// 原子替换（或新增）指定路由的适配器，适用于路由配置热更新。
    pub fn upsert_adapter(
        self: &Arc<Self>,
        provider: impl Into<String>,
        adapter: Arc<dyn LlmAdapter>,
    ) -> Cleanup {
        let provider = provider.into();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut list = self.adapters.lock().unwrap();
            if let Some(entry) = list.iter_mut().find(|e| e.provider == provider) {
                entry.id = id;
                entry.adapter = adapter;
            } else {
                list.push(AdapterEntry {
                    id,
                    provider: provider.clone(),
                    adapter,
                });
            }
        }
        self.ctx.emit(EVENT_ADAPTERS_UPDATED, ());

        self.make_unregister_cleanup(id, provider)
    }

    /// 显式移除指定路由适配器。
    pub fn remove_adapter(&self, provider: &str) -> bool {
        let removed = {
            let mut list = self.adapters.lock().unwrap();
            if let Some(idx) = list.iter().position(|e| e.provider == provider) {
                list.remove(idx);
                true
            } else {
                false
            }
        };
        if removed {
            self.ctx.emit(EVENT_ADAPTERS_UPDATED, ());
        }
        removed
    }

    /// 原子同步指定集合的适配器（先移除再原地更新/追加），只触发一次 `EVENT_ADAPTERS_UPDATED`。
    pub fn sync_adapters(
        self: &Arc<Self>,
        removed: &[String],
        upserts: Vec<(String, Arc<dyn LlmAdapter>)>,
    ) {
        if self.update_adapters(removed, upserts.iter().map(|(id, a)| (id, a)), true) {
            self.ctx.emit(EVENT_ADAPTERS_UPDATED, ());
        }
    }

    /// 恢复路由拥有的快照，包括被其他注册者移除或替换的项。调用者在解锁后广播变更。
    pub fn reconcile_adapters(
        &self,
        removed: &[String],
        desired: &BTreeMap<String, Arc<dyn LlmAdapter>>,
    ) -> bool {
        self.update_adapters(removed, desired.iter(), false)
    }

    fn update_adapters<'a>(
        &self,
        removed: &[String],
        upserts: impl ExactSizeIterator<Item = (&'a String, &'a Arc<dyn LlmAdapter>)> + Clone,
        renew_registration: bool,
    ) -> bool {
        if removed.is_empty() && upserts.len() == 0 {
            return false;
        }
        let mut list = self.adapters.lock().unwrap();
        let before = list.len();
        if !removed.is_empty() {
            let removed: HashSet<_> = removed.iter().map(String::as_str).collect();
            list.retain(|e| !removed.contains(e.provider.as_str()));
        }
        let mut changed = list.len() != before;
        if upserts.len() == 0 {
            return changed;
        }
        let mut positions: HashMap<_, _> =
            upserts.clone().map(|(id, _)| (id.as_str(), None)).collect();
        for (index, entry) in list.iter().enumerate() {
            if let Some(pos) = positions.get_mut(entry.provider.as_str()) {
                *pos = Some(index);
            }
        }
        for (provider, adapter) in upserts {
            let pos = positions
                .get_mut(provider.as_str())
                .expect("indexed all upserts");
            if let Some(i) = *pos {
                let entry = &mut list[i];
                if !renew_registration && Arc::ptr_eq(&entry.adapter, adapter) {
                    continue;
                }
                entry.id = self.next_id.fetch_add(1, Ordering::Relaxed);
                entry.adapter = Arc::clone(adapter);
            } else {
                *pos = Some(list.len());
                list.push(AdapterEntry {
                    id: self.next_id.fetch_add(1, Ordering::Relaxed),
                    provider: provider.clone(),
                    adapter: Arc::clone(adapter),
                });
            }
            changed = true;
        }
        changed
    }

    /// 显式设置默认 provider（`resolve_adapter(None)` 优先选用）；传 `None` 则恢复按注册序回退。
    pub fn set_default_provider(&self, provider: Option<String>) {
        *self.default_provider.lock().unwrap() = provider;
    }

    pub fn default_provider(&self) -> Option<String> {
        self.default_provider.lock().unwrap().clone()
    }

    fn make_unregister_cleanup(self: &Arc<Self>, id: u64, provider: String) -> Cleanup {
        let runtime = Arc::downgrade(self);
        Cleanup::sync(move || {
            if let Some(rt) = runtime.upgrade() {
                let removed = {
                    let mut list = rt.adapters.lock().unwrap();
                    if let Some(idx) = list
                        .iter()
                        .position(|e| e.id == id && e.provider == provider)
                    {
                        list.remove(idx);
                        true
                    } else {
                        false
                    }
                };
                if removed {
                    rt.ctx.emit(EVENT_ADAPTERS_UPDATED, ());
                }
            }
        })
    }

    pub fn providers(&self) -> Vec<String> {
        self.adapters
            .lock()
            .unwrap()
            .iter()
            .map(|e| e.provider.clone())
            .collect()
    }

    pub fn provider_infos(&self) -> Vec<ProviderInfo> {
        let snapshot: Vec<_> = self
            .adapters
            .lock()
            .unwrap()
            .iter()
            .map(|e| (e.provider.clone(), Arc::clone(&e.adapter)))
            .collect();
        snapshot
            .into_iter()
            .map(|(provider, adapter)| {
                adapter.info().unwrap_or_else(|| ProviderInfo {
                    id: provider.clone(),
                    name: provider,
                    protocol: "custom".to_string(),
                    models: Vec::new(),
                })
            })
            .collect()
    }

    fn resolve_adapter(&self, provider: Option<&str>) -> Option<Arc<dyn LlmAdapter>> {
        let pinned_default = if provider.is_none() {
            self.default_provider.lock().unwrap().clone()
        } else {
            None
        };
        let list = self.adapters.lock().unwrap();
        if let Some(target) = provider {
            return list
                .iter()
                .find(|e| e.provider == target)
                .map(|e| Arc::clone(&e.adapter));
        }
        if let Some(ref default_id) = pinned_default
            && let Some(found) = list.iter().find(|e| &e.provider == default_id)
        {
            return Some(Arc::clone(&found.adapter));
        }
        list.first().map(|e| Arc::clone(&e.adapter))
    }

    pub fn discover_models(
        &self,
        provider: Option<&str>,
    ) -> BoxFuture<'static, Result<Vec<ModelInfo>, LlmError>> {
        let Some(adapter) = self.resolve_adapter(provider) else {
            return Box::pin(async { Err(LlmError::no_adapter()) });
        };
        adapter.discover_models()
    }

    pub fn model_route(
        &self,
        provider: Option<&str>,
        model: Option<&str>,
    ) -> Option<ModelRouteInfo> {
        self.resolve_adapter(provider)?.model_route(model)
    }

    fn resolve_stream_adapter(
        &self,
        options: &mut GenerateOptions,
    ) -> Result<Arc<dyn LlmAdapter>, LlmError> {
        let adapter = self
            .resolve_adapter(options.provider.as_deref())
            .ok_or_else(LlmError::no_adapter)?;
        if options.supports_images.is_none()
            && let Some(model) = options.model.as_deref().or_else(|| adapter.default_model())
        {
            options.supports_images = adapter.model_supports_images(model);
        }
        Ok(adapter)
    }

    /// 中间件重试时绕过自身，沿用相同的模型能力判定。
    pub fn stream_direct(&self, mut options: GenerateOptions) -> Result<BoxChunkStream, LlmError> {
        let adapter = self.resolve_stream_adapter(&mut options)?;
        Ok(adapter.stream(options))
    }

    /// 流式调用。外层包了一道 `waterfall("llm/stream")`：
    /// 其他插件可以在这里加重试、日志或改写请求，无需修改核心代码。
    pub fn stream(&self, mut options: GenerateOptions) -> Result<BoxChunkStream, LlmError> {
        let adapter = self.resolve_stream_adapter(&mut options)?;

        Ok(self
            .ctx
            .waterfall(EVENT_LLM_STREAM, options, move |opts| adapter.stream(opts)))
    }
}

impl Service for LlmRuntime {
    type Config = ();

    fn service_name() -> &'static str {
        "llm"
    }

    fn plugin_name() -> &'static str {
        "LlmRuntime"
    }

    fn create(ctx: &Context, _config: Self::Config) -> Result<Arc<Self>, CordisError> {
        Ok(Arc::new(Self {
            ctx: ctx.clone(),
            next_id: AtomicU64::new(1),
            adapters: Mutex::new(Vec::new()),
            default_provider: Mutex::new(None),
        }))
    }
}

/// 为 `cordis::Context` 补充 `ctx.llm()` 扩展方法（对应 TS `declare module`）。
pub trait LlmContextExt {
    fn llm(&self) -> Result<Arc<LlmRuntime>, CordisError>;
}

impl LlmContextExt for Context {
    fn llm(&self) -> Result<Arc<LlmRuntime>, CordisError> {
        self.service::<LlmRuntime>("llm")
    }
}
