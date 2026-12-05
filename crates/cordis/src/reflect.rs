//! 服务注册与依赖查找（对应 `packages/cordis/src/reflect.ts`）。
//!
//! JS 版通过 Proxy 实现 `ctx.llm` 读取；Rust 版通过 `ctx.service::<T>("llm")`
//! 及各服务包提供的扩展 trait（如 `ctx.llm()?`）实现完全一致的沿树查找与权限校验规则。

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::Notify;

use crate::context::Context;
use crate::events::{INTERNAL_SERVICE, InternalServiceEvent};
use crate::fiber::{Cleanup, CordisError, DisposableHandle, Fiber, FiberInner, FiberState};

/// 追踪当前已提交绑定到某个 `ServiceImpl` 的消费者 Fiber 集合，用于卸载屏障排空。
pub(crate) struct ServiceDependents {
    ids: Mutex<HashSet<u64>>,
    notify: Notify,
}

impl ServiceDependents {
    pub(crate) fn new() -> Self {
        Self {
            ids: Mutex::new(HashSet::new()),
            notify: Notify::new(),
        }
    }

    pub(crate) fn add(&self, consumer_id: u64) {
        self.ids.lock().unwrap().insert(consumer_id);
    }

    pub(crate) fn remove(&self, consumer_id: u64) -> bool {
        let mut ids = self.ids.lock().unwrap();
        if ids.remove(&consumer_id) && ids.is_empty() {
            drop(ids);
            self.notify.notify_waiters();
            return true;
        }
        false
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.ids.lock().unwrap().is_empty()
    }

    pub(crate) async fn wait_empty(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_empty() {
                return;
            }
            notified.await;
        }
    }
}

/// 一个服务实现：注册编号、名字、隔离域、值、提供者 Fiber 的编号与弱引用。
#[derive(Clone)]
pub struct ServiceImpl {
    pub reg_id: u64,
    pub name: String,
    pub realm: Option<String>,
    pub value: Arc<dyn Any + Send + Sync>,
    pub fiber_uid: u64,
    pub(crate) fiber: Weak<FiberInner>,
    pub(crate) dependents: Arc<ServiceDependents>,
}

impl ServiceImpl {
    pub fn fiber(&self) -> Option<Fiber> {
        self.fiber.upgrade().map(Fiber::from_inner)
    }
}

struct ReflectState {
    /// 全局服务表：`(名字, 隔离域)` → 实现。同一隔离域内同名同时只能有一个提供者。
    store: HashMap<(String, Option<String>), ServiceImpl>,
    /// 出现过的服务名集合。
    props: HashSet<String>,
    /// 单调递增的服务注册编号（可交换性见证，保证撤销只删本次注册）。
    next_reg_id: u64,
}

pub struct ReflectService {
    root: Weak<crate::context::RootContext>,
    state: Mutex<ReflectState>,
}

impl ReflectService {
    pub(crate) fn new(root: Weak<crate::context::RootContext>) -> Self {
        Self {
            root,
            state: Mutex::new(ReflectState {
                store: HashMap::new(),
                props: HashSet::new(),
                next_reg_id: 0,
            }),
        }
    }

    /// 判断某个服务名是否曾经注册过。
    pub fn has_prop(&self, name: &str) -> bool {
        self.state.lock().unwrap().props.contains(name)
    }

    /// 取出指定隔离域下的服务实现。`strict = true` 时只承认 `ACTIVE` 状态的提供者。
    pub(crate) fn get_impl_in_realm(
        &self,
        name: &str,
        realm: Option<&str>,
        strict: bool,
    ) -> Option<ServiceImpl> {
        let key = (name.to_string(), realm.map(str::to_string));
        let impl_ = {
            let state = self.state.lock().unwrap();
            state.store.get(&key).cloned()
        }?;
        if strict {
            let fiber = impl_.fiber()?;
            if fiber.state() != FiberState::Active {
                return None;
            }
        }
        Some(impl_)
    }

