// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Localization (i18n) catalog for RenkuQuickLook.
//! Loads installed RenkuOS `.catkeys` files first, falling back to embedded
//! catalogs (`fr`, `de`, `es`, `ja`) and English keys so zero strings are hardcoded.

use renku_kit::{
    detect_system_locale, format_localized_single_pass, read_bounded_file_nofollow, user_home_dir,
};
use std::collections::HashMap;
use std::path::PathBuf;

pub const APP_SIGNATURE: &str = "application/x-vnd.RenkuOS-QuickLook";
pub const SUPPORTED_LOCALES: [&str; 5] = ["en", "fr", "de", "es", "ja"];
const MAX_CATKEYS_BYTES: usize = 256 * 1024;

const CATKEYS_EN: &str = include_str!("../data/catalogs/en.catkeys");
const CATKEYS_FR: &str = include_str!("../data/catalogs/fr.catkeys");
const CATKEYS_DE: &str = include_str!("../data/catalogs/de.catkeys");
const CATKEYS_ES: &str = include_str!("../data/catalogs/es.catkeys");
const CATKEYS_JA: &str = include_str!("../data/catalogs/ja.catkeys");

pub struct Catalog {
    lang: String,
    strings: HashMap<String, String>,
}

impl Catalog {
    /// Detects the active UI locale via `renku_kit::detect_system_locale`
    /// (`LC_ALL` -> `LC_MESSAGES` -> `LANG` -> Haiku `HMF1` `Locale settings` -> `"en"`).
    pub fn from_environment() -> Self {
        Self::load(None)
    }

    /// Loads the catalog for an optional explicit locale override, falling back
    /// to `renku_kit::detect_system_locale` (including Haiku `HMF1` `Locale settings`).
    pub fn load(override_locale: Option<&str>) -> Self {
        let lang = detect_system_locale(override_locale);
        Self::for_detected_lang(&lang)
    }

    pub fn for_locale(locale: &str) -> Self {
        let lang = detect_system_locale(Some(locale));
        Self::for_detected_lang(&lang)
    }

    fn for_detected_lang(lang: &str) -> Self {
        let normalized = match lang {
            "fr" => "fr",
            "de" => "de",
            "es" => "es",
            "ja" => "ja",
            _ => "en",
        };

        // Start from embedded baseline so partial disk `.catkeys` overlays never lose keys.
        let mut catalog = match normalized {
            "fr" => Self::from_catkeys(CATKEYS_FR),
            "de" => Self::from_catkeys(CATKEYS_DE),
            "es" => Self::from_catkeys(CATKEYS_ES),
            "ja" => Self::from_catkeys(CATKEYS_JA),
            _ => Self::from_catkeys(CATKEYS_EN),
        };
        catalog.lang = normalized.to_string();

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
            lang: "en".to_string(),
            strings: HashMap::new(),
        };
        catalog.merge_catkeys(content);
        catalog
    }

    pub fn lang(&self) -> &str {
        &self.lang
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

    /// Translates `key` and substitutes placeholders in a single pass via
    /// `renku_kit::format_localized_single_pass` so substituted values are never
    /// re-scanned for later placeholder tokens.
    pub fn tr_fmt(&self, key: &str, pairs: &[(&str, &str)]) -> String {
        format_localized_single_pass(self.tr(key), pairs)
    }
}

