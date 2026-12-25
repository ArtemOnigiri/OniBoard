use std::{fs, io, path::PathBuf};

use directories::BaseDirs;

use super::credentials::{private_directory, write_private};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::canvas) enum SearchLanguage {
    English,
    Russian,
}

impl SearchLanguage {
    pub(in crate::canvas) fn code(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::Russian => "ru",
        }
    }

    pub(in crate::canvas) fn name(self) -> &'static str {
        match self {
            Self::English => "English",
            Self::Russian => "Russian",
        }
    }

    fn from_locale(locale: &str) -> Option<Self> {
        let base = locale.trim().split(['-', '_', '.', '@']).next()?;
        [Self::English, Self::Russian]
            .into_iter()
            .find(|language| base.eq_ignore_ascii_case(language.code()))
    }
}

pub(super) struct LanguagePreference {
    directory: Option<PathBuf>,
    pub(super) current: SearchLanguage,
}

impl Default for LanguagePreference {
    fn default() -> Self {
        let directory = BaseDirs::new().map(|dirs| dirs.config_dir().join("board"));
        Self::load(directory, sys_locale::get_locale().as_deref())
    }
}

impl LanguagePreference {
    const FILE: &str = "search-language";

    pub(super) fn load(directory: Option<PathBuf>, locale: Option<&str>) -> Self {
        let current = directory
            .as_ref()
            .and_then(|dir| fs::read_to_string(dir.join(Self::FILE)).ok())
            .as_deref()
            .and_then(SearchLanguage::from_locale)
            .or_else(|| locale.and_then(SearchLanguage::from_locale))
            .unwrap_or(SearchLanguage::English);
        Self { directory, current }
    }

    pub(super) fn save(&mut self, language: SearchLanguage) -> io::Result<()> {
        let directory = self.directory.as_ref().ok_or(io::ErrorKind::NotFound)?;
        private_directory(directory)?;
        write_private(&directory.join(Self::FILE), &[language.code().as_bytes()])?;
        self.current = language;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_the_system_language_and_falls_back_to_english() {
        for locale in ["ru", "ru-RU", "RU_ru.UTF-8", "ru-Cyrl-KZ"] {
            assert_eq!(
                LanguagePreference::load(None, Some(locale)).current,
                SearchLanguage::Russian
            );
        }
        for locale in [None, Some("en-RU"), Some("fr-FR"), Some("C")] {
            assert_eq!(
                LanguagePreference::load(None, locale).current,
                SearchLanguage::English
            );
        }
    }
}
