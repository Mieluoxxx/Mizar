use std::any::Any;
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use futures::future::join_all;

use crate::context::Context;
use crate::fiber::{CordisError, DisposableHandle, Fiber, FiberState};
use crate::utils::{BoxError, BoxFuture};

pub const INTERNAL_PLUGIN: &str = "internal/plugin";
pub const INTERNAL_STATUS: &str = "internal/status";
pub const INTERNAL_SERVICE: &str = "internal/service";
pub const INTERNAL_DISPATCH: &str = "internal/dispatch";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchMode {
    Emit,
    Parallel,
    Serial,
    Bail,
    Waterfall,
}

#[derive(Clone)]
pub struct InternalPluginEvent {
    pub fiber: Fiber,
}

#[derive(Clone)]
pub struct InternalStatusEvent {
    pub fiber: Fiber,
    pub old_state: FiberState,
    pub new_state: FiberState,
}

#[derive(Debug, Clone)]
pub struct InternalServiceEvent {
    pub name: String,
    pub available: bool,
}

#[derive(Debug, Clone)]
pub struct InternalDispatchEvent {
    pub mode: DispatchMode,
    pub name: String,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct EventOptions {
    pub prepend: bool,
    pub priority: i32,
}

#[derive(Debug)]
pub struct AggregateError {
    pub errors: Vec<BoxError>,
}

impl fmt::Display for AggregateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AggregateError({} errors):", self.errors.len())?;
        for err in &self.errors {
            write!(f, "\n  - {err}")?;
        }
        Ok(())
    }
}

impl std::error::Error for AggregateError {}

pub struct Next<I, O> {
    func: Box<dyn FnOnce(I) -> O + Send>,
}

impl<I, O> Next<I, O> {
    pub fn new(func: impl FnOnce(I) -> O + Send + 'static) -> Self {
        Self {
            func: Box::new(func),
        }
    }

    pub fn call(self, input: I) -> O {
        (self.func)(input)
    }
}

type DynAnySend = Box<dyn Any + Send>;
type DynNextFn = Box<dyn FnOnce(DynAnySend) -> DynAnySend + Send>;

type SyncEmitFn = Arc<dyn Fn(&dyn Any) + Send + Sync>;
type SyncSignalFn = Arc<dyn Fn() + Send + Sync>;
type SyncBailFn = Arc<dyn Fn(&dyn Any) -> Option<DynAnySend> + Send + Sync>;
type AsyncSerialFn = Arc<dyn Fn(&dyn Any) -> BoxFuture<'static, Option<DynAnySend>> + Send + Sync>;
type AsyncParallelFn =
    Arc<dyn Fn(&dyn Any) -> BoxFuture<'static, Result<(), BoxError>> + Send + Sync>;
type WaterfallFn = Arc<dyn Fn(DynAnySend, DynNextFn) -> DynAnySend + Send + Sync>;

#[derive(Clone)]
pub(crate) enum HookKind {
    Emit(SyncEmitFn),
    EmitSignal(SyncSignalFn),
    Bail(SyncBailFn),
    Serial(AsyncSerialFn),
    Parallel(AsyncParallelFn),
    Waterfall(WaterfallFn),
}

#[derive(Clone)]
struct HookEntry {
    id: u64,
    priority: i32,
    kind: HookKind,
}

pub struct EventsService {
    next_id: AtomicU64,
    hooks: RwLock<HashMap<String, Arc<[HookEntry]>>>,
    has_internal_dispatch: AtomicBool,
}

impl Default for EventsService {
    fn default() -> Self {
        Self::new()
    }
}

