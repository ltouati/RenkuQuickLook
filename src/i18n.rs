// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Localization (i18n) catalog for RenkuQuickLook.
//! Loads installed RenkuOS `.catkeys` files first, falling back to embedded
//! catalogs (`fr`, `de`, `es`, `ja`) and English keys so zero strings are hardcoded.

use std::collections::HashMap;
use std::path::Path;

pub const APP_SIGNATURE: &str = "application/x-vnd.RenkuOS-QuickLook";

const CATKEYS_FR: &str = include_str!("../data/catalogs/fr.catkeys");
const CATKEYS_DE: &str = include_str!("../data/catalogs/de.catkeys");
const CATKEYS_ES: &str = include_str!("../data/catalogs/es.catkeys");
const CATKEYS_JA: &str = include_str!("../data/catalogs/ja.catkeys");

pub struct Catalog {
    strings: HashMap<String, String>,
}

impl Catalog {
    pub fn from_environment() -> Self {
        let locale = std::env::var("LC_ALL")
            .or_else(|_| std::env::var("LC_MESSAGES"))
            .or_else(|_| std::env::var("LANG"))
            .unwrap_or_else(|_| "en_US.UTF-8".to_string());
        Self::for_locale(&locale)
    }

    pub fn for_locale(locale: &str) -> Self {
        let lang = locale
            .split(['_', '-', '.'])
            .next()
            .unwrap_or("en")
            .to_ascii_lowercase();

        let external_paths = [
            format!("/boot/system/data/locale/catalogs/{APP_SIGNATURE}/{lang}.catkeys"),
            format!(
                "/boot/home/config/non-packaged/data/locale/catalogs/{APP_SIGNATURE}/{lang}.catkeys"
            ),
        ];
        for path in &external_paths {
            if let Ok(content) = std::fs::read_to_string(Path::new(path)) {
                return Self::from_catkeys(&content);
            }
        }

        match lang.as_str() {
            "fr" => Self::from_catkeys(CATKEYS_FR),
            "de" => Self::from_catkeys(CATKEYS_DE),
            "es" => Self::from_catkeys(CATKEYS_ES),
            "ja" => Self::from_catkeys(CATKEYS_JA),
            _ => Self {
                strings: HashMap::new(),
            },
        }
    }

    pub fn from_catkeys(content: &str) -> Self {
        let mut strings = HashMap::new();
        for (idx, line) in content.lines().enumerate() {
            if idx == 0 || line.trim().is_empty() || line.starts_with('#') {
                continue;
            }
            let cols: Vec<&str> = line.split('\t').collect();
            if cols.len() >= 4 {
                let key = unescape_catkeys(cols[0]);
                let val = unescape_catkeys(cols[3]);
                if !key.is_empty() && !val.is_empty() {
                    strings.insert(key, val);
                }
            }
        }
        Self { strings }
    }

    pub fn tr<'a>(&'a self, key: &'a str) -> &'a str {
        self.strings.get(key).map(String::as_str).unwrap_or(key)
    }
}

fn unescape_catkeys(s: &str) -> String {
    s.replace("\\n", "\n").replace("\\t", "\t")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_builtin_catalogs_and_falls_back_to_english() {
        let fr = Catalog::for_locale("fr_FR.UTF-8");
        assert_eq!(fr.tr("Open"), "Ouvrir");
        assert_eq!(fr.tr("Modified"), "Modifié");
        assert_eq!(fr.tr("Next File"), "Fichier suivant");
        assert_eq!(fr.tr("Close"), "Fermer");
        assert_eq!(fr.tr("Loading…"), "Chargement…");

        let de = Catalog::for_locale("de_DE");
        assert_eq!(de.tr("Open"), "Öffnen");
        assert_eq!(de.tr("Modified"), "Geändert");
        assert_eq!(de.tr("Loading…"), "Wird geladen…");
        assert_eq!(Catalog::for_locale("es_ES").tr("Loading…"), "Cargando…");
        assert_eq!(Catalog::for_locale("ja_JP").tr("Loading…"), "読み込み中…");

        let unknown = Catalog::for_locale("zz_ZZ");
        assert_eq!(unknown.tr("Open"), "Open");
    }
}
