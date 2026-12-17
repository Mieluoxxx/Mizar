use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UiLanguage {
    #[default]
    Chinese,
    English,
}

static LANGUAGE: OnceLock<UiLanguage> = OnceLock::new();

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

#[macro_export]
macro_rules! ui_format {
    ($zh:literal, $en:literal $(, $($args:tt)*)?) => {
        match $crate::ui_language() {
            $crate::UiLanguage::Chinese => format!($zh $(, $($args)*)?),
            $crate::UiLanguage::English => format!($en $(, $($args)*)?),
        }
    };
}
