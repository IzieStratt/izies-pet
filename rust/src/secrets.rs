//! Environment variables and secrets. Values are read once into a [`Secrets`] snapshot so
//! tests can build one from a map; `.env` is loaded like python-dotenv (existing variables win).
use crate::slack::api::Tokens;
use std::collections::HashMap;

#[derive(Clone, Default)]
pub struct Secrets {
    vars: HashMap<String, String>,
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Secrets({} variables, values hidden)", self.vars.len())
    }
}

macro_rules! getter {
    ($($name:ident => $var:literal),* $(,)?) => {
        $(pub fn $name(&self) -> Option<&str> { self.get($var) })*
    };
}

impl Secrets {
    pub fn from_env() -> Self {
        Self::from_map(std::env::vars().collect())
    }

    pub fn from_map(vars: HashMap<String, String>) -> Self {
        Secrets { vars }
    }

    pub fn from_pairs(pairs: &[(&str, &str)]) -> Self {
        Self::from_map(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect())
    }

    /// `os.environ.get(name)` with empty strings treated as unset (every Python call site tests truthiness).
    pub fn get(&self, name: &str) -> Option<&str> {
        self.vars.get(name).map(String::as_str).filter(|v| !v.is_empty())
    }

    getter! {
        slack_bot_token => "SLACK_BOT_TOKEN",
        slack_app_token => "SLACK_APP_TOKEN",
        slack_user_token => "SLACK_USER_TOKEN",
        lastfm_api_key => "LASTFM_API_KEY",
        spotify_client_id => "SPOTIFY_CLIENT_ID",
        spotify_client_secret => "SPOTIFY_CLIENT_SECRET",
        spotify_refresh_token => "SPOTIFY_REFRESH_TOKEN",
        steam_api_key => "STEAM_API_KEY",
        hackatime_api_key => "HACKATIME_API_KEY",
        hackatime_excluded_names => "HACKATIME_EXCLUDED_NAMES",
        lostfm_push_url => "LOSTFM_PUSH_URL",
        lostfm_push_token => "LOSTFM_PUSH_TOKEN",
        lostfm_inbox_url => "LOSTFM_INBOX_URL",
        lostfm_inbox_token => "LOSTFM_INBOX_TOKEN",
    }

    /// shared.py: no `INVOCATION_ID` and no `SYSTEMD_EXECPID` means a terminal run.
    pub fn under_systemd(&self) -> bool {
        self.get("INVOCATION_ID").is_some() || self.get("SYSTEMD_EXECPID").is_some()
    }

    /// Any variable by name.
    pub fn env(&self, name: &str) -> Option<&str> {
        self.get(name)
    }

    pub fn slack_tokens(&self) -> Tokens {
        Tokens {
            bot: self.slack_bot_token().map(str::to_owned),
            user: self.slack_user_token().map(str::to_owned),
            app: self.slack_app_token().map(str::to_owned),
        }
    }

    /// Every value that looks like a secret (name has TOKEN/KEY/SECRET/XOX..., value >= 8 chars): the
    /// health monitor scrubs these from log text (`SECRET_NAME_RE` in health_monitor.py).
    pub fn secret_values(&self) -> Vec<String> {
        let re = regex::Regex::new(r"(?i)token|secret|key|password|xox|cookie").unwrap();
        self.vars.iter().filter(|(k, v)| re.is_match(k) && v.len() >= 8).map(|(_, v)| v.clone()).collect()
    }
}

/// Parses `.env` text (python-dotenv subset: `KEY=value`, `export KEY=value`, quotes, `#` comments).
pub fn parse_dotenv(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((k, v)) = line.split_once('=') else { continue };
        let v = v.trim();
        let value = if let Some(rest) = v.strip_prefix('"') {
            rest.split('"').next().unwrap_or("").replace("\\n", "\n")
        } else if let Some(rest) = v.strip_prefix('\'') {
            rest.split('\'').next().unwrap_or("").to_string()
        } else {
            v.split(" #").next().unwrap_or("").trim().to_string()
        };
        out.push((k.trim().to_string(), value));
    }
    out
}

/// `load_dotenv()`: sets variables from the file that are not already in the environment. Returns how many.
pub fn load_dotenv(path: &str) -> usize {
    load_dotenv_with(path, false)
}

/// [`load_dotenv`], or with `overwrite`, `.env` wins over what is already set: a bot restarted in place inherits
/// the old process's environment (systemd's copy of `.env` from the last full start) and should see today's `.env`.
pub fn load_dotenv_with(path: &str, overwrite: bool) -> usize {
    let Ok(text) = std::fs::read_to_string(path) else { return 0 };
    let mut n = 0;
    for (k, v) in parse_dotenv(&text) {
        if overwrite || std::env::var_os(&k).is_none() {
            // single-threaded startup, before any worker thread exists
            std::env::set_var(&k, v);
            n += 1;
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_values_count_as_unset() {
        let s = Secrets::from_pairs(&[("SLACK_BOT_TOKEN", "xoxb-1"), ("STEAM_API_KEY", "")]);
        assert_eq!(s.slack_bot_token(), Some("xoxb-1"));
        assert_eq!(s.steam_api_key(), None);
        assert_eq!(s.lastfm_api_key(), None);
    }

    #[test]
    fn systemd_detection() {
        assert!(!Secrets::default().under_systemd());
        assert!(Secrets::from_pairs(&[("INVOCATION_ID", "x")]).under_systemd());
        assert!(Secrets::from_pairs(&[("SYSTEMD_EXECPID", "1")]).under_systemd());
    }

    #[test]
    fn tokens() {
        let s = Secrets::from_pairs(&[("SLACK_BOT_TOKEN", "b"), ("SLACK_APP_TOKEN", "a")]);
        let t = s.slack_tokens();
        assert_eq!((t.bot.as_deref(), t.app.as_deref(), t.user), (Some("b"), Some("a"), None));
    }

    #[test]
    fn debug_never_prints_values() {
        let s = Secrets::from_pairs(&[("SLACK_BOT_TOKEN", "xoxb-secret-value")]);
        assert!(!format!("{s:?}").contains("secret-value"));
    }

    #[test]
    fn secret_values_for_scrubbing() {
        let s = Secrets::from_pairs(&[("SLACK_BOT_TOKEN", "xoxb-12345678"), ("SHORT_KEY", "abc"), ("PATH", "/usr/bin:/bin")]);
        assert_eq!(s.secret_values(), ["xoxb-12345678"]);
    }

    #[test]
    fn dotenv_parsing() {
        let p = parse_dotenv("# c\nA=1\nexport B=\"two words\"\nC='x y' \nD=val # comment\n\nbad line\n");
        assert_eq!(p, [("A".into(), "1".into()), ("B".into(), "two words".into()), ("C".into(), "x y".into()), ("D".into(), "val".into())]);
    }
}
