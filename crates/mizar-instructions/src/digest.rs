use mizar_tools::sha256_hex;

pub fn trimmed_instruction_digest(content: &str) -> String {
    sha256_hex(content.trim().as_bytes())
}
