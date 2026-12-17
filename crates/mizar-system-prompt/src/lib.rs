//! 系统提示词（对应 `NamiDSH/packages/system-prompt`）。
//!
//! 系统提示词不是写死的字符串，而是由多个插件各自贡献「段落」按 `order` 拼起来的。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use cordis::{BoxFuture, Cleanup, Context, CordisError, Service};

/// 默认身份定位与语言对齐（`order = 0`，纯英文静态前缀）。
pub const DEFAULT_IDENTITY: &str = "\
You are a coding assistant running inside Mizar, a coding agent harness. Help users inspect files, run commands, and modify code. Respond in the same language as the user unless asked otherwise.";

/// 默认运行时上下文标签协议说明（`order = 40`，纯英文静态前缀）。
pub const DEFAULT_RUNTIME_PROTOCOL: &str = "\
`<environment_context>` gives the workspace and date. Follow model-specific instructions in `<model_instructions>`, workspace instructions in `<project_instructions>`, updates in `<system-reminder>`, and loaded instructions in `<skill_content>`.
`<mizar-handoff>` seals earlier work into tagged segments; call `handoff` when completing a major phase or reminded about context budget, and use `read(\"session://current#index\")` or `read(\"session://current#<id>\")` if you need exact earlier details. Prefer newer messages or current files on conflict.";

#[derive(Debug, Clone, Default)]
pub struct SystemPromptConfig {
    /// 身份定位（`order = 0`）；`None` 使用 `DEFAULT_IDENTITY`，`Some("")` 关闭。
    pub identity: Option<String>,
    pub personality: Option<String>,
    /// 可选的静态运行时上下文标签协议说明（`order = 40`）。
    pub runtime_protocol: Option<String>,
}

/// 渲染系统提示词段落时传入的请求上下文。
#[derive(Debug, Clone, Copy, Default)]
pub struct PromptRenderContext<'a> {
    pub session_id: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
}

