use std::collections::{BTreeMap, HashMap, HashSet};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use cordis::{BoxFuture, Cleanup, Context, CordisError, Service};
use futures::Stream;

use crate::types::{CacheRetention, GenerateOptions, ModelInfo, ProviderInfo, StreamChunk};
use mizar_llm_types::{LlmError, ToolChoice};

pub const EVENT_ADAPTERS_UPDATED: &str = "llm/adapters-updated";
pub const EVENT_LLM_STREAM: &str = "llm/stream";

pub type BoxChunkStream = Pin<Box<dyn Stream<Item = Result<StreamChunk, LlmError>> + Send>>;

pub struct ModelRouteInfo {
    pub protocol: String,
    pub model: Option<ModelInfo>,
    pub default_cache_retention: Option<CacheRetention>,
}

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

pub trait LlmAdapter: Send + Sync + 'static {
    fn stream(&self, options: GenerateOptions) -> BoxChunkStream;

    fn default_model(&self) -> Option<&str> {
        None
    }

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

    fn discover_models(&self) -> BoxFuture<'static, Result<Vec<ModelInfo>, LlmError>> {
        let models = self.info().map(|i| i.models).unwrap_or_default();
        Box::pin(async move { Ok(models) })
    }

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

    pub fn remove_adapter(&self, provider: &str) -> bool {
        self.remove_adapter_if(|e| e.provider == provider)
    }

    fn remove_adapter_if(&self, pred: impl Fn(&AdapterEntry) -> bool) -> bool {
        let removed = {
            let mut list = self.adapters.lock().unwrap();
            if let Some(idx) = list.iter().position(pred) {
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

    pub fn sync_adapters(
        self: &Arc<Self>,
        removed: &[String],
        upserts: Vec<(String, Arc<dyn LlmAdapter>)>,
    ) {
        if self.update_adapters(removed, upserts.iter().map(|(id, a)| (id, a)), true) {
            self.ctx.emit(EVENT_ADAPTERS_UPDATED, ());
        }
    }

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
                rt.remove_adapter_if(|e| e.id == id && e.provider == provider);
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

    pub fn default_model(&self, provider: Option<&str>) -> Option<String> {
        self.resolve_adapter(provider)?
            .default_model()
            .map(ToOwned::to_owned)
    }

    pub fn is_model_live(&self, provider: &str, model: Option<&str>) -> bool {
        let Some(adapter) = self.resolve_adapter(Some(provider)) else {
            return false;
        };
        let Some(target) = model else {
            return true;
        };
        if adapter.default_model() == Some(target) {
            return true;
        }
        let Some(info) = adapter.info() else {
            return true;
        };
        info.models.is_empty() || info.models.iter().any(|mi| mi.id == target)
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

    pub fn stream_direct(&self, mut options: GenerateOptions) -> Result<BoxChunkStream, LlmError> {
        validate_request_options(&options)?;
        let adapter = self.resolve_stream_adapter(&mut options)?;
        Ok(adapter.stream(options))
    }

    pub fn stream(&self, mut options: GenerateOptions) -> Result<BoxChunkStream, LlmError> {
        let adapter = self.resolve_stream_adapter(&mut options)?;

        Ok(self
            .ctx
            .waterfall(EVENT_LLM_STREAM, options, move |opts| -> BoxChunkStream {
                if let Err(err) = validate_request_options(&opts) {
                    return Box::pin(futures::stream::once(async move { Err(err) }));
                }
                adapter.stream(opts)
            }))
    }
}

fn validate_request_options(options: &GenerateOptions) -> Result<(), LlmError> {
    if let Some(ToolChoice::Named(name)) = &options.tool_choice
        && !options.tools.iter().any(|tool| tool.name == *name)
    {
        return Err(LlmError::invalid_request(format!(
            "tool_choice requires tool \"{name}\", which is not declared in this request"
        )));
    }
    Ok(())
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

pub trait LlmContextExt {
    fn llm(&self) -> Result<Arc<LlmRuntime>, CordisError>;
}

impl LlmContextExt for Context {
    fn llm(&self) -> Result<Arc<LlmRuntime>, CordisError> {
        self.service::<LlmRuntime>("llm")
    }
}
