use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};

use cordis::{BoxFuture as CordisBoxFuture, Cleanup, Context, CordisError, Service};

use crate::types::{
    RUNTIME_SKILL_RANK, SkillCandidate, SkillCatalogSnapshot, SkillDefinition, SkillLookupOptions,
    SkillProviderObservation, SkillRegistration, SkillSummary, is_skill_name,
};

pub const EVENT_SKILLS_CHANGE: &str = "skills/change";
const DEFAULT_COLLECT_CACHE_MAX: usize = 128;
const MAX_COLLECT_ATTEMPTS: usize = 2;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub enum SkillProviderUpdate {
    Unchanged,
    Listed {
        fingerprint: Option<u64>,
        observation: SkillProviderObservation,
    },
}

#[derive(Debug, Clone, Default)]
pub struct SkillProviderSettings {
    pub custom_skill_dirs: Vec<PathBuf>,
    pub bundled_skill_dir: Option<PathBuf>,
}

pub trait SkillProvider: Send + Sync + 'static {
    fn name(&self) -> &str;

    fn apply_settings(&self, _settings: &SkillProviderSettings) -> bool {
        false
    }

    fn fingerprint(&self, _options: &SkillLookupOptions) -> BoxFuture<'_, Option<u64>> {
        Box::pin(async { None })
    }

    fn list(
        &self,
        options: SkillLookupOptions,
    ) -> BoxFuture<'_, Result<SkillProviderObservation, String>>;

    fn observe(
        &self,
        options: SkillLookupOptions,
        previous: Option<Option<u64>>,
    ) -> BoxFuture<'_, Result<SkillProviderUpdate, String>> {
        Box::pin(async move {
            let fp = self.fingerprint(&options).await;
            if previous == Some(fp) {
                return Ok(SkillProviderUpdate::Unchanged);
            }
            Ok(SkillProviderUpdate::Listed {
                fingerprint: fp,
                observation: self.list(options).await?,
            })
        })
    }

    fn get(
        &self,
        candidate: SkillCandidate,
        options: SkillLookupOptions,
    ) -> BoxFuture<'_, Result<Option<SkillDefinition>, String>>;
}

#[derive(Clone)]
struct RegisteredProvider {
    id: u64,
    order: i64,
    provider: Arc<dyn SkillProvider>,
}

#[derive(Clone)]
struct RuntimeEntry {
    id: u64,
    definition: Arc<SkillDefinition>,
}

#[derive(Clone)]
struct IndexedCandidate {
    candidate: SkillCandidate,
    provider: Option<Arc<dyn SkillProvider>>,
    provider_id: u64,
    provider_order: i64,
    local_order: usize,
    runtime_def: Option<Arc<SkillDefinition>>,
}

struct CatalogData<P, R> {
    providers: Vec<P>,
    runtime_skills: Vec<R>,
}

#[derive(Clone)]
struct CachedEntry<V> {
    revision: u64,
    value: V,
}

struct VersionedCatalog<P, R, K, V> {
    cache_max: usize,
    revision: AtomicU64,
    data: Mutex<CatalogData<P, R>>,
    cache: Mutex<HashMap<K, CachedEntry<V>>>,
}