    /// 按名字与隔离域取服务（无需 `inject`）。取不到或提供者未激活时返回 `None`。
    pub(crate) fn get_in_realm<T: Send + Sync + 'static>(
        &self,
        name: &str,
        realm: Option<&str>,
        strict: bool,
    ) -> Option<Arc<T>> {
        let impl_ = self.get_impl_in_realm(name, realm, strict)?;
        impl_.value.downcast::<T>().ok()
    }

    /// 按名字取默认隔离域服务（无需 `inject`）。取不到或提供者未激活时返回 `None`。
    pub fn get<T: Send + Sync + 'static>(&self, name: &str) -> Option<Arc<T>> {
        self.get_in_realm(name, None, true)
    }

    /// 按 `ctx.xxx` Proxy 规则沿插件树向上查找已注入的服务：
    /// 1. 根 ctx 不受限制，直接从当前隔离域服务表取（不要求 ACTIVE）；
    /// 2. 子 ctx 沿父链先查同隔离域 `fiber.provisions`，再查同域 `fiber.store` 注入快照（不同隔离域不穿透）；
    /// 3. 若声明了 `inject` 但还没拿到快照，报 `InactiveService`；
    /// 4. 走到根仍未找到且没声明 `inject`，报 `MissingInject`。
    pub(crate) fn resolve_for_ctx<T: Send + Sync + 'static>(
        &self,
        ctx: &Context,
        name: &str,
    ) -> Result<Arc<T>, CordisError> {
        let target_realm = ctx.realm_of(name);
        if !ctx.fiber().has_runtime() {
            let impl_ = self
                .get_impl_in_realm(name, target_realm, false)
                .ok_or_else(|| CordisError::MissingInject(name.to_string()))?;
            return impl_
                .value
                .downcast::<T>()
                .map_err(|_| CordisError::TypeMismatch {
                    name: name.to_string(),
                    expected: std::any::type_name::<T>(),
                });
        }

        let mut current = Some(ctx.fiber().clone());
        while let Some(fiber) = current {
            if let Some(impl_) = fiber.get_provision(name, target_realm).or_else(|| {
                (fiber.realm_of(name) == target_realm)
                    .then(|| fiber.get_from_snapshot(name))
                    .flatten()
            }) {
                return impl_
                    .value
                    .downcast::<T>()
                    .map_err(|_| CordisError::TypeMismatch {
                        name: name.to_string(),
                        expected: std::any::type_name::<T>(),
                    });
            }
            if fiber.has_inject(name) && fiber.realm_of(name) == target_realm {
                return Err(CordisError::InactiveService(name.to_string()));
            }
            if !fiber.has_runtime() {
                return Err(CordisError::MissingInject(name.to_string()));
            }
            current = fiber.parent_fiber();
        }
        Err(CordisError::MissingInject(name.to_string()))
    }

    /// 列出属于某个 Fiber 的所有当前在线 `(服务名, 隔离域)`。
    pub(crate) fn owned_services(&self, fiber: &Arc<FiberInner>) -> Vec<(String, Option<String>)> {
        let ptr = Arc::as_ptr(fiber);
        let state = self.state.lock().unwrap();
        state
            .store
            .iter()
            .filter(|(_, impl_)| Weak::as_ptr(&impl_.fiber) == ptr)
            .map(|((name, realm), _)| (name.clone(), realm.clone()))
            .collect()
    }

    /// 提供服务。本身是一个 effect：插件停止时自动下线。
    ///
    /// 下线顺序（先存盘，再拔电源）：
    /// 1. 从服务表删除；
    /// 2. 通知同隔离域依赖方并等待它们清理完；
    /// 3. 最后才从提供者自己的快照里删掉。
    pub fn provide<T: Send + Sync + 'static>(
        self: &Arc<Self>,
        ctx: &Context,
        name: impl Into<String>,
        value: Arc<T>,
    ) -> Result<DisposableHandle, CordisError> {
        let name = name.into();
        let realm = ctx.realm_of(&name).map(str::to_string);
        let reflect = Arc::clone(self);
        let ctx_cloned = ctx.clone();
        let label = format!("ctx.provide({name:?})");

        ctx.fiber().effect(&label, move || {
            let fiber = ctx_cloned.fiber();
            let fiber_uid = fiber.uid().ok_or(CordisError::InactiveEffect)?;
            let key = (name.clone(), realm.clone());
            let dependents = Arc::new(ServiceDependents::new());

            let (reg_id, impl_) = {
                let mut state = reflect.state.lock().unwrap();
                state.props.insert(name.clone());
                if let Some(existing) = state.store.get(&key) {
                    let owner = existing
                        .fiber()
                        .map(|f| f.name())
                        .unwrap_or_else(|| "unknown".to_string());
                    return Err(CordisError::DuplicateService {
                        name: name.clone(),
                        owner,
                    });
                }
                state.next_reg_id += 1;
                let reg_id = state.next_reg_id;
                let impl_ = ServiceImpl {
                    reg_id,
                    name: name.clone(),
                    realm: realm.clone(),
                    value: value as Arc<dyn Any + Send + Sync>,
                    fiber_uid,
                    fiber: fiber.downgrade(),
                    dependents: Arc::clone(&dependents),
                };
                state.store.insert(key.clone(), impl_.clone());
                (reg_id, impl_)
            };

            fiber.add_provision(impl_);

            if fiber.state() == FiberState::Active {
                reflect.notify_in_realm(&[name.as_str()], realm.as_deref());
            }

            let reflect_cleanup = Arc::clone(&reflect);
            let fiber_weak = fiber.downgrade();
            let name_cleanup = name.clone();
            let realm_cleanup = realm;
            Ok(Some(Cleanup::async_fn(move || async move {
                let key = (name_cleanup.clone(), realm_cleanup.clone());
                {
                    let mut state = reflect_cleanup.state.lock().unwrap();
                    if state
                        .store
                        .get(&key)
                        .is_some_and(|existing| existing.reg_id == reg_id)
                    {
                        state.store.remove(&key);
                    }
                }
                reflect_cleanup.notify_in_realm(&[name_cleanup.as_str()], realm_cleanup.as_deref());
                // 让出一拍确保同级/子清理仍可读取继承服务，再等待绑定本实例的消费者全部释放。
                tokio::task::yield_now().await;
                dependents.wait_empty().await;
                if let Some(f) = fiber_weak.upgrade() {
                    Fiber::from_inner(f).remove_provision(reg_id);
                }
            })))
        })
    }

    /// 服务变化时唤醒同隔离域内 `inject` 了这些服务名的插件重新计算 epoch。
    pub fn notify_in_realm(&self, names: &[&str], realm: Option<&str>) -> Vec<Fiber> {
        let mut affected = Vec::new();
        let Some(root) = self.root.upgrade() else {
            return affected;
        };

        let through = root.registry.last_runtime_order();
        let mut after = 0;
        while let Some((order, fibers)) = root.registry.next_dependents(names, after, through) {
            after = order;
            for fiber in fibers {
                let mut matched = false;
                for &name in names {
                    if !fiber.has_inject(name) || fiber.realm_of(name) != realm {
                        continue;
                    }
                    fiber.check_impl(name);
                    matched = true;
                }
                if matched {
                    fiber.refresh();
                    affected.push(fiber);
                }
            }
        }

        for &name in names {
            let available = self.get_impl_in_realm(name, realm, false).is_some();
            root.events.emit(
                INTERNAL_SERVICE,
                InternalServiceEvent {
                    name: name.to_string(),
                    available,
                },
            );
        }

        affected
    }

    /// 默认隔离域下的服务变化通知。
    pub fn notify(&self, names: &[&str]) -> Vec<Fiber> {
        self.notify_in_realm(names, None)
    }
}
