//! config.yaml loader. Reads the same file as the Python bot (src/shared.py load_config).
use serde_yaml::Value;
use std::path::Path;

/// Every top-level `config.yaml` section. Each is reachable through `Config::section`/`path`/`typed`;
/// a feature that owns a section reads it in its own module.
pub const SECTIONS: &[&str] = &[
    "style", "messages", "status", "steam_status", "eepy_status", "settings", "stalkers",
    "removal_notification", "slack", "autojoin",
    "health_monitor",
    // read by Python code with defaults, absent from the sample file
    "lostfm",
];

/// Python `str.format` for `{name}` fields plus `{{` / `}}` escapes. Unknown fields are left as written.
pub fn py_format(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                out.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                out.push('}');
            }
            '{' => {
                let mut name = String::new();
                let mut closed = false;
                for n in chars.by_ref() {
                    if n == '}' {
                        closed = true;
                        break;
                    }
                    name.push(n);
                }
                let key = name.split(['!', ':']).next().unwrap_or("");
                match vars.iter().find(|(k, _)| *k == key) {
                    Some((_, v)) if closed => out.push_str(v),
                    _ => {
                        out.push('{');
                        out.push_str(&name);
                        if closed {
                            out.push('}');
                        }
                    }
                }
            }
            c => out.push(c),
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct Config {
    root: Value,
    /// The file it was loaded from (`None` for `from_str`).
    source: Option<std::path::PathBuf>,
}

#[derive(Debug)]
pub enum ConfigError {
    Io(std::io::Error),
    Yaml(serde_yaml::Error),
    /// `config.local.yaml` could not be read or is not a YAML mapping.
    Local(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::Io(e) => write!(f, "{e}"),
            ConfigError::Yaml(e) => write!(f, "{e}"),
            ConfigError::Local(e) => write!(f, "{e}"),
        }
    }
}

