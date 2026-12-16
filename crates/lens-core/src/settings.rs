//! User settings. Persisted as TOML by the application shell.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// File format version (FS-2, D15). No field means 1, the shape every release wrote; it is written only above 1,
    /// because Lens 0.4.x has to read a v1 file as before. Above [`crate::schema::CURRENT`] the file is not written.
    #[serde(default = "crate::schema::v1", skip_serializing_if = "crate::schema::is_v1")]
    pub schema: u32,
    /// System, Light or Dark (Settings › General). Follows the system by default.
    pub appearance: Appearance,
    /// System notifications for things that finish or fail while Lens has no
    /// window open (Settings › General).
    pub notifications: bool,
    /// Global activation shortcut. `None` disables it. The default is only a
    /// proposal shown on first run; it deliberately avoids common OS bindings
    /// (Win+Shift+S, Cmd+Shift+4, Ctrl+Alt+L, Print Screen). Off is written as
    /// an empty string: a missing key means "never set", which loads the default.
    #[serde(serialize_with = "off_as_empty::serialize", deserialize_with = "off_as_empty::deserialize")]
    pub activation_shortcut: Option<String>,
    pub browser: Option<String>,
    pub terminal: Option<String>,
    pub editor: Option<String>,
    pub screenshot_dir: Option<PathBuf>,
    pub image_format: ImageFormat,
    pub ocr_languages: Vec<String>,
    /// Number of actions shown before the overflow (`•••`) button.
    pub primary_action_count: usize,
    /// Action ids the user always wants promoted when applicable.
    pub preferred_actions: Vec<String>,
    pub disabled_recognizers: Vec<String>,
    pub disabled_actions: Vec<String>,
    /// Per-action keyboard overrides (action id → key).
    pub action_keys: BTreeMap<String, char>,
    pub providers: Providers,
    pub date_order: DateOrder,
    /// ISO 4217 code used as the default currency-conversion target.
    pub home_currency: Option<String>,
    pub privacy: Privacy,
    /// Third-party plugins the user has explicitly enabled (by id).
    pub enabled_plugins: Vec<String>,
    /// Working with the other Arcade apps (Settings → Connected apps).
    pub link: LinkSettings,
    /// Lens's own sound choices; a missing one follows "Sounds for all Arcade apps" (Link SPEC §8.8).
    #[serde(skip_serializing_if = "SoundSetting::follows_suite")]
    pub sound: SoundSetting,
    /// Keys this build does not know (a newer Lens's, or ones added by hand), kept through a save.
    #[serde(flatten)]
    pub extra: toml::Table,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            schema: crate::schema::CURRENT,
            appearance: Appearance::System,
            notifications: true,
            activation_shortcut: Some("Ctrl+Alt+Shift+L".into()),
            browser: None,
            terminal: None,
            editor: None,
            screenshot_dir: None,
            image_format: ImageFormat::Png,
            ocr_languages: vec!["en".into()],
            primary_action_count: 5,
            preferred_actions: Vec::new(),
            disabled_recognizers: Vec::new(),
            disabled_actions: Vec::new(),
            action_keys: BTreeMap::new(),
            providers: Providers::default(),
            date_order: DateOrder::DayFirst,
            home_currency: None,
            privacy: Privacy::default(),
            enabled_plugins: Vec::new(),
            link: LinkSettings::default(),
            sound: SoundSetting::default(),
            extra: toml::Table::new(),
        }
    }
}

/// Lens's Sounds rows: on or off, volume (0 to 100) and the frequent sounds. `None` follows the suite.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SoundSetting {
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lenient::flag")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lenient::volume")]
    pub volume: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "lenient::flag")]
    pub frequent: Option<bool>,
    /// Keys this build does not know, kept through a save.
    #[serde(flatten)]
    pub extra: toml::Table,
}

impl SoundSetting {
    pub fn follows_suite(&self) -> bool {
        self == &SoundSetting::default()
    }
}

