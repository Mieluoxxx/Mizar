//! 图片共享 Base64 编解码（在 x86_64 与 aarch64+neon 上启用 `base64::engine::Simd`，其余平台回退标量引擎）。
//!
//! 关键不变量：此处固定使用严格规范的 `PAD` 配置（标准 RFC 4648 字母表、拒绝空白字符、要求规范 `=` 填充、
//! 拒绝非零尾比特），因此凡是通过 [`decode_image_base64`] 校验的输入字符串均与重新编码结果逐字节等价，
//! 原图直通路径可直接安全复用而不会把脏 Base64 透传给上游模型 API。

use base64::Engine as _;
#[cfg(not(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_feature = "neon")
)))]
use base64::engine::general_purpose::STANDARD;

#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_feature = "neon")
))]
static STANDARD: std::sync::LazyLock<base64::engine::Simd> = std::sync::LazyLock::new(|| {
    base64::engine::Simd::standard(base64::engine::general_purpose::PAD)
});

#[inline]
pub fn encode_image_base64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

#[inline]
pub fn decode_image_base64(data: impl AsRef<[u8]>) -> Result<Vec<u8>, base64::DecodeError> {
    STANDARD.decode(data)
}
