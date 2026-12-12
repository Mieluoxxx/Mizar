//! 宿主在首次创建界面前选定文案语言；共享客户端不探测终端，也不改写会话内容。

use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UiLanguage {
    #[default]
    Chinese,
    English,
}

static LANGUAGE: OnceLock<UiLanguage> = OnceLock::new();

/// 同一进程的界面、后台通知和静态帮助使用相同的语言。
pub fn init_ui_language(language: UiLanguage) {
    let _ = LANGUAGE.set(language);
}

pub fn ui_language() -> UiLanguage {
    LANGUAGE.get().copied().unwrap_or_default()
}

pub fn ui_text(zh: &'static str, en: &'static str) -> &'static str {
    match ui_language() {
        UiLanguage::Chinese => zh,
        UiLanguage::English => en,
    }
}

/// 两份格式串均由编译器检查，仅对当前语言求值一次。
#[macro_export]
macro_rules! ui_format {
    ($zh:literal, $en:literal $(, $($args:tt)*)?) => {
        match $crate::ui_language() {
            $crate::UiLanguage::Chinese => format!($zh $(, $($args)*)?),
            $crate::UiLanguage::English => format!($en $(, $($args)*)?),
        }
    };
}