type RenderSectionFn = dyn Fn(PromptRenderContext<'_>) -> Option<String> + Send + Sync;

#[derive(Clone)]
pub struct PromptSection {
    pub id: String,
    /// 越小越靠前。
    pub order: i32,
    pub render: Arc<RenderSectionFn>,
}

impl PromptSection {
    pub fn new(
        id: impl Into<String>,
        order: i32,
        render: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        Self::new_contextual(id, order, move |_| render())
    }

    /// 注册可感知会话与目标模型的提示词段落。
    pub fn new_contextual(
        id: impl Into<String>,
        order: i32,
        render: impl Fn(PromptRenderContext<'_>) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            order,
            render: Arc::new(render),
        }
    }
}

#[derive(Clone)]
struct RegisteredSection {
    reg_id: u64,
    section: PromptSection,
}

pub struct SystemPrompt {
    identity: Option<String>,
    personality: RwLock<Option<String>>,
    runtime_protocol: Option<String>,
    next_reg_id: AtomicU64,
    sections: Mutex<Arc<[RegisteredSection]>>,
}

impl SystemPrompt {
    pub fn set_personality(&self, personality: Option<String>) {
        let normalized = personality.filter(|text| !text.trim().is_empty());
        *self.personality.write().unwrap() = normalized;
    }

    pub fn build_for_model(
        &self,
        session_id: &str,
        provider: Option<&str>,
        model: Option<&str>,
    ) -> String {
        let mut prompt = self.build_with_context(PromptRenderContext {
            session_id: Some(session_id),
            provider,
            model,
        });
        if let Some(model) = model {
            prompt.push_str("\n\nCurrent model: ");
            if let Some(provider) = provider {
                prompt.push_str(provider);
                prompt.push('/');
            }
            prompt.push_str(model);
        }
        prompt
    }

    /// 其他插件调用它贡献一段提示词，返回 `Cleanup` 放入 `ctx.effect` 即可随插件卸载移除。
    pub fn section(self: &Arc<Self>, section: PromptSection) -> Cleanup {
        let id = section.id.clone();
        let reg_id = self.next_reg_id.fetch_add(1, Ordering::Relaxed) + 1;
        {
            let mut sections = self.sections.lock().unwrap();
            let mut next: Vec<_> = sections
                .iter()
                .filter(|entry| entry.section.id != id)
                .cloned()
                .collect();
            next.push(RegisteredSection { reg_id, section });
            next.sort_unstable_by(|a, b| {
                a.section
                    .order
                    .cmp(&b.section.order)
                    .then_with(|| a.section.id.cmp(&b.section.id))
            });
            *sections = next.into();
        }
        let weak = Arc::downgrade(self);
        Cleanup::sync(move || {
            if let Some(sp) = weak.upgrade() {
                let mut sections = sp.sections.lock().unwrap();
                // 仅移除本次注册的 reg_id，避免卸载旧段落时误删同名新段落。
                if let Some(pos) = sections.iter().position(|entry| entry.reg_id == reg_id) {
                    *sections = sections[..pos]
                        .iter()
                        .chain(&sections[pos + 1..])
                        .cloned()
                        .collect();
                }
            }
        })
    }

    pub fn build(&self) -> String {
        self.build_with_context(PromptRenderContext::default())
    }

    /// 按请求上下文拼装系统提示词（透传 `session_id`、`provider` 与 `model`）。
    pub fn build_with_context(&self, ctx: PromptRenderContext<'_>) -> String {
        let sections = Arc::clone(&self.sections.lock().unwrap());
        let mut prompt = String::new();
        for text in sections
            .iter()
            .filter_map(|entry| (entry.section.render)(ctx))
            .filter(|s| !s.is_empty())
        {
            if prompt.is_empty() {
                prompt = text;
            } else {
                prompt.push_str("\n\n");
                prompt.push_str(&text);
            }
        }
        prompt
    }
}

impl Service for SystemPrompt {
    type Config = SystemPromptConfig;

    fn service_name() -> &'static str {
        "systemPrompt"
    }

    fn plugin_name() -> &'static str {
        "SystemPrompt"
    }

    fn create(_ctx: &Context, config: Self::Config) -> Result<Arc<Self>, CordisError> {
        let non_empty = |text: &String| !text.trim().is_empty();
        let identity = config
            .identity
            .or_else(|| Some(DEFAULT_IDENTITY.to_owned()))
            .filter(non_empty);
        let personality = config.personality.filter(non_empty);
        let runtime_protocol = config.runtime_protocol.filter(non_empty);
        Ok(Arc::new(Self {
            identity,
            personality: RwLock::new(personality),
            runtime_protocol,
            next_reg_id: AtomicU64::new(0),
            sections: Mutex::default(),
        }))
    }

    fn init(self: Arc<Self>, ctx: &Context) -> BoxFuture<'static, Result<(), CordisError>> {
        let ctx = ctx.clone();
        Box::pin(async move {
            let builtins = [
                ("systemPrompt.identity", "identity", 0, &self.identity),
                (
                    "systemPrompt.runtimeProtocol",
                    "runtime_protocol",
                    40,
                    &self.runtime_protocol,
                ),
            ];
            for (effect_name, section_id, order, content) in builtins {
                let Some(text) = content.clone() else {
                    continue;
                };
                let sp = Arc::clone(&self);
                ctx.effect(effect_name, move || {
                    Ok::<_, CordisError>(Some(sp.section(PromptSection::new(
                        section_id,
                        order,
                        move || Some(text.clone()),
                    ))))
                })?;
            }
            let sp = Arc::clone(&self);
            let weak = Arc::downgrade(&self);
            ctx.effect("systemPrompt.personality", move || {
                Ok::<_, CordisError>(Some(sp.section(PromptSection::new(
                    "personality",
                    20,
                    move || {
                        let svc = weak.upgrade()?;
                        svc.personality.read().unwrap().clone()
                    },
                ))))
            })?;
            Ok(())
        })
    }
}

pub trait SystemPromptContextExt {
    fn system_prompt(&self) -> Result<Arc<SystemPrompt>, CordisError>;
}

impl SystemPromptContextExt for Context {
    fn system_prompt(&self) -> Result<Arc<SystemPrompt>, CordisError> {
        self.service::<SystemPrompt>("systemPrompt")
    }
}
