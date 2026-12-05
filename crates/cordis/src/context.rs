//! Context：插件看到的「世界」（对应 `packages/cordis/src/context.ts`）。
//!
//! 根 `Context` 创建内置的四个服务（`logger` / `fiber` / `reflect` / `registry` / `events`），
//! 每个插件拿到一个绑定了自己 `Fiber` 的子 `Context`。

use std::any::Any;
use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex};

use crate::events::{AggregateError, EventOptions, EventsService, Next};
use crate::fiber::{Cleanup, CordisError, DisposableHandle, Fiber, FiberState};
use crate::logger::Logger;
use crate::reflect::ReflectService;
use crate::registry::{Inject, IntoPluginReturn, Plugin, PluginDef, RegistryService};
use crate::utils::BoxError;

pub(crate) type RealmMap = BTreeMap<String, String>;

pub(crate) struct RootContext {
    pub(crate) logger: Logger,
    pub(crate) reflect: Arc<ReflectService>,
    pub(crate) registry: Arc<RegistryService>,
    pub(crate) events: Arc<EventsService>,
    pub(crate) root_fiber: Fiber,
}

/// 插件上下文：轻量可 `Clone`，每个插件持有指向自己 `Fiber` 的子 `Context`。
#[derive(Clone)]
pub struct Context {
    root: Arc<RootContext>,
    fiber: Fiber,
    realms: Arc<RealmMap>,
}

impl Default for Context {
    fn default() -> Self {
        Self::new()
    }
}

impl Context {
    /// 创建根 `Context`，初始化四个内置服务与根 `Fiber`。
    pub fn new() -> Self {
        let root = Arc::new_cyclic(|weak| RootContext {
            logger: Logger::default(),
            reflect: Arc::new(ReflectService::new(weak.clone())),
            registry: Arc::new(RegistryService::new()),
            events: Arc::new(EventsService::new()),
            root_fiber: Fiber::new_root(weak.clone()),
        });
        let fiber = root.root_fiber.clone();
        Self {
            root,
            fiber,
            realms: Arc::new(BTreeMap::new()),
        }
    }

    pub(crate) fn from_parts(root: Arc<RootContext>, fiber: Fiber, realms: Arc<RealmMap>) -> Self {
        Self {
            root,
            fiber,
            realms,
        }
    }

    pub(crate) fn root_arc(&self) -> Arc<RootContext> {
        Arc::clone(&self.root)
    }

    pub(crate) fn realms_arc(&self) -> Arc<RealmMap> {
        Arc::clone(&self.realms)
    }

    /// 根 `Context`。
    pub fn root(&self) -> Self {
        Self {
            root: Arc::clone(&self.root),
            fiber: self.root.root_fiber.clone(),
            realms: Arc::new(BTreeMap::new()),
        }
    }

    /// 派生绑定指定 `Fiber` 的子 `Context`（对应 `ctx.extend({ fiber })`）。
    pub fn extend(&self, fiber: Fiber) -> Self {
        Self {
            root: Arc::clone(&self.root),
            fiber,
            realms: Arc::clone(&self.realms),
        }
    }

    /// 为指定服务名创建隔离域子上下文（对应 `ctx.isolate(name, realm)`）。
    pub fn isolate(&self, service_name: impl Into<String>, realm: impl Into<String>) -> Self {
        let mut next = (*self.realms).clone();
        next.insert(service_name.into(), realm.into());
        Self {
            root: Arc::clone(&self.root),
            fiber: self.fiber.clone(),
            realms: Arc::new(next),
        }
    }

    /// 查询当前上下文对某服务名的隔离域标签（未隔离时返回 `None`）。
    pub fn realm_of(&self, service_name: &str) -> Option<&str> {
        self.realms.get(service_name).map(String::as_str)
    }

    /// 创建轻量命名子 `Fiber` 作用域，便于在退出时通过 `scope.dispose().await` 整批撤销其下所有订阅与插件。
    pub fn try_scope(&self, name: impl Into<String>) -> Result<Fiber, CordisError> {
        self.try_plugin(PluginDef::<()>::sync(name, |_, ()| ()), ())
    }

    /// 创建轻量命名子 `Fiber` 作用域（不可用时 panic）。
    pub fn scope(&self, name: impl Into<String>) -> Fiber {
        self.try_scope(name)
            .expect("cannot create child scope on inactive context")
    }