/// "Connect with other Arcade apps" and the per-app "Use with Arcade Lens"
/// toggles. Peers are on by default: they are first-party apps, and every
/// entry they contribute still goes through Lens's effects and secret guard.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LinkSettings {
    pub enabled: bool,
    /// Canonical IDs (`arcade.box`, …) whose entries are hidden in Lens.
    pub disabled_peers: Vec<String>,
    /// Keys this build does not know, kept through a save.
    #[serde(flatten)]
    pub extra: toml::Table,
}

impl Default for LinkSettings {
    fn default() -> Self {
        Self { enabled: true, disabled_peers: Vec::new(), extra: toml::Table::new() }
    }
}

impl LinkSettings {
    /// Whether entries from `peer` may appear in Lens.
    pub fn uses(&self, peer: &str) -> bool {
        self.enabled && !self.disabled_peers.iter().any(|p| p == peer)
    }
}

/// The Appearance setting: follow the system theme, or force light or dark.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

impl Appearance {
    /// The kit's name for it: `"system"`, `"light"` or `"dark"`.
    pub fn as_str(self) -> &'static str {
        match self {
            Appearance::System => "system",
            Appearance::Light => "light",
            Appearance::Dark => "dark",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageFormat {
    Png,
    Jpeg,
    Webp,
}

impl ImageFormat {
    pub fn extension(&self) -> &'static str {
        match self {
            ImageFormat::Png => "png",
            ImageFormat::Jpeg => "jpg",
            ImageFormat::Webp => "webp",
        }
    }
}

/// Preferred reading of all-numeric dates like `05/03/2024`. Ambiguous dates
/// are still flagged; this only decides which interpretation is listed first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DateOrder {
    DayFirst,
    MonthFirst,
}

/// URL templates for actions that inherently need an external service.
/// `{query}`, `{lat}` and `{lon}` are substituted (percent-encoded).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Providers {
    pub web_search: String,
    pub maps_search: String,
    pub maps_coordinates: String,
    pub product_search: String,
    pub whois: String,
    /// Reverse image search requires uploading pixels, so it has no default.
    pub reverse_image_search: Option<String>,
    /// Keys this build does not know, kept through a save.
    #[serde(flatten)]
    pub extra: toml::Table,
}

