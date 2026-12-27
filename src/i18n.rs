// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Localization (i18n) catalog for RenkuQuickLook.
//! Loads installed RenkuOS `.catkeys` files first, falling back to embedded
//! catalogs (`fr`, `de`, `es`, `ja`) and English keys so zero strings are hardcoded.

use renku_kit::{read_bounded_file_nofollow, safe_locale_code, user_home_dir};
use std::collections::HashMap;
use std::path::PathBuf;

pub const APP_SIGNATURE: &str = "application/x-vnd.RenkuOS-QuickLook";
const MAX_CATKEYS_BYTES: usize = 256 * 1024;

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
        let lang = safe_locale_code(locale);

        // Start from embedded baseline so partial disk `.catkeys` overlays never lose keys.
        let mut catalog = match lang.as_str() {
            "fr" => Self::from_catkeys(CATKEYS_FR),
            "de" => Self::from_catkeys(CATKEYS_DE),
            "es" => Self::from_catkeys(CATKEYS_ES),
            "ja" => Self::from_catkeys(CATKEYS_JA),
            _ => Self {
                strings: HashMap::new(),
            },
        };

        let home = user_home_dir("/boot/home");
        let external_paths = [
            PathBuf::from(format!(
                "/boot/system/data/locale/catalogs/{APP_SIGNATURE}/{lang}.catkeys"
            )),
            home.join(format!(
                "config/non-packaged/data/locale/catalogs/{APP_SIGNATURE}/{lang}.catkeys"
            )),
        ];
        for path in &external_paths {
            if let Ok(content) = read_bounded_file_nofollow(path, MAX_CATKEYS_BYTES) {
                catalog.merge_catkeys(&content);
            }
        }

        catalog
    }

    pub fn from_catkeys(content: &str) -> Self {
        let mut catalog = Self {
            strings: HashMap::new(),
        };
        catalog.merge_catkeys(content);
        catalog
    }

    fn merge_catkeys(&mut self, content: &str) {
        for (idx, line) in content.lines().enumerate() {
            if idx == 0 || line.trim().is_empty() || line.starts_with('#') {
                continue;
            }
            let cols: Vec<&str> = line.split('\t').collect();
            if cols.len() >= 4 {
                let key = unescape_catkeys(cols[0]);
                let val = unescape_catkeys(cols[3]);
                if !key.is_empty() && !val.is_empty() {
                    self.strings.insert(key, val);
                }
            }
        }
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