impl EventsService {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            hooks: RwLock::new(HashMap::new()),
            has_internal_dispatch: AtomicBool::new(false),
        }
    }

    fn dispatch(&self, mode: DispatchMode, name: &str) -> Option<Arc<[HookEntry]>> {
        if self.has_internal_dispatch.load(Ordering::Acquire) && !name.starts_with("internal/") {
            self.emit(
                INTERNAL_DISPATCH,
                InternalDispatchEvent {
                    mode,
                    name: name.to_string(),
                },
            );
        }
        self.hooks.read().unwrap().get(name).cloned()
    }

    pub fn emit<P: Any>(&self, name: &str, payload: P) {
        let any: &dyn Any = &payload;
        let hooks = self.dispatch(DispatchMode::Emit, name);
        for entry in hooks.as_deref().unwrap_or_default() {
            match &entry.kind {
                HookKind::Emit(cb) => cb(any),
                HookKind::EmitSignal(cb) => cb(),
                _ => {}
            }
        }
    }

    pub fn bail<P: Any, R: 'static>(&self, name: &str, payload: P) -> Option<R> {
        let any: &dyn Any = &payload;
        let hooks = self.dispatch(DispatchMode::Bail, name);
        for entry in hooks.as_deref().unwrap_or_default() {
            if let HookKind::Bail(cb) = &entry.kind
                && let Some(boxed) = cb(any)
            {
                let res = *boxed
                    .downcast::<R>()
                    .expect("bail listener return type mismatch");
                return Some(res);
            }
        }
        None
    }

    pub async fn serial<P: Any, R: 'static>(&self, name: &str, payload: P) -> Option<R> {
        let futs: Vec<_> = {
            let any: &dyn Any = &payload;
            self.dispatch(DispatchMode::Serial, name)
                .as_deref()
                .unwrap_or_default()
                .iter()
                .filter_map(|entry| match &entry.kind {
                    HookKind::Serial(cb) => Some(cb(any)),
                    _ => None,
                })
                .collect()
        };
        for fut in futs {
            if let Some(boxed) = fut.await {
                let res = *boxed
                    .downcast::<R>()
                    .expect("serial listener return type mismatch");
                return Some(res);
            }
        }
        None
    }

    pub async fn parallel<P: Any>(&self, name: &str, payload: P) -> Result<(), AggregateError> {
        let futs: Vec<_> = {
            let any: &dyn Any = &payload;
            self.dispatch(DispatchMode::Parallel, name)
                .as_deref()
                .unwrap_or_default()
                .iter()
                .filter_map(|entry| match &entry.kind {
                    HookKind::Parallel(cb) => Some(cb(any)),
                    _ => None,
                })
                .collect()
        };
        let results = join_all(futs).await;
        let errors: Vec<BoxError> = results.into_iter().filter_map(Result::err).collect();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(AggregateError { errors })
        }
    }

    pub fn waterfall<I, O, F>(&self, name: &str, input: I, inner: F) -> O
    where
        I: Send + 'static,
        O: Send + 'static,
        F: FnOnce(I) -> O + Send + 'static,
    {
        let snapshot = self.dispatch(DispatchMode::Waterfall, name);
        let mut hooks = snapshot
            .as_deref()
            .unwrap_or_default()
            .iter()
            .rev()
            .filter_map(|entry| match &entry.kind {
                HookKind::Waterfall(cb) => Some(cb),
                _ => None,
            })
            .peekable();
        if hooks.peek().is_none() {
            return inner(input);
        }

        let event_name = name.to_string();
        let event_name_in = event_name.clone();
        let mut current: DynNextFn = Box::new(move |boxed: DynAnySend| {
            let typed = downcast_waterfall::<I>(boxed, "input", &event_name_in);
            Box::new(inner(typed))
        });

        for cb in hooks {
            let cb = Arc::clone(cb);
            let next = current;
            current = Box::new(move |boxed: DynAnySend| cb(boxed, next));
        }

        downcast_waterfall::<O>(current(Box::new(input)), "output", &event_name)
    }

    pub(crate) fn register_hook(
        self: &Arc<Self>,
        ctx: &Context,
        name: impl Into<String>,
        options: EventOptions,
        kind: HookKind,
    ) -> Result<DisposableHandle, CordisError> {
        let name = name.into();
        let events = Arc::clone(self);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let label = format!("ctx.on({name:?})");

        ctx.fiber().effect(&label, move || {
            {
                let mut hooks = events.hooks.write().unwrap();
                let mut list = hooks
                    .get(&name)
                    .map_or_else(Vec::new, |entries| entries.to_vec());
                let entry = HookEntry {
                    id,
                    priority: options.priority,
                    kind,
                };
                let insert_idx = list
                    .iter()
                    .position(|e| {
                        if options.prepend {
                            e.priority >= options.priority
                        } else {
                            e.priority > options.priority
                        }
                    })
                    .unwrap_or(list.len());
                list.insert(insert_idx, entry);
                hooks.insert(name.clone(), list.into());
                if name == INTERNAL_DISPATCH {
                    events.has_internal_dispatch.store(true, Ordering::Release);
                }
            }
            let events_cleanup = Arc::clone(&events);
            Ok::<_, CordisError>(Some(crate::fiber::Cleanup::sync(move || {
                let mut hooks = events_cleanup.hooks.write().unwrap();
                if let Some(list) = hooks.get_mut(&name) {
                    if list.len() == 1 && list[0].id == id {
                        hooks.remove(&name);
                        if name == INTERNAL_DISPATCH {
                            events_cleanup
                                .has_internal_dispatch
                                .store(false, Ordering::Release);
                        }
                    } else {
                        *list = list
                            .iter()
                            .filter(|entry| entry.id != id)
                            .cloned()
                            .collect();
                    }
                }
            })))
        })
    }

    pub fn on<P, F>(
        self: &Arc<Self>,
        ctx: &Context,
        name: impl Into<String>,
        listener: F,
        options: EventOptions,
    ) -> Result<DisposableHandle, CordisError>
    where
        P: 'static,
        F: Fn(&P) + Send + Sync + 'static,
    {
        let cb: SyncEmitFn = Arc::new(move |any: &dyn Any| {
            if let Some(payload) = any.downcast_ref::<P>() {
                listener(payload);
            }
        });
        self.register_hook(ctx, name, options, HookKind::Emit(cb))
    }

    pub fn on_signal<F>(
        self: &Arc<Self>,
        ctx: &Context,
        name: impl Into<String>,
        listener: F,
        options: EventOptions,
    ) -> Result<DisposableHandle, CordisError>
    where
        F: Fn() + Send + Sync + 'static,
    {
        let cb: SyncSignalFn = Arc::new(listener);
        self.register_hook(ctx, name, options, HookKind::EmitSignal(cb))
    }

    pub fn on_bail<P, R, F>(
        self: &Arc<Self>,
        ctx: &Context,
        name: impl Into<String>,
        listener: F,
        options: EventOptions,
    ) -> Result<DisposableHandle, CordisError>
    where
        P: 'static,
        R: Send + 'static,
        F: Fn(&P) -> Option<R> + Send + Sync + 'static,
    {
        let cb: SyncBailFn = Arc::new(move |any: &dyn Any| {
            let payload = any.downcast_ref::<P>()?;
            listener(payload).map(|r| Box::new(r) as DynAnySend)
        });
        self.register_hook(ctx, name, options, HookKind::Bail(cb))
    }

    pub fn on_serial<P, R, Fut, F>(
        self: &Arc<Self>,
        ctx: &Context,
        name: impl Into<String>,
        listener: F,
        options: EventOptions,
    ) -> Result<DisposableHandle, CordisError>
    where
        P: Clone + Send + Sync + 'static,
        R: Send + 'static,
        Fut: std::future::Future<Output = Option<R>> + Send + 'static,
        F: Fn(P) -> Fut + Send + Sync + 'static,
    {
        let cb: AsyncSerialFn = Arc::new(move |any: &dyn Any| {
            if let Some(payload) = any.downcast_ref::<P>() {
                let fut = listener(payload.clone());
                Box::pin(async move { fut.await.map(|r| Box::new(r) as DynAnySend) })
            } else {
                Box::pin(async { None })
            }
        });
        self.register_hook(ctx, name, options, HookKind::Serial(cb))
    }

    pub fn on_parallel<P, E, Fut, F>(
        self: &Arc<Self>,
        ctx: &Context,
        name: impl Into<String>,
        listener: F,
        options: EventOptions,
    ) -> Result<DisposableHandle, CordisError>
    where
        P: Clone + Send + Sync + 'static,
        E: Into<BoxError>,
        Fut: std::future::Future<Output = Result<(), E>> + Send + 'static,
        F: Fn(P) -> Fut + Send + Sync + 'static,
    {
        let cb: AsyncParallelFn = Arc::new(move |any: &dyn Any| {
            if let Some(payload) = any.downcast_ref::<P>() {
                let fut = listener(payload.clone());
                Box::pin(async move { fut.await.map_err(Into::into) })
            } else {
                Box::pin(async { Ok(()) })
            }
        });
        self.register_hook(ctx, name, options, HookKind::Parallel(cb))
    }

    pub fn on_waterfall<I, O, F>(
        self: &Arc<Self>,
        ctx: &Context,
        name: impl Into<String>,
        listener: F,
        options: EventOptions,
    ) -> Result<DisposableHandle, CordisError>
    where
        I: Send + 'static,
        O: Send + 'static,
        F: Fn(I, Next<I, O>) -> O + Send + Sync + 'static,
    {
        let name_str = name.into();
        let event_name = name_str.clone();
        let cb: WaterfallFn = Arc::new(move |boxed: DynAnySend, next_fn: DynNextFn| {
            let typed_in = downcast_waterfall::<I>(boxed, "listener input", &event_name);
            let event_name_inner = event_name.clone();
            let typed_next = Next::new(move |i: I| {
                downcast_waterfall::<O>(next_fn(Box::new(i)), "listener output", &event_name_inner)
            });
            Box::new(listener(typed_in, typed_next))
        });
        self.register_hook(ctx, name_str, options, HookKind::Waterfall(cb))
    }
}

fn downcast_waterfall<T: 'static>(boxed: DynAnySend, role: &str, event_name: &str) -> T {
    *boxed.downcast::<T>().unwrap_or_else(|_| {
        panic!(
            "waterfall {role} type mismatch on \"{event_name}\": expected {}",
            std::any::type_name::<T>()
        )
    })
}
