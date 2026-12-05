//! 抽象 LLM 服务（对应 `NamiDSH/packages/llm`）。
//!
//! 定义 `GenerateOptions`、`LlmAdapter` 接口与 `ctx.llm` 运行时服务；
//! 核心纯数据结构、错误分类、组装器与 SSE 解析器由 `mizar-llm-types` 提供并重导出；
//! HTTP/SSE 传输辅助由独立 crate `mizar-llm-http` 提供。

pub mod runtime;
pub mod types;

pub use mizar_llm_types::*;
pub use runtime::{
    BoxChunkStream, EVENT_ADAPTERS_UPDATED, EVENT_LLM_STREAM, LlmAdapter, LlmContextExt,
    LlmRuntime, ModelCatalog, ModelRouteInfo,
};
pub use types::{GenerateOptions, resolve_cache_retention};

/// 将 `cordis::CordisError` 转换为统一可追溯诊断对象（保持 `mizar-llm-types` 零 `cordis` 依赖边界）。
pub fn cordis_error_diagnostic(err: &cordis::CordisError) -> ErrorDiagnostic {
    let code = err.code().unwrap_or("cordis.internal");
    let mut diag = ErrorDiagnostic::new(code, err.to_string()).with_ctx("errorType", err.name());
    match err {
        cordis::CordisError::InactiveEffect => {
            diag = diag.with_hint(
                "The target plugin scope or runtime is no longer active; avoid registering effects after disposal.",
            );
        }
        cordis::CordisError::InactiveService(svc) => {
            diag = diag
                .with_retryable(true)
                .with_ctx("service", svc.clone())
                .with_hint("Wait for the required service to become ACTIVE before calling it.");
        }
        cordis::CordisError::MissingInject(svc) => {
            diag = diag
                .with_ctx("service", svc.clone())
                .with_hint("Ensure the provider plugin is mounted and declared in inject.");
        }
        cordis::CordisError::TypeMismatch { name, expected } => {
            diag = diag
                .with_ctx("service", name.clone())
                .with_ctx("expectedType", *expected);
        }
        cordis::CordisError::DuplicateService { name, owner } => {
            diag = diag
                .with_ctx("service", name.clone())
                .with_ctx("owner", owner.clone());
        }
        cordis::CordisError::Validation(_) => {
            diag = diag.with_hint("Fix the invalid plugin configuration fields and retry.");
        }
        cordis::CordisError::Message(_) => {}
    }
    diag
}