    /// 等待给定服务名列表在当前隔离域下全部进入 `ACTIVE`。
    pub async fn wait_services_ready(&self, services: &[&str]) -> Result<(), CordisError> {
        if services.is_empty() {
            return Ok(());
        }
        let all_ready = services.iter().all(|name| {
            self.root
                .reflect
                .get_impl_in_realm(name, self.realm_of(name), true)
                .is_some()
        });
        if all_ready {
            return Ok(());
        }

        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let tx = Arc::new(Mutex::new(Some(tx)));
        let deps: Vec<&str> = services.to_vec();
        let probe = self.try_inject(deps, move |_| {
            let tx = Arc::clone(&tx);
            async move {
                if let Some(sender) = tx.lock().unwrap().take() {
                    let _ = sender.send(());
                }
                Ok::<_, CordisError>(())
            }
        })?;

        // 防止外层 `tokio::time::timeout` 取消 future 时探针 Fiber 泄漏留在注册表。
        struct ProbeGuard(Option<Fiber>);
        impl Drop for ProbeGuard {
            fn drop(&mut self) {
                if let Some(fiber) = self.0.take() {
                    drop(fiber.dispose());
                }
            }
        }
        let mut guard = ProbeGuard(Some(probe));

        let res = rx.await.map_err(|_| CordisError::InactiveEffect);
        if let Some(probe) = guard.0.take() {
            probe.dispose().await;
        }
        res
    }

    /// 迭代等待注册表中所有处于 `Loading` / `Unloading` 的 Fiber 收敛至稳定态。
    pub async fn wait_all_settled(&self) {
        let mut seen = HashSet::new();
        loop {
            let mut waited = false;
            for fiber in self
                .root
                .registry
                .values()
                .into_iter()
                .flat_map(|rt| rt.fibers())
            {
                let is_new = fiber.uid().is_some_and(|uid| seen.insert(uid));
                if is_new || matches!(fiber.state(), FiberState::Loading | FiberState::Unloading) {
                    let _ = fiber.wait_settled().await;
                    waited = true;
                }
            }
            if !waited {
                break;
            }
        }
    }

    pub fn fiber(&self) -> &Fiber {
        &self.fiber
    }

    pub fn events(&self) -> &Arc<EventsService> {
        &self.root.events
    }

    pub fn reflect(&self) -> &Arc<ReflectService> {
        &self.root.reflect
    }

    pub fn registry(&self) -> &Arc<RegistryService> {
        &self.root.registry
    }

    pub fn logger(&self) -> &Logger {
        &self.root.logger
    }

    /// 创建命名子日志器（对应 JS 版 `ctx.logger('name')`）。
    pub fn logger_named(&self, name: impl Into<String>) -> Logger {
        self.root.logger.child(name)
    }

    /// 挂载插件（若当前 Context 未激活则返回 `Err(CordisError::InactiveEffect)`）。
    pub fn try_plugin<P: Plugin>(
        &self,
        plugin: P,
        config: P::Config,
    ) -> Result<Fiber, CordisError> {
        self.root.registry.plugin(self, plugin, config)
    }

    /// 挂载插件（对应 `ctx.plugin(plugin, config)`）。
    pub fn plugin<P: Plugin>(&self, plugin: P, config: P::Config) -> Fiber {
        self.try_plugin(plugin, config)
            .expect("cannot mount plugin on inactive context")
    }

    /// 声明依赖并在依赖到齐后执行 `callback`（匿名子插件）。
    pub fn try_inject<F, Fut, R>(
        &self,
        deps: impl Into<Inject>,
        callback: F,
    ) -> Result<Fiber, CordisError>
    where
        F: Fn(Context) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: IntoPluginReturn + 'static,
    {
        self.root.registry.inject(self, deps, callback)
    }

    /// 声明依赖并在依赖到齐后执行 `callback`（对应 `ctx.inject(deps, cb)`）。
    pub fn inject<F, Fut, R>(&self, deps: impl Into<Inject>, callback: F) -> Fiber
    where
        F: Fn(Context) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = R> + Send + 'static,
        R: IntoPluginReturn + 'static,
    {
        self.try_inject(deps, callback)
            .expect("cannot register inject on inactive context")
    }