impl<P, R, K, V> VersionedCatalog<P, R, K, V>
where
    P: Clone,
    R: Clone,
    K: Eq + std::hash::Hash + Clone,
    V: Clone,
{
    fn new(cache_max: usize) -> Self {
        Self {
            cache_max: cache_max.max(1),
            revision: AtomicU64::new(1),
            data: Mutex::new(CatalogData {
                providers: Vec::new(),
                runtime_skills: Vec::new(),
            }),
            cache: Mutex::new(HashMap::new()),
        }
    }

    fn mutate_data<T>(&self, f: impl FnOnce(&mut Vec<P>, &mut Vec<R>) -> (T, bool)) -> (T, bool) {
        let (res, new_rev) = {
            let mut data = self.data.lock().unwrap();
            let guard = &mut *data;
            let (res, changed) = f(&mut guard.providers, &mut guard.runtime_skills);
            let new_rev = if changed {
                Some(self.revision.fetch_add(1, Ordering::Release) + 1)
            } else {
                None
            };
            (res, new_rev)
        };
        if let Some(rev) = new_rev {
            let mut cache = self.cache.lock().unwrap();
            cache.retain(|_, entry| entry.revision >= rev);
            (res, true)
        } else {
            (res, false)
        }
    }

    fn invalidate(&self) {
        let mut cache = self.cache.lock().unwrap();
        self.revision.fetch_add(1, Ordering::Release);
        cache.clear();
    }

    fn try_get_cached(&self, key: &K) -> (u64, Option<V>) {
        let cache = self.cache.lock().unwrap();
        let rev = self.revision.load(Ordering::Acquire);
        let hit = cache
            .get(key)
            .filter(|entry| entry.revision == rev)
            .map(|entry| entry.value.clone());
        (rev, hit)
    }

    fn is_revision_unchanged(&self, rev_before: u64) -> bool {
        self.revision.load(Ordering::Acquire) == rev_before
    }

    fn snapshot_providers(&self) -> Vec<P> {
        self.data.lock().unwrap().providers.clone()
    }

    fn inspect_providers<T>(&self, f: impl FnOnce(&[P]) -> T) -> T {
        f(&self.data.lock().unwrap().providers)
    }

    fn snapshot_runtime(&self) -> Vec<R> {
        self.data.lock().unwrap().runtime_skills.clone()
    }

    fn commit_cache(&self, key: K, rev_snapshot: u64, value: V) -> bool {
        let mut cache = self.cache.lock().unwrap();
        if self.revision.load(Ordering::Acquire) != rev_snapshot {
            return false;
        }
        if !cache.contains_key(&key)
            && cache.len() >= self.cache_max
            && let Some(first_key) = cache.keys().next().cloned()
        {
            cache.remove(&first_key);
        }
        cache.insert(
            key,
            CachedEntry {
                revision: rev_snapshot,
                value,
            },
        );
        true
    }
}