impl Config {
    /// Reads `path` and, when it exists, the untracked `config.local.yaml` next to it on top
    /// (see `crate::config_overlay`).
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path).map_err(ConfigError::Io)?;
        let mut cfg = Self::from_str(&text)?;
        let local = crate::config_overlay::local_path(path);
        match std::fs::read_to_string(&local) {
            Ok(t) => {
                let overlay = crate::config_overlay::parse_root(&t, &local.display().to_string()).map_err(ConfigError::Local)?;
                crate::config_overlay::apply(&mut cfg.root, &overlay);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(ConfigError::Local(format!("{}: {e}", local.display()))),
        }
        cfg.source = Some(path.to_path_buf());
        Ok(cfg)
    }

    pub fn from_str(text: &str) -> Result<Self, ConfigError> {
        let root: Value = serde_yaml::from_str(text).map_err(ConfigError::Yaml)?;
        Ok(Config { root, source: None })
    }

    /// Marks this config as read from `path` (tests build configs from text).
    pub fn with_source(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.source = Some(path.into());
        self
    }

    /// The `config.yaml` this was loaded from, if it came from a file.
    pub fn source(&self) -> Option<&Path> {
        self.source.as_deref()
    }

    /// `CFG.get(section)` in Python: missing or null sections read as `None`.
    pub fn section(&self, name: &str) -> Option<&Value> {
        self.root.get(name).filter(|v| !v.is_null())
    }

    pub fn setting(&self, key: &str) -> Option<&Value> {
        self.section("settings").and_then(|s| s.get(key))
    }

    pub fn setting_f64(&self, key: &str, default: f64) -> f64 {
        self.setting(key).and_then(Value::as_f64).unwrap_or(default)
    }

    pub fn setting_bool(&self, key: &str, default: bool) -> bool {
        self.setting(key).and_then(Value::as_bool).unwrap_or(default)
    }


    /// Dotted lookup: `cfg.path("slack.admin_user")`. Null values read as missing, like `CFG.get(...)` chains
    /// that fall through on None.
    pub fn path(&self, dotted: &str) -> Option<&Value> {
        let mut cur = &self.root;
        for part in dotted.split('.') {
            cur = cur.get(part)?;
        }
        (!cur.is_null()).then_some(cur)
    }

    pub fn str_at(&self, dotted: &str) -> Option<&str> {
        self.path(dotted).and_then(Value::as_str)
    }

    /// `str(cfg.get(...) or default)`: empty strings fall back to the default too.
    pub fn string_or(&self, dotted: &str, default: &str) -> String {
        match self.path(dotted) {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => default.to_string(),
        }
    }

    pub fn bool_at(&self, dotted: &str, default: bool) -> bool {
        self.path(dotted).and_then(Value::as_bool).unwrap_or(default)
    }

    pub fn i64_at(&self, dotted: &str, default: i64) -> i64 {
        self.path(dotted).and_then(Value::as_i64).unwrap_or(default)
    }

    pub fn f64_at(&self, dotted: &str, default: f64) -> f64 {
        self.path(dotted).and_then(Value::as_f64).unwrap_or(default)
    }

    /// A list of strings (numbers are stringified); a missing key or non-list is empty.
    pub fn str_list_at(&self, dotted: &str) -> Vec<String> {
        self.path(dotted)
            .and_then(Value::as_sequence)
            .map(|l| l.iter().filter_map(|v| v.as_str().map(str::to_owned).or_else(|| v.as_i64().map(|n| n.to_string()))).collect())
            .unwrap_or_default()
    }

    /// The whole section as a mapping accessor; missing sections behave as empty (`CFG.get(name, {})`).
    pub fn section_or_empty(&self, name: &str) -> &Value {
        static EMPTY: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        self.section(name).unwrap_or_else(|| EMPTY.get_or_init(|| Value::Mapping(Default::default())))
    }

    /// Deserialises a section into a typed struct (`#[derive(Deserialize)]` with `#[serde(default)]`).
    /// A missing section deserialises from an empty mapping, so all-default structs just work.
    pub fn typed<T: serde::de::DeserializeOwned>(&self, section: &str) -> Result<T, serde_yaml::Error> {
        serde_yaml::from_value(self.section_or_empty(section).clone())
    }

    /// `shared.style(k)`: `CFG["style"].get(k, "")`.
    pub fn style(&self, key: &str) -> String {
        self.str_at(&format!("style.{key}")).unwrap_or("").to_string()
    }

    /// `shared.msg(k, **kw)`: `CFG["messages"][k].format(**kw)`; None when the key is missing.
    pub fn msg(&self, key: &str, vars: &[(&str, &str)]) -> Option<String> {
        self.str_at(&format!("messages.{key}")).map(|t| py_format(t, vars))
    }

    /// `shared.PING_GROUP_ID` (`slack.hack-cuddle-ping_pinggroup_id`).
    pub fn ping_group_id(&self) -> String {
        self.string_or("slack.hack-cuddle-ping_pinggroup_id", "")
    }

    /// `shared.AUTOJOIN_PING_GROUP_IDS`: `slack.autojoin_ping_group_ids`, else `[PING_GROUP_ID]`.
    pub fn autojoin_ping_group_ids(&self) -> Vec<String> {
        match self.path("slack.autojoin_ping_group_ids") {
            Some(_) => self.str_list_at("slack.autojoin_ping_group_ids"),
            None => vec![self.ping_group_id()],
        }
    }

    /// `shared.IZIE_NOMS_CHANNEL_ID`: `slack.izie_noms_channel`, else `slack.channel`.
    pub fn izie_noms_channel(&self) -> String {
        let a = self.string_or("slack.izie_noms_channel", "");
        if a.is_empty() { self.string_or("slack.channel", "") } else { a }
    }

    /// `shared.test_send_delay`, `delete_delay`, `move_delay`.
    pub fn test_send_delay(&self) -> f64 {
        self.setting_f64("test_send_delay", 1.2)
    }
    pub fn delete_delay(&self) -> f64 {
        self.setting_f64("delete_delay", 1.2)
    }
    pub fn move_delay(&self) -> f64 {
        self.setting_f64("move_delay", 0.5)
    }

    /// `settings.autostart` (default false: the bot starts paused).
    pub fn autostart(&self) -> bool {
        self.setting_bool("autostart", false)
    }

    /// Top-level section names present in the file that no consumer knows about (typos, new sections).
    pub fn unknown_sections(&self) -> Vec<String> {
        self.root
            .as_mapping()
            .map(|m| m.keys().filter_map(Value::as_str).filter(|k| !SECTIONS.contains(k)).map(str::to_owned).collect())
            .unwrap_or_default()
    }

    /// `shared.ADMIN_USER`: `slack.admin_user`, else `slack.userid`, else "".
    pub fn admin_user(&self) -> String {
        let slack = self.section("slack");
        let get = |k: &str| slack.and_then(|s| s.get(k)).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
        get("admin_user").or_else(|| get("userid")).unwrap_or_default()
    }

    /// Everyone with admin rights: [`Config::admin_user`] first, then `slack.admin_users`.
    pub fn admin_users(&self) -> Vec<String> {
        let mut all = vec![self.admin_user()];
        all.extend(self.str_list_at("slack.admin_users"));
        let mut seen = std::collections::HashSet::new();
        all.retain(|u| !u.is_empty() && seen.insert(u.clone()));
        all
    }

    pub fn is_admin(&self, user: &str) -> bool {
        self.admin_users().iter().any(|a| a == user)
    }

    /// `shared.PERMISSION_DENIED_MESSAGE`.
    pub fn permission_denied_message(&self) -> String {
        self.setting("permission_denied_message").and_then(Value::as_str).unwrap_or("nuh uh :stuck_out_tongue:").to_string()
    }

    /// Mirrors src/shared.py get_central_timezone_name(): settings.timezone, then the
    /// legacy daily_review_timezone and autojoin.ping_group_check_timezone keys.
    pub fn timezone_name(&self) -> String {
        let str_of = |v: Option<&Value>| {
            v.and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        str_of(self.setting("timezone"))
            .or_else(|| str_of(self.setting("daily_review_timezone")))
            .or_else(|| {
                str_of(
                    self.section("autojoin")
                        .and_then(|a| a.get("ping_group_check_timezone")),
                )
            })
            .unwrap_or_else(|| "America/New_York".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_config_yaml_parses_and_has_timezone() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../config.yaml");
        let cfg = Config::from_str(&std::fs::read_to_string(path).unwrap()).expect("config.yaml must parse");
        assert!(cfg.timezone_name().parse::<crate::tz::Tz>().is_ok(), "settings.timezone is not a known timezone");
        assert!(cfg.section("slack").is_some());
        assert_eq!(cfg.setting_f64("delete_delay", 9.0), 1.2);
    }

    #[test]
    fn every_section_in_config_yaml_is_known() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../config.yaml");
        let cfg = Config::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(cfg.unknown_sections(), Vec::<String>::new());
        for name in SECTIONS.iter().take(11) {
            assert!(cfg.section(name).is_some(), "section {name} missing from config.yaml");
        }
    }

    #[test]
    fn a_local_file_next_to_the_config_wins() {
        let dir = std::env::temp_dir().join(format!("ms-config-local-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.yaml");
        std::fs::write(&file, "settings:\n  autostart: true\n  timezone: America/Chicago\nslack:\n  userid: U1\n").unwrap();
        let cfg = Config::load(&file).unwrap();
        assert!(cfg.autostart());
        assert_eq!(cfg.source(), Some(file.as_path()));
        std::fs::write(dir.join("config.local.yaml"), "settings:\n  autostart: false\nslack:\n  userid: null\n").unwrap();
        let cfg = Config::load(&file).unwrap();
        assert!(!cfg.autostart());
        assert_eq!(cfg.timezone_name(), "America/Chicago");
        assert_eq!(cfg.str_at("slack.userid"), None);
        std::fs::write(dir.join("config.local.yaml"), "- nope\n").unwrap();
        assert!(Config::load(&file).unwrap_err().to_string().contains("config.local.yaml"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dotted_accessors_and_typed_sections() {
        let cfg = Config::from_str("slack:\n  userid: U1\n  ids: [a, 2]\n  n: 5\nsettings:\n  autostart: true\nstalkers:\n  steam: false\n").unwrap();
        assert_eq!(cfg.str_at("slack.userid"), Some("U1"));
        assert_eq!(cfg.str_list_at("slack.ids"), ["a", "2"]);
        assert_eq!(cfg.i64_at("slack.n", 0), 5);
        assert_eq!(cfg.string_or("slack.missing", "d"), "d");
        assert!(cfg.autostart());
        #[derive(serde::Deserialize, Default)]
        #[serde(default)]
        struct Stalkers { steam: Option<bool>, lastfm: Option<bool> }
        let s: Stalkers = cfg.typed("stalkers").unwrap();
        assert_eq!((s.steam, s.lastfm), (Some(false), None));
        let none: Stalkers = cfg.typed("nope").unwrap();
        assert_eq!(none.steam, None);
        assert!(!Config::from_str("{}").unwrap().autostart());
    }

    #[test]
    fn slack_id_helpers_follow_shared_py() {
        let cfg = Config::from_str("slack:\n  hack-cuddle-ping_pinggroup_id: S1\n  channel: C9\n").unwrap();
        assert_eq!(cfg.ping_group_id(), "S1");
        assert_eq!(cfg.autojoin_ping_group_ids(), ["S1"]);
        assert_eq!(cfg.izie_noms_channel(), "C9");
        let cfg = Config::from_str("slack:\n  autojoin_ping_group_ids: [A, B]\n  izie_noms_channel: C1\n  channel: C9\n").unwrap();
        assert_eq!(cfg.autojoin_ping_group_ids(), ["A", "B"]);
        assert_eq!(cfg.izie_noms_channel(), "C1");
    }

    #[test]
    fn style_and_msg_use_python_format_semantics() {
        let cfg = Config::from_str("style:\n  s: x\nmessages:\n  m: \"hi {name} {{lit}} {gone}\"\n").unwrap();
        assert_eq!(cfg.style("s"), "x");
        assert_eq!(cfg.style("none"), "");
        assert_eq!(cfg.msg("m", &[("name", "izie")]).unwrap(), "hi izie {lit} {gone}");
        assert!(cfg.msg("nope", &[]).is_none());
    }

    #[test]
    fn admin_user_and_denied_message() {
        let cfg = Config::from_str("slack:\n  userid: U1\n").unwrap();
        assert_eq!(cfg.admin_user(), "U1");
        assert_eq!(cfg.permission_denied_message(), "nuh uh :stuck_out_tongue:");
        let cfg = Config::from_str("slack:\n  userid: U1\n  admin_user: U2\nsettings:\n  permission_denied_message: no\n").unwrap();
        assert_eq!(cfg.admin_user(), "U2");
        assert_eq!(cfg.permission_denied_message(), "no");
    }

    #[test]
    fn timezone_falls_back_to_legacy_keys() {
        let cfg = Config::from_str("autojoin:\n  ping_group_check_timezone: Europe/Paris\n").unwrap();
        assert_eq!(cfg.timezone_name(), "Europe/Paris");
        let cfg = Config::from_str("settings:\n  daily_review_timezone: UTC\n").unwrap();
        assert_eq!(cfg.timezone_name(), "UTC");
        let cfg = Config::from_str("settings: {}\n").unwrap();
        assert_eq!(cfg.timezone_name(), "America/New_York");
    }
}