    /// 提供服务（以 `Arc<T>` 形式注册，卸载时自动下线）。
    pub fn provide<T: Send + Sync + 'static>(
        &self,
        name: impl Into<String>,
        value: Arc<T>,
    ) -> Result<DisposableHandle, CordisError> {
        self.root.reflect.provide(self, name, value)
    }

    /// 提供值类型服务（自动包裹为 `Arc::new(value)`）。
    pub fn provide_value<T: Send + Sync + 'static>(
        &self,
        name: impl Into<String>,
        value: T,
    ) -> Result<DisposableHandle, CordisError> {
        self.provide(name, Arc::new(value))
    }

    /// 按名字取服务（无需 `inject`，取不到或未激活返回 `None`，遵循当前隔离域）。适合可选依赖。
    pub fn get<T: Send + Sync + 'static>(&self, name: &str) -> Option<Arc<T>> {
        self.root
            .reflect
            .get_in_realm(name, self.realm_of(name), true)
    }

    /// 按 `ctx.xxx` 规则读取已注入的服务：
    /// 没声明 `inject` 返回 `MissingInject`，尚未就绪返回 `InactiveService`。
    pub fn service<T: Send + Sync + 'static>(&self, name: &str) -> Result<Arc<T>, CordisError> {
        self.root.reflect.resolve_for_ctx(self, name)
    }

    /// 注册同步副作用。
    pub fn effect<E, F>(
        &self,
        label: impl Into<String>,
        execute: F,
    ) -> Result<DisposableHandle, CordisError>
    where
        E: Into<BoxError>,
        F: FnOnce() -> Result<Option<Cleanup>, E>,
    {
        self.fiber.effect(label, execute)
    }

    /// 注册异步副作用。
    pub fn effect_async<E, Fut, F>(
        &self,
        label: impl Into<String>,
        execute: F,
    ) -> Result<DisposableHandle, CordisError>
    where
        E: Into<BoxError>,
        Fut: Future<Output = Result<Option<Cleanup>, E>> + Send + 'static,
        F: FnOnce() -> Fut,
    {
        self.fiber.effect_async(label, execute)
    }

    pub fn on<P, F>(
        &self,
        name: impl Into<String>,
        listener: F,
    ) -> Result<DisposableHandle, CordisError>
    where
        P: 'static,
        F: Fn(&P) + Send + Sync + 'static,
    {
        self.root
            .events
            .on(self, name, listener, EventOptions::default())
    }

    pub fn on_with<P, F>(
        &self,
        name: impl Into<String>,
        listener: F,
        options: EventOptions,
    ) -> Result<DisposableHandle, CordisError>
    where
        P: 'static,
        F: Fn(&P) + Send + Sync + 'static,
    {
        self.root.events.on(self, name, listener, options)
    }

    pub fn on_signal<F>(
        &self,
        name: impl Into<String>,
        listener: F,
    ) -> Result<DisposableHandle, CordisError>
    where
        F: Fn() + Send + Sync + 'static,
    {
        self.root
            .events
            .on_signal(self, name, listener, EventOptions::default())
    }

    pub fn on_bail<P, R, F>(
        &self,
        name: impl Into<String>,
        listener: F,
    ) -> Result<DisposableHandle, CordisError>
    where
        P: 'static,
        R: Send + 'static,
        F: Fn(&P) -> Option<R> + Send + Sync + 'static,
    {
        self.root
            .events
            .on_bail(self, name, listener, EventOptions::default())
    }

    pub fn on_serial<P, R, Fut, F>(
        &self,
        name: impl Into<String>,
        listener: F,
    ) -> Result<DisposableHandle, CordisError>
    where
        P: Clone + Send + Sync + 'static,
        R: Send + 'static,
        Fut: Future<Output = Option<R>> + Send + 'static,
        F: Fn(P) -> Fut + Send + Sync + 'static,
    {
        self.root
            .events
            .on_serial(self, name, listener, EventOptions::default())
    }

    pub fn on_serial_with<P, R, Fut, F>(
        &self,
        name: impl Into<String>,
        listener: F,
        options: EventOptions,
    ) -> Result<DisposableHandle, CordisError>
    where
        P: Clone + Send + Sync + 'static,
        R: Send + 'static,
        Fut: Future<Output = Option<R>> + Send + 'static,
        F: Fn(P) -> Fut + Send + Sync + 'static,
    {
        self.root.events.on_serial(self, name, listener, options)
    }

    pub fn on_parallel<P, E, Fut, F>(
        &self,
        name: impl Into<String>,
        listener: F,
    ) -> Result<DisposableHandle, CordisError>
    where
        P: Clone + Send + Sync + 'static,
        E: Into<BoxError>,
        Fut: Future<Output = Result<(), E>> + Send + 'static,
        F: Fn(P) -> Fut + Send + Sync + 'static,
    {
        self.root
            .events
            .on_parallel(self, name, listener, EventOptions::default())
    }

    pub fn on_waterfall<I, O, F>(
        &self,
        name: impl Into<String>,
        listener: F,
    ) -> Result<DisposableHandle, CordisError>
    where
        I: Send + 'static,
        O: Send + 'static,
        F: Fn(I, Next<I, O>) -> O + Send + Sync + 'static,
    {
        self.root
            .events
            .on_waterfall(self, name, listener, EventOptions::default())
    }

    pub fn on_waterfall_with<I, O, F>(
        &self,
        name: impl Into<String>,
        listener: F,
        options: EventOptions,
    ) -> Result<DisposableHandle, CordisError>
    where
        I: Send + 'static,
        O: Send + 'static,
        F: Fn(I, Next<I, O>) -> O + Send + Sync + 'static,
    {
        self.root.events.on_waterfall(self, name, listener, options)
    }

    pub fn emit<P: Any>(&self, name: &str, payload: P) {
        self.root.events.emit(name, payload);
    }

    pub fn bail<P: Any, R: 'static>(&self, name: &str, payload: P) -> Option<R> {
        self.root.events.bail(name, payload)
    }

    pub async fn serial<P: Any, R: 'static>(&self, name: &str, payload: P) -> Option<R> {
        self.root.events.serial(name, payload).await
    }

    pub async fn parallel<P: Any>(&self, name: &str, payload: P) -> Result<(), AggregateError> {
        self.root.events.parallel(name, payload).await
    }

    pub fn waterfall<I, O, F>(&self, name: &str, input: I, inner: F) -> O
    where
        I: Send + 'static,
        O: Send + 'static,
        F: FnOnce(I) -> O + Send + 'static,
    {
        self.root.events.waterfall(name, input, inner)
    }
}
