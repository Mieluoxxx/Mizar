//! ACP v2 前台活动状态机（借鉴 `codex-acp/src/AcpV2ForegroundState.ts`）。
//!
//! 严格维护以下不变量：
//! - 仅当所有活跃工具均被人工交互阻塞时才切 `requires_action`；并行可运行工具存在时保持 `running`。
//! - 收到人工响应不自动回切 `running`，等待实际工具/模型推进时再转。
//! - `snapshot()` 绝不重放历史 `stopReason` / `error`。
//! - `idle` / `unknown` 边界清空旧 `active_items` 与 `pending_actions`。

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use agent_client_protocol::v2::schema;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Idle,
    Running,
    RequiresAction,
}

type StateSink = Arc<dyn Fn(schema::StateUpdate) + Send + Sync>;

struct Inner {
    activity: Activity,
    active_items: HashSet<String>,
    pending_actions: HashMap<u64, (Option<String>, CancellationToken)>,
    disposed: bool,
}

#[derive(Clone)]
pub struct ForegroundState {
    inner: Arc<Mutex<Inner>>,
    next_action_id: Arc<AtomicU64>,
    sink: StateSink,
}

impl ForegroundState {
    pub fn new(sink: StateSink) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                activity: Activity::Idle,
                active_items: HashSet::new(),
                pending_actions: HashMap::new(),
                disposed: false,
            })),
            next_action_id: Arc::new(AtomicU64::new(1)),
            sink,
        }
    }

    pub fn is_idle(&self) -> bool {
        self.inner.lock().unwrap().activity == Activity::Idle
    }

    pub fn current_snapshot(&self) -> schema::StateUpdate {
        let activity = self.inner.lock().unwrap().activity;
        snapshot_for(activity)
    }

    pub fn start(&self) {
        let should_emit = {
            let mut guard = self.inner.lock().unwrap();
            if guard.disposed {
                return;
            }
            if guard.activity == Activity::Idle || guard.pending_actions.is_empty() {
                if guard.activity == Activity::Running {
                    false
                } else {
                    guard.activity = Activity::Running;
                    true
                }
            } else {
                false
            }
        };
        if should_emit {
            (self.sink)(schema::StateUpdate::Running(
                schema::RunningStateUpdate::new(),
            ));
        }
    }

    pub fn finish_idle(&self, stop_reason: Option<schema::StopReason>) {
        let mut idle = schema::IdleStateUpdate::new();
        if let Some(reason) = stop_reason {
            idle = idle.stop_reason(reason);
        }
        let should_emit = {
            let mut guard = self.inner.lock().unwrap();
            if guard.disposed {
                return;
            }
            guard.active_items.clear();
            for (_, token) in guard.pending_actions.values() {
                token.cancel();
            }
            guard.pending_actions.clear();
            if guard.activity == Activity::Idle {
                false
            } else {
                guard.activity = Activity::Idle;
                true
            }
        };
        if should_emit {
            (self.sink)(schema::StateUpdate::Idle(idle));
        }
    }

    pub fn start_item(&self, item_id: String) {
        let next = {
            let mut guard = self.inner.lock().unwrap();
            if guard.disposed || guard.activity == Activity::Idle {
                return;
            }
            guard.active_items.insert(item_id);
            compute_action_transition(&mut guard)
        };
        if let Some(state) = next {
            (self.sink)(state);
        }
    }

    pub fn complete_item(&self, item_id: &str) {
        let next = {
            let mut guard = self.inner.lock().unwrap();
            if guard.disposed {
                return;
            }
            guard.active_items.remove(item_id);
            if guard.activity != Activity::Idle && !guard.pending_actions.is_empty() {
                compute_action_transition(&mut guard)
            } else {
                None
            }
        };
        if let Some(state) = next {
            (self.sink)(state);
        }
    }

    /// 挂起前台人工交互（如权限审批），自动维护 `requires_action` 状态与取消令牌。
    pub async fn with_user_action<T, Fut>(
        &self,
        item_id: Option<String>,
        parent_cancel: CancellationToken,
        request: impl FnOnce(CancellationToken) -> Fut,
    ) -> T
    where
        Fut: Future<Output = T>,
    {
        let action_id = self.next_action_id.fetch_add(1, Ordering::Relaxed);
        let action_token = parent_cancel.child_token();
        let next = {
            let mut guard = self.inner.lock().unwrap();
            if !guard.disposed {
                guard
                    .pending_actions
                    .insert(action_id, (item_id, action_token.clone()));
                if guard.activity == Activity::Idle {
                    guard.activity = Activity::Running;
                }
                compute_action_transition(&mut guard)
            } else {
                None
            }
        };
        if let Some(state) = next {
            (self.sink)(state);
        }

        struct ActionGuard {
            state: ForegroundState,
            action_id: u64,
            token: CancellationToken,
        }
        impl Drop for ActionGuard {
            fn drop(&mut self) {
                let next = {
                    let mut guard = self.state.inner.lock().unwrap();
                    let removed = guard.pending_actions.remove(&self.action_id).is_some();
                    if removed && !guard.disposed && !self.token.is_cancelled() {
                        compute_action_transition(&mut guard)
                    } else {
                        None
                    }
                };
                if let Some(state) = next {
                    (self.state.sink)(state);
                }
            }
        }
        let _guard = ActionGuard {
            state: self.clone(),
            action_id,
            token: action_token.clone(),
        };
        request(action_token).await
    }

    pub fn cancel_actions(&self) {
        let guard = self.inner.lock().unwrap();
        for (_, token) in guard.pending_actions.values() {
            token.cancel();
        }
    }

    pub fn dispose(&self) {
        let mut guard = self.inner.lock().unwrap();
        guard.disposed = true;
        guard.activity = Activity::Idle;
        guard.active_items.clear();
        for (_, token) in guard.pending_actions.values() {
            token.cancel();
        }
        guard.pending_actions.clear();
    }
}

fn snapshot_for(activity: Activity) -> schema::StateUpdate {
    match activity {
        Activity::Idle => schema::StateUpdate::Idle(schema::IdleStateUpdate::new()),
        Activity::Running => schema::StateUpdate::Running(schema::RunningStateUpdate::new()),
        Activity::RequiresAction => {
            schema::StateUpdate::RequiresAction(schema::RequiresActionStateUpdate::new())
        }
    }
}

fn compute_action_transition(guard: &mut Inner) -> Option<schema::StateUpdate> {
    let blocked_items: HashSet<&str> = guard
        .pending_actions
        .values()
        .filter_map(|(item, _)| item.as_deref())
        .collect();
    let runnable = guard
        .active_items
        .iter()
        .any(|id| !blocked_items.contains(id.as_str()));
    if runnable {
        if guard.activity == Activity::Running {
            return None;
        }
        guard.activity = Activity::Running;
        return Some(schema::StateUpdate::Running(
            schema::RunningStateUpdate::new(),
        ));
    }
    if !guard.pending_actions.is_empty() {
        if guard.activity == Activity::RequiresAction {
            return None;
        }
        guard.activity = Activity::RequiresAction;
        return Some(schema::StateUpdate::RequiresAction(
            schema::RequiresActionStateUpdate::new(),
        ));
    }
    // 人工回应本身并不代表前台已恢复推进，保持现状等待后续运行信号。
    None
}
