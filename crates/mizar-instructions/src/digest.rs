//! 确定性 SHA-256 摘要辅助（零外部依赖，用于指令内容去重与基线标识）。

pub use mizar_tools::sha256_hex;

pub fn trimmed_instruction_digest(content: &str) -> String {
    sha256_hex(content.trim().as_bytes())
}
