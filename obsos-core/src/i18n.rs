//! Язык интерфейса: русский или английский.
//!
//! Обе версии строки стоят рядом в коде — без словарей и ключей:
//!
//! ```ignore
//! ui.button(t("Новая вкладка", "New tab"));
//! let text = tf!("Сайт {host} просит доступ к {what}.", "Site {host} wants access to {what}.");
//! ```
//!
//! Настройка `language`: `auto` (как в системе), `ru`, `en`. Меняется на
//! ходу: оболочка рисуется заново каждый кадр, страницы `obsos://` — при
//! следующей загрузке.

use std::sync::atomic::{AtomicBool, Ordering};

static EN: AtomicBool = AtomicBool::new(false);

/// Сейчас английский.
pub fn en() -> bool {
    EN.load(Ordering::Relaxed)
}

/// `ru` или `en` — для `<html lang>` и скриптов страниц настроек.
pub fn code() -> &'static str {
    if en() { "en" } else { "ru" }
}

/// Строка на текущем языке.
pub fn t(ru: &'static str, en: &'static str) -> &'static str {
    if self::en() { en } else { ru }
}

/// Применить настройку `language` (`auto`, `ru`, `en`).
pub fn apply(setting: &str) {
    let english = match setting {
        "ru" => false,
        "en" => true,
        _ => !system_is_russian(),
    };
    EN.store(english, Ordering::Relaxed);
}

/// Язык системы — русский (или близкий, где русский понятнее английского).
fn system_is_russian() -> bool {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetUserDefaultUILanguage() -> u16;
        }
        // Основной язык — младшие 10 бит LANGID: 0x19 русский, 0x23
        // белорусский, 0x3f казахский.
        let primary = unsafe { GetUserDefaultUILanguage() } & 0x3ff;
        matches!(primary, 0x19 | 0x23 | 0x3f)
    }
    #[cfg(not(windows))]
    {
        // На freeos окружения нет — русский, как было всегда.
        if cfg!(target_os = "freeos") {
            return true;
        }
        ["LC_ALL", "LC_MESSAGES", "LANG"]
            .iter()
            .find_map(|v| std::env::var(v).ok().filter(|s| !s.is_empty()))
            .is_none_or(|lang| ["ru", "be", "kk"].iter().any(|p| lang.starts_with(p)))
    }
}

/// Строка с подстановками на текущем языке: обе версии — литералы `format!`.
#[macro_export]
macro_rules! tf {
    ($ru:literal, $en:literal $(, $($arg:tt)*)?) => {
        if $crate::i18n::en() { format!($en $(, $($arg)*)?) } else { format!($ru $(, $($arg)*)?) }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    // Язык не переключается: настройка общая на процесс, а другие тесты
    // (размеры в загрузках) ждут русский.
    #[test]
    fn russian_by_default() {
        assert_eq!(t("Да", "Yes"), "Да");
        let n = 3;
        assert_eq!(crate::tf!("{n} вкладки", "{n} tabs"), "3 вкладки");
        assert_eq!(code(), "ru");
    }
}
