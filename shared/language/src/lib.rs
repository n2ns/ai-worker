//! The language of what the user reads. The conversation itself is always Chinese.
//!
//! [`tr!`] writes a text in every language side by side. The texts of the window are in `desktop/app/ui`
//! and `desktop/app/translations` instead.

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum Language {
    #[serde(rename = "zh")]
    Chinese,
    #[serde(rename = "en")]
    English,
}

/// The whole program speaks one language, also in threads that know nothing of the settings.
static CURRENT: AtomicU8 = AtomicU8::new(Language::Chinese as u8);

impl Language {
    pub const ALL: [Self; 2] = [Self::Chinese, Self::English];

    /// The code in the settings, which is also the name of the directory in `desktop/app/translations`.
    pub fn code(self) -> &'static str {
        match self {
            Self::Chinese => "zh",
            Self::English => "en",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|language| language.code() == code)
    }

    /// The best one for a user whose system has this locale, such as `zh-Hans-CN`.
    pub fn for_locale(locale: &str) -> Self {
        let code = locale.split(['-', '_', '.']).next().unwrap_or_default();
        Self::from_code(&code.to_lowercase()).unwrap_or(Self::English)
    }

    pub fn current() -> Self {
        let current = CURRENT.load(Ordering::Relaxed);
        Self::ALL[usize::from(current)]
    }

    /// Use this language for every text from now on.
    pub fn select(self) {
        CURRENT.store(self as u8, Ordering::Relaxed);
    }
}

/// Format the active translation. Supply the Chinese format string first, then the English one.
#[macro_export]
macro_rules! tr {
    ($chinese:literal, $english:literal $(,)?) => {
        match $crate::Language::current() {
            $crate::Language::Chinese => format!($chinese),
            $crate::Language::English => format!($english),
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_the_system() {
        for locale in ["zh-CN", "zh_TW.UTF-8", "zh", "ZH-Hans-CN"] {
            assert_eq!(Language::for_locale(locale), Language::Chinese, "{locale}");
        }
        for locale in ["en-US", "en", "fr-FR", "C", ""] {
            assert_eq!(Language::for_locale(locale), Language::English, "{locale}");
        }
    }

    #[test]
    fn writes_the_selected_language() {
        let name = "x";
        assert_eq!(tr!("找不到{name}", "Cannot find {name}"), "找不到x");
        Language::English.select();
        assert_eq!(tr!("找不到{name}", "Cannot find {name}"), "Cannot find x");
    }
}