fn unescape_catkeys(s: &str) -> String {
    s.replace("\\n", "\n").replace("\\t", "\t")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn loads_builtin_catalogs_and_falls_back_to_english() {
        let fr = Catalog::for_locale("fr_FR.UTF-8");
        assert_eq!(fr.lang(), "fr");
        assert_eq!(fr.tr("Open"), "Ouvrir");
        assert_eq!(fr.tr("Modified"), "Modifié");
        assert_eq!(fr.tr("Next File"), "Fichier suivant");
        assert_eq!(fr.tr("Close"), "Fermer");
        assert_eq!(fr.tr("Loading…"), "Chargement…");
        assert_eq!(fr.tr("Quick Look"), "Aperçu rapide");
        assert_eq!(fr.tr("Left/Right"), "Gauche/Droite");
        assert_eq!(fr.tr("Up/Down"), "Haut/Bas");
        assert_eq!(fr.tr("Space"), "Espace");
        assert_eq!(fr.tr_fmt("{n} ch", &[("{n}", "6")]), "6 can.");

        let de = Catalog::for_locale("de-DE");
        assert_eq!(de.lang(), "de");
        assert_eq!(de.tr("Open"), "Öffnen");
        assert_eq!(de.tr("Modified"), "Geändert");
        assert_eq!(de.tr("Loading…"), "Wird geladen…");
        assert_eq!(de.tr("Quick Look"), "Übersicht");
        assert_eq!(de.tr("Space"), "Leertaste");
        assert_eq!(de.tr_fmt("{n} ch", &[("{n}", "6")]), "6 Kan.");

        let es = Catalog::for_locale("es_ES");
        assert_eq!(es.lang(), "es");
        assert_eq!(es.tr("Loading…"), "Cargando…");
        assert_eq!(es.tr("Quick Look"), "Vista rápida");
        assert_eq!(es.tr("Space"), "Espacio");

        let ja = Catalog::for_locale("ja_JP.UTF-8");
        assert_eq!(ja.lang(), "ja");
        assert_eq!(ja.tr("Loading…"), "読み込み中…");
        assert_eq!(ja.tr("Quick Look"), "クイックルック");
        assert_eq!(ja.tr("Up/Down"), "上下");

        let unknown = Catalog::for_locale("zz_ZZ");
        assert_eq!(unknown.lang(), "en");
        assert_eq!(unknown.tr("Open"), "Open");
    }

    #[test]
    fn all_five_catalogs_share_identical_keys_and_single_pass_formatting_prevents_reexpansion() {
        let en = Catalog::from_catkeys(CATKEYS_EN);
        let en_keys: BTreeSet<&String> = en.strings.keys().collect();
        for (lang, raw) in [
            ("en", CATKEYS_EN),
            ("fr", CATKEYS_FR),
            ("de", CATKEYS_DE),
            ("es", CATKEYS_ES),
            ("ja", CATKEYS_JA),
        ] {
            let cat = Catalog::from_catkeys(raw);
            let keys: BTreeSet<&String> = cat.strings.keys().collect();
            assert_eq!(keys, en_keys, "{lang}.catkeys drifted from en.catkeys");
            for key in ["Quick Look", "Left/Right", "Up/Down", "Space", "{n} ch"] {
                assert!(
                    cat.strings.contains_key(key),
                    "{lang}.catkeys missing required key {key:?}"
                );
            }
        }

        // Single-pass substitution must not re-expand placeholder tokens present in values.
        let cat = Catalog::for_locale("en");
        let rendered = cat.tr_fmt("{a} -> {b}", &[("{a}", "{b}"), ("{b}", "DONE")]);
        assert_eq!(rendered, "{b} -> DONE");
    }

    #[test]
    fn detect_system_locale_sanitizes_overrides_and_parses_haiku_hmf1_settings() {
        assert_eq!(detect_system_locale(Some("fr-FR")), "fr");
        assert_eq!(detect_system_locale(Some("de_DE.UTF-8")), "de");
        assert_eq!(detect_system_locale(Some("es_ES@euro")), "es");
        assert_eq!(detect_system_locale(Some("ja_JP.UTF-8")), "ja");
        assert_eq!(detect_system_locale(Some("../../etc/passwd")), "en");

        // Synthetic Haiku flattened BMessage (HMF1) Locale settings payload.
        let mut hmf1 = Vec::new();
        hmf1.extend_from_slice(b"HMF1\x00\x00\x00\x01\x00\x00\x00\x00");
        hmf1.extend_from_slice(b"language\0\x00\x00fr_FR\0");
        assert_eq!(
            renku_kit::parse_haiku_locale_settings(&hmf1).as_deref(),
            Some("fr")
        );
        assert_eq!(Catalog::load(Some("fr_FR")).lang(), "fr");
        assert_eq!(Catalog::load(Some("../../etc")).lang(), "en");
    }
}