impl Default for Providers {
    fn default() -> Self {
        Self {
            web_search: "https://duckduckgo.com/?q={query}".into(),
            maps_search: "https://www.openstreetmap.org/search?query={query}".into(),
            maps_coordinates: "https://www.openstreetmap.org/?mlat={lat}&mlon={lon}#map=16/{lat}/{lon}".into(),
            product_search: "https://duckduckgo.com/?q={query}+barcode".into(),
            whois: "https://who.is/whois/{query}".into(),
            reverse_image_search: None,
            extra: toml::Table::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Privacy {
    /// Keep a local history of selections. Off by default.
    pub history_enabled: bool,
    /// Learn which actions the user prefers (local counters only).
    pub learn_action_usage: bool,
    /// Hide outbound actions (search, upload, send) for selections that
    /// contain something that looks like a secret.
    pub guard_secrets: bool,
    /// Keys this build does not know, kept through a save.
    #[serde(flatten)]
    pub extra: toml::Table,
}

impl Default for Privacy {
    fn default() -> Self {
        Self { history_enabled: false, learn_action_usage: true, guard_secrets: true, extra: toml::Table::new() }
    }
}

/// Fills a provider template, percent-encoding every substituted value.
pub fn fill_template(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = template.to_string();
    for (k, v) in vars {
        out = out.replace(&format!("{{{k}}}"), &percent_encode(v));
    }
    out
}

pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// `None` (no shortcut) is stored as `""` so a cleared shortcut stays cleared: TOML has no null, and leaving the key
/// out would bring the first-run default back at the next load. `""` or blank reads back as `None`.
/// A hand-edited sound choice that isn't valid follows the suite rather than failing the whole file.
mod lenient {
    use serde::{Deserialize, Deserializer};

    pub fn flag<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
        Ok(toml::Value::deserialize(d)?.as_bool())
    }

    pub fn volume<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u8>, D::Error> {
        Ok(toml::Value::deserialize(d)?.as_integer().map(|v| v.clamp(0, 100) as u8))
    }
}

mod off_as_empty {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &Option<String>, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(value.as_deref().unwrap_or(""))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
        Ok(Option::<String>::deserialize(d)?.filter(|s| !s.trim().is_empty()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_partial_files() {
        let s = Settings::default();
        let text = toml::to_string(&s).unwrap();
        assert_eq!(toml::from_str::<Settings>(&text).unwrap(), s);
        let partial: Settings = toml::from_str("primary_action_count = 4\n[providers]\nweb_search = \"https://example.com/?q={query}\"").unwrap();
        assert_eq!(partial.primary_action_count, 4);
        assert_eq!(partial.providers.web_search, "https://example.com/?q={query}");
        assert_eq!(partial.providers.whois, Providers::default().whois);
    }

    /// Sounds follow the suite until set; a hand-edited bad value is ignored, never the whole file (FS-2).
    #[test]
    fn sound_choices_survive_and_bad_values_follow_the_suite() {
        assert!(!toml::to_string(&Settings::default()).unwrap().contains("[sound]"));
        let set = Settings { sound: SoundSetting { enabled: Some(false), volume: Some(40), ..SoundSetting::default() }, ..Settings::default() };
        assert_eq!(toml::from_str::<Settings>(&toml::to_string(&set).unwrap()).unwrap(), set);
        let odd: Settings = toml::from_str("primary_action_count = 4\n[sound]\nvolume = 300\nfrequent = \"yes\"\nfuture = 1").unwrap();
        assert_eq!(odd.primary_action_count, 4);
        assert_eq!(odd.sound.volume, Some(100));
        assert_eq!(odd.sound.frequent, None);
        assert!(odd.sound.extra.contains_key("future"));
        assert_eq!(toml::from_str::<Settings>("[sound]\nvolume = -5").unwrap().sound.volume, Some(0));
        assert_eq!(toml::from_str::<Settings>("[sound]\nenabled = 3").unwrap().sound.enabled, None);
    }

    /// A cleared shortcut stays cleared after a save and a load; a file that never set one gets the default.
    #[test]
    fn a_cleared_shortcut_survives_a_reload() {
        let s = Settings { activation_shortcut: None, ..Settings::default() };
        let text = toml::to_string(&s).unwrap();
        assert!(text.contains("activation_shortcut = \"\""), "{text}");
        assert_eq!(toml::from_str::<Settings>(&text).unwrap().activation_shortcut, None);
        assert_eq!(toml::from_str::<Settings>("activation_shortcut = \" \"").unwrap().activation_shortcut, None);
        assert_eq!(toml::from_str::<Settings>("").unwrap().activation_shortcut.as_deref(), Some("Ctrl+Alt+Shift+L"));
        let set = Settings { activation_shortcut: Some("Ctrl+Alt+K".into()), ..Settings::default() };
        assert_eq!(toml::from_str::<Settings>(&toml::to_string(&set).unwrap()).unwrap(), set);
    }

    /// SECURITY.md: no history is kept, no plugin runs, no reverse image search is configured, and secrets are
    /// guarded, until the user chooses otherwise.
    #[test]
    fn defaults_keep_history_plugins_and_image_search_off() {
        let s = Settings::default();
        assert!(!s.privacy.history_enabled);
        assert!(s.privacy.guard_secrets);
        assert!(s.enabled_plugins.is_empty());
        assert!(s.providers.reverse_image_search.is_none());
        // A settings file that says nothing about privacy changes none of that.
        let partial: Settings = toml::from_str("primary_action_count = 4").unwrap();
        assert!(!partial.privacy.history_enabled && partial.privacy.guard_secrets && partial.enabled_plugins.is_empty());
    }

    #[test]
    fn templates_are_encoded() {
        assert_eq!(fill_template("https://x/?q={query}", &[("query", "a b&c=ü")]), "https://x/?q=a+b%26c%3D%C3%BC");
    }
}