#[derive(Clone)]
struct CachedCollect {
    entries: HashMap<String, IndexedCandidate>,
    providers: HashMap<u64, (Option<u64>, Arc<SkillProviderObservation>)>,
    summaries: Arc<[SkillSummary]>,
    shadowed: Arc<[ShadowedSkill]>,
    filtered_summaries: Arc<[SkillSummary]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowedSkill {
    pub name: String,
    pub winner_source: String,
    pub shadowed_source: String,
}

#[derive(Debug, Clone, Default)]
pub struct SkillRegistryConfig {
    pub collect_cache_max_entries: Option<usize>,
}

pub struct SkillRegistry {
    ctx: Context,
    next_id: AtomicU64,
    catalog_description_max_length: AtomicUsize,
    disabled_skills: Mutex<HashSet<String>>,
    shadowed: Mutex<Vec<ShadowedSkill>>,
    catalog:
        VersionedCatalog<RegisteredProvider, RuntimeEntry, Option<PathBuf>, Arc<CachedCollect>>,
}

impl SkillRegistry {
    pub fn register_provider(
        self: &Arc<Self>,
        provider: Arc<dyn SkillProvider>,
    ) -> Result<Cleanup, String> {
        let name = provider.name().to_string();
        if name == "runtime" {
            return Err("\"runtime\" is reserved for runtime skill registrations".to_string());
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (res, changed) = self.catalog.mutate_data(|providers, _| {
            if providers.iter().any(|p| p.provider.name() == name) {
                return (
                    Err(format!("skill provider \"{name}\" is already registered")),
                    false,
                );
            }
            providers.push(RegisteredProvider {
                id,
                order: id as i64,
                provider,
            });
            (Ok(()), true)
        });
        res?;
        if changed {
            self.ctx.emit(EVENT_SKILLS_CHANGE, ());
        }

        let weak = Arc::downgrade(self);
        Ok(Cleanup::sync(move || {
            if let Some(reg) = weak.upgrade() {
                let (_, changed) = reg.catalog.mutate_data(|providers, _| {
                    let before = providers.len();
                    providers.retain(|p| p.id != id);
                    ((), providers.len() != before)
                });
                if changed {
                    reg.ctx.emit(EVENT_SKILLS_CHANGE, ());
                }
            }
        }))
    }

    pub fn register(self: &Arc<Self>, skill: SkillRegistration) -> Result<Cleanup, String> {
        if !is_skill_name(&skill.name) {
            return Err(format!("invalid skill name \"{}\"", skill.name));
        }
        if skill.description.trim().is_empty() {
            return Err(format!("skill \"{}\" requires a description", skill.name));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let skill_name = skill.name.clone();
        let (inserted, changed) = self.catalog.mutate_data(|_, runtime_skills| {
            if runtime_skills
                .iter()
                .any(|e| e.definition.summary.name == skill_name)
            {
                return (false, false);
            }
            runtime_skills.push(RuntimeEntry {
                id,
                definition: Arc::new(SkillDefinition {
                    summary: SkillSummary {
                        path: skill.path,
                        name: skill.name,
                        description: skill.description,
                        when_to_use: skill.when_to_use,
                        invocation: skill.invocation.unwrap_or_default(),
                        source: skill.source,
                        provider: "runtime".to_string(),
                        resource_base: skill.resource_base,
                    },
                    content: skill.content,
                    metadata: skill.metadata,
                }),
            });
            (true, true)
        });
        if !inserted {
            self.ctx.logger_named("skills").warn(format!(
                "runtime skill \"{skill_name}\" ignored because it is already registered"
            ));
            return Ok(Cleanup::sync(|| {}));
        }
        if changed {
            self.ctx.emit(EVENT_SKILLS_CHANGE, ());
        }

        let weak = Arc::downgrade(self);
        Ok(Cleanup::sync(move || {
            if let Some(reg) = weak.upgrade() {
                let (_, changed) = reg.catalog.mutate_data(|_, runtime_skills| {
                    let before = runtime_skills.len();
                    runtime_skills.retain(|e| e.id != id);
                    ((), runtime_skills.len() != before)
                });
                if changed {
                    reg.ctx.emit(EVENT_SKILLS_CHANGE, ());
                }
            }
        }))
    }

    pub fn invalidate_cache(&self) {
        self.catalog.invalidate();
        self.ctx.emit(EVENT_SKILLS_CHANGE, ());
    }

    pub fn set_catalog_description_max_length(&self, value: usize) {
        self.catalog_description_max_length
            .store(value.max(3), Ordering::Release);
    }

    pub fn set_disabled_skills(&self, names: impl IntoIterator<Item = String>) -> bool {
        let next: HashSet<String> = names
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let changed = {
            let mut slot = self
                .disabled_skills
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *slot == next {
                false
            } else {
                *slot = next;
                true
            }
        };
        if changed {
            self.invalidate_cache();
        }
        changed
    }

    pub fn disabled_skills(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .disabled_skills
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect();
        names.sort();
        names
    }

    pub fn is_disabled(&self, name: &str) -> bool {
        self.disabled_skills
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(name)
    }

    pub fn catalog_description_max_length(&self) -> usize {
        self.catalog_description_max_length.load(Ordering::Acquire)
    }

    pub fn shadowed_skills(&self) -> Vec<ShadowedSkill> {
        self.shadowed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn apply_provider_settings(&self, settings: &SkillProviderSettings) -> bool {
        let providers = self.catalog.snapshot_providers();
        let mut changed = false;
        for reg in providers {
            changed |= reg.provider.apply_settings(settings);
        }
        if changed {
            self.invalidate_cache();
        }
        changed
    }

    async fn collect(&self, options: &SkillLookupOptions) -> (Arc<CachedCollect>, bool) {
        for attempt in 1..=MAX_COLLECT_ATTEMPTS {
            let (rev, cached) = self.catalog.try_get_cached(&options.cwd);
            let providers = self.catalog.snapshot_providers();
            let mut observations = HashMap::new();
            let mut unchanged = cached.is_some();
            let mut complete = true;
            for reg in &providers {
                let old = cached.as_ref().and_then(|c| c.providers.get(&reg.id));
                match reg
                    .provider
                    .observe(options.clone(), old.map(|(fp, _)| *fp))
                    .await
                {
                    Ok(SkillProviderUpdate::Listed {
                        fingerprint: fp,
                        observation: obs,
                    }) => {
                        complete &= obs.complete;
                        observations.insert(reg.id, (fp, Arc::new(obs)));
                        unchanged = false;
                    }
                    Ok(SkillProviderUpdate::Unchanged) if old.is_some() => {
                        observations.insert(reg.id, old.unwrap().clone());
                    }
                    result => {
                        let err = result
                            .err()
                            .unwrap_or_else(|| "missing initial observation".into());
                        self.ctx.logger_named("skills").warn(format!(
                            "skill provider `{}` skipped: {err}",
                            reg.provider.name()
                        ));
                        complete = false;
                        unchanged = false;
                    }
                }
            }
            if unchanged
                && self.catalog.is_revision_unchanged(rev)
                && let Some(hit) = cached
            {
                return (hit, true);
            }
            let mut rt = self.catalog.snapshot_runtime();
            let mut all_candidates = Vec::new();
            rt.sort_by(|a, b| a.definition.summary.name.cmp(&b.definition.summary.name));
            for (idx, entry) in rt.into_iter().enumerate() {
                let def = entry.definition;
                let candidate = SkillCandidate {
                    summary: def.summary.clone(),
                    rank: RUNTIME_SKILL_RANK,
                    locator: Arc::new(()),
                    metadata: def.metadata.clone(),
                };
                all_candidates.push(IndexedCandidate {
                    candidate,
                    provider: None,
                    provider_id: entry.id,
                    provider_order: -1,
                    local_order: idx,
                    runtime_def: Some(def),
                });
            }

            for reg in &providers {
                let Some((_, obs)) = observations.get(&reg.id) else {
                    continue;
                };
                for (idx, candidate) in obs.candidates.iter().enumerate() {
                    if !is_skill_name(&candidate.summary.name)
                        || candidate.summary.description.is_empty()
                    {
                        complete = false;
                        continue;
                    }
                    all_candidates.push(IndexedCandidate {
                        candidate: candidate.clone(),
                        provider: Some(reg.provider.clone()),
                        provider_id: reg.id,
                        provider_order: reg.order,
                        local_order: idx,
                        runtime_def: None,
                    });
                }
            }

            all_candidates.sort_by(|a, b| {
                a.candidate
                    .rank
                    .cmp(&b.candidate.rank)
                    .then_with(|| a.provider_order.cmp(&b.provider_order))
                    .then_with(|| a.local_order.cmp(&b.local_order))
            });

            let mut winners: HashMap<String, IndexedCandidate> = HashMap::new();
            let mut shadowed = Vec::new();
            for entry in all_candidates {
                let name = entry.candidate.summary.name.clone();
                if let Some(winner) = winners.get(&name) {
                    if winner.candidate.summary.path.is_some()
                        && winner.candidate.summary.path == entry.candidate.summary.path
                    {
                        continue;
                    }
                    let winner_source = winner.candidate.summary.source.as_str().to_string();
                    let shadowed_source = entry.candidate.summary.source.as_str().to_string();
                    self.ctx.logger_named("skills").info(format!(
                        "skill \"{name}\" from {shadowed_source} ignored because {winner_source} has higher priority"
                    ));
                    shadowed.push(ShadowedSkill {
                        name,
                        winner_source,
                        shadowed_source,
                    });
                    continue;
                }
                winners.insert(name, entry);
            }

            let mut summaries: Vec<_> = winners
                .values()
                .map(|e| e.candidate.summary.clone())
                .collect();
            summaries.sort_by(|a, b| a.name.cmp(&b.name));
            let summaries: Arc<[SkillSummary]> = summaries.into();
            let disabled = self
                .disabled_skills
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            shadowed.retain(|entry| !disabled.contains(&entry.name));
            *self
                .shadowed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = shadowed.clone();
            let filtered_summaries = if disabled.is_empty() {
                summaries.clone()
            } else {
                summaries
                    .iter()
                    .filter(|s| !disabled.contains(&s.name))
                    .cloned()
                    .collect()
            };
            let collected = Arc::new(CachedCollect {
                entries: winners,
                providers: observations,
                summaries,
                filtered_summaries,
                shadowed: shadowed.into(),
            });
            let current = if complete {
                self.catalog
                    .commit_cache(options.cwd.clone(), rev, collected.clone())
            } else {
                self.catalog.is_revision_unchanged(rev)
            };
            if current || attempt == MAX_COLLECT_ATTEMPTS {
                return (collected, complete && current);
            }
        }
        unreachable!()
    }

    pub(crate) async fn shared_summaries(
        &self,
        options: &SkillLookupOptions,
    ) -> (Arc<[SkillSummary]>, bool) {
        let (collected, complete) = self.collect(options).await;
        (collected.filtered_summaries.clone(), complete)
    }

    pub async fn all_summaries(&self, options: SkillLookupOptions) -> Vec<SkillSummary> {
        let (collected, _) = self.collect(&options).await;
        collected.summaries.to_vec()
    }

    pub async fn snapshot(&self, options: SkillLookupOptions) -> SkillCatalogSnapshot {
        let (skills, complete) = self.shared_summaries(&options).await;
        SkillCatalogSnapshot {
            skills: skills.to_vec(),
            complete,
        }
    }

    pub async fn list(&self, options: SkillLookupOptions) -> Vec<SkillSummary> {
        self.snapshot(options).await.skills
    }

    pub async fn list_with_shadowed(
        &self,
        options: SkillLookupOptions,
    ) -> (Vec<SkillSummary>, Vec<ShadowedSkill>) {
        let (collected, _) = self.collect(&options).await;
        (
            collected.filtered_summaries.to_vec(),
            collected.shadowed.to_vec(),
        )
    }

    pub async fn get(
        &self,
        name: &str,
        options: SkillLookupOptions,
    ) -> Result<Option<SkillDefinition>, String> {
        if !is_skill_name(name) || self.is_disabled(name) {
            return Ok(None);
        }
        let (entries, _) = self.collect(&options).await;
        let Some(matched) = entries.entries.get(name) else {
            return Ok(None);
        };
        if options.cancel.is_cancelled() {
            return Err("skill load cancelled".to_string());
        }
        if let Some(def) = &matched.runtime_def {
            return Ok(Some((**def).clone()));
        }
        let Some(provider) = &matched.provider else {
            return Ok(None);
        };
        let loaded = provider.get(matched.candidate.clone(), options).await?;
        let Some(def) = loaded else {
            return Ok(None);
        };
        if def.summary.name != name {
            let still_live = self.catalog.inspect_providers(|providers| {
                providers.iter().any(|p| p.id == matched.provider_id)
            });
            if still_live {
                self.invalidate_cache();
            }
            return Ok(None);
        }
        Ok(Some(def))
    }
}

impl Service for SkillRegistry {
    type Config = SkillRegistryConfig;

    fn service_name() -> &'static str {
        "skills"
    }

    fn plugin_name() -> &'static str {
        "SkillRegistry"
    }

    fn create(ctx: &Context, config: Self::Config) -> Result<Arc<Self>, CordisError> {
        let cache_max = config
            .collect_cache_max_entries
            .unwrap_or(DEFAULT_COLLECT_CACHE_MAX)
            .max(1);
        Ok(Arc::new(Self {
            ctx: ctx.clone(),
            next_id: AtomicU64::new(1),
            catalog_description_max_length: AtomicUsize::new(
                crate::plugin::DEFAULT_CATALOG_DESCRIPTION_MAX_LENGTH,
            ),
            disabled_skills: Mutex::new(HashSet::new()),
            shadowed: Mutex::new(Vec::new()),
            catalog: VersionedCatalog::new(cache_max),
        }))
    }

    fn init(self: Arc<Self>, _ctx: &Context) -> CordisBoxFuture<'static, Result<(), CordisError>> {
        Box::pin(async { Ok(()) })
    }
}

pub trait SkillsContextExt {
    fn skills(&self) -> Result<Arc<SkillRegistry>, CordisError>;
}

impl SkillsContextExt for Context {
    fn skills(&self) -> Result<Arc<SkillRegistry>, CordisError> {
        self.service::<SkillRegistry>("skills")
    }
}
