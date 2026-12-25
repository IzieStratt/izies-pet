//! `/iz` subcommand registry and dispatcher (port of `shared.IzCommands`, `shared.admin_only` and
//! `autojoin.handle_iz_command`).
use serde_json::{json, Value};
use std::sync::Arc;

/// The slash-command payload fields the handlers use.
#[derive(Clone, Debug, Default)]
pub struct Command {
    pub user_id: String,
    pub channel_id: String,
    pub text: String,
    pub response_url: String,
    pub trigger_id: String,
}

impl Command {
    pub fn from_payload(p: &Value) -> Command {
        let s = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        Command { user_id: s("user_id"), channel_id: s("channel_id"), text: s("text"), response_url: s("response_url"), trigger_id: s("trigger_id") }
    }

    /// The command in an `/iz <text>` payload. `None` for any other slash command.
    pub fn from_slash(p: &Value) -> Option<Command> {
        let mut cmd = Command::from_payload(p);
        if p.get("command").and_then(Value::as_str)? != "/iz" {
            return None;
        }
        // the commands that read a link get it as a plain address, however Slack wrote it (a pasted hyperlink with
        // its own text included); commands that post or keep what was typed keep its links as written
        let name = split_first(&cmd.text).0.unwrap_or("").to_lowercase();
        if LINK_COMMANDS.contains(&name.as_str()) {
            cmd.text = crate::util::unwrap_slack_links(&cmd.text);
        }
        Some(cmd)
    }
}

/// The commands whose arguments are links to read: Slack message, thread or channel links.
const LINK_COMMANDS: [&str; 3] = ["rip", "del", "man-add"];

/// Bolt's `respond`: posts to the command's `response_url` (ephemeral by default).
pub trait Responder: Send + Sync {
    fn text(&self, text: &str);
    fn blocks(&self, blocks: Vec<Value>);
}

pub type Handler = Arc<dyn Fn(&Command, &str, &dyn Responder) + Send + Sync>;
pub type Perm = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

pub struct Entry {
    pub name: String,
    pub help: String,
    pub is_admin: bool,
    pub perm: Option<Perm>,
    pub handler: Handler,
}

pub struct IzCommands {
    entries: Vec<Entry>,
    admin_user: String,
    /// Further admins (`slack.admin_users`).
    more_admins: Vec<String>,
    permission_denied: String,
}

/// `text.split(maxsplit=1)`: first word, then the rest with its leading whitespace dropped.
fn split_first(text: &str) -> (Option<&str>, &str) {
    let t = text.trim();
    if t.is_empty() {
        return (None, "");
    }
    match t.find(char::is_whitespace) {
        Some(i) => (Some(&t[..i]), t[i..].trim_start()),
        None => (Some(t), ""),
    }
}

impl IzCommands {
    pub fn new(admin_user: impl Into<String>, permission_denied: impl Into<String>) -> Self {
        IzCommands { entries: Vec::new(), admin_user: admin_user.into(), more_admins: Vec::new(), permission_denied: permission_denied.into() }
    }

    pub fn from_config(cfg: &crate::config::Config) -> Self {
        let mut iz = Self::new(cfg.admin_user(), cfg.permission_denied_message());
        iz.more_admins = cfg.admin_users();
        iz
    }

    fn is_admin(&self, user: &str) -> bool {
        !user.is_empty() && (user == self.admin_user || self.more_admins.iter().any(|a| a == user))
    }

    pub fn admin_user(&self) -> &str {
        &self.admin_user
    }

    /// `IzCommands.register`: a repeated name replaces the entry but keeps its place (dict assignment).
    pub fn register(&mut self, name: &str, help: &str, is_admin: bool, perm: Option<Perm>, handler: Handler) {
        let entry = Entry { name: name.to_string(), help: help.to_string(), is_admin, perm, handler };
        match self.entries.iter_mut().find(|e| e.name == name) {
            Some(e) => *e = entry,
            None => self.entries.push(entry),
        }
    }

    /// `@admin_only`: anyone but the admin gets the denied message.
    pub fn admin_only(&self, handler: Handler) -> Handler {
        let admins: Vec<String> = std::iter::once(&self.admin_user).chain(&self.more_admins).filter(|a| !a.is_empty()).cloned().collect();
        let denied = self.permission_denied.clone();
        Arc::new(move |cmd, args, r| {
            if !admins.contains(&cmd.user_id) {
                return r.text(&denied);
            }
            handler(cmd, args, r)
        })
    }

    pub fn names(&self) -> Vec<&str> {
        self.entries.iter().map(|e| e.name.as_str()).collect()
    }

    #[cfg(test)]
    pub(crate) fn audit_entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries.iter().map(|e| {
            let gate = if e.perm.is_some() { "handler gate" } else if e.is_admin { "admin wrapper" } else { "handler decides" };
            (e.name.as_str(), gate)
        })
    }

    /// `handle_iz_command` (the `ack()` is the Socket Mode envelope ack, done by the caller).
    pub fn dispatch(&self, cmd: &Command, r: &dyn Responder) {
        let (first, args) = split_first(&cmd.text);
        let sub = first.map(|w| w.to_lowercase()).unwrap_or_else(|| "help".into());
        if let Some(e) = self.entries.iter().find(|e| e.name == sub) {
            (e.handler)(cmd, args, r);
            return;
        }
        let line = |t: String| json!({"type": "section", "text": {"type": "mrkdwn", "text": t}});
        let mut blocks = vec![line("*Available Commands:*".into())];
        for e in &self.entries {
            if e.is_admin && !self.is_admin(&cmd.user_id) {
                if let Some(perm) = &e.perm {
                    if perm(&cmd.user_id, &cmd.channel_id) {
                        blocks.push(line(format!("• `{}`: {}", e.name, e.help)));
                    } else {
                        blocks.push(line(format!("• `{}`: (you can't use this here) {}", e.name, e.help)));
                    }
                }
                continue;
            }
            blocks.push(line(format!("• `{}`: {}", e.name, e.help)));
        }
        r.blocks(blocks);
    }
}

/// Body Bolt's `respond` posts to the `response_url`.
pub fn respond_body_text(text: &str) -> Value {
    json!({ "text": text })
}

pub fn respond_body_blocks(blocks: Vec<Value>) -> Value {
    json!({ "blocks": blocks })
}

/// Sends `respond(...)` to the command's `response_url` over the shared HTTP client.
pub struct ResponseUrl {
    pub url: String,
    pub handle: tokio::runtime::Handle,
}

impl ResponseUrl {
    fn post(&self, body: Value) {
        let url = self.url.clone();
        // a reply on its way counts as running work, so a restart waits for it to reach Slack
        let busy = crate::framework::handoff::Busy::start();
        self.handle.spawn(async move {
            let _busy = busy;
            if let Err(e) = crate::http::client().post(url).json(&body).send().await {
                eprintln!("[iz] respond failed: {e}");
            }
        });
    }
}

impl Responder for ResponseUrl {
    fn text(&self, text: &str) {
        self.post(respond_body_text(text));
    }
    fn blocks(&self, blocks: Vec<Value>) {
        self.post(respond_body_blocks(blocks));
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    pub struct Recorder {
        pub texts: Mutex<Vec<String>>,
        pub blocks: Mutex<Vec<Vec<Value>>>,
    }
    impl Responder for Recorder {
        fn text(&self, t: &str) {
            self.texts.lock().unwrap().push(t.to_string());
        }
        fn blocks(&self, b: Vec<Value>) {
            self.blocks.lock().unwrap().push(b);
        }
    }

    fn cmd(user: &str, text: &str) -> Command {
        Command { user_id: user.into(), channel_id: "C1".into(), text: text.into(), response_url: String::new(), trigger_id: String::new() }
    }

    fn echo() -> Handler {
        Arc::new(|_c, args, r| r.text(&format!("args={args:?}")))
    }

    #[test]
    fn dispatches_by_lowercase_first_word_with_the_rest_as_args() {
        let mut iz = IzCommands::new("UADMIN", "nuh uh");
        iz.register("echo", "echo it", false, None, echo());
        let r = Recorder::default();
        iz.dispatch(&cmd("U1", "  ECHO   hello   world  "), &r);
        assert_eq!(r.texts.lock().unwrap()[0], "args=\"hello   world\"");
    }

    #[test]
    fn admin_only_gate() {
        let mut iz = IzCommands::new("UADMIN", "nuh uh");
        let h = iz.admin_only(echo());
        iz.register("secret", "x", true, None, h);
        let r = Recorder::default();
        iz.dispatch(&cmd("U1", "secret"), &r);
        iz.dispatch(&cmd("UADMIN", "secret now"), &r);
        let t = r.texts.lock().unwrap();
        assert_eq!(t[0], "nuh uh");
        assert_eq!(t[1], "args=\"now\"");
    }

    #[test]
    fn an_unconfigured_admin_never_matches_a_missing_slack_actor() {
        let mut iz = IzCommands::new("", "denied");
        let h = iz.admin_only(echo());
        iz.register("secret", "x", true, None, h);
        let r = Recorder::default();
        iz.dispatch(&cmd("", "secret"), &r);
        assert_eq!(*r.texts.lock().unwrap(), ["denied"]);
    }

    #[test]
    fn help_lists_commands_hides_admin_ones_and_honours_perm() {
        let mut iz = IzCommands::new("UADMIN", "nuh uh");
        iz.register("random", "pick one", false, None, echo());
        iz.register("kick", "kick someone", true, None, echo());
        iz.register("channel", "ping", true, Some(Arc::new(|u, c| u == "UCH" && c == "C1")), echo());
        iz.register("channeler", "manage", true, Some(Arc::new(|_, _| false)), echo());
        let text = |blocks: &Vec<Value>| blocks.iter().map(|b| b["text"]["text"].as_str().unwrap().to_string()).collect::<Vec<_>>();

        let r = Recorder::default();
        iz.dispatch(&cmd("U1", ""), &r);
        iz.dispatch(&cmd("UCH", "nonsense"), &r);
        iz.dispatch(&cmd("UADMIN", "help"), &r);
        let all = r.blocks.lock().unwrap();
        assert_eq!(text(&all[0]), ["*Available Commands:*", "• `random`: pick one", "• `channel`: (you can't use this here) ping", "• `channeler`: (you can't use this here) manage"]);
        assert_eq!(text(&all[1]), ["*Available Commands:*", "• `random`: pick one", "• `channel`: ping", "• `channeler`: (you can't use this here) manage"]);
        assert_eq!(text(&all[2]).len(), 5); // the admin sees every command
    }

    #[test]
    fn re_registering_keeps_position() {
        let mut iz = IzCommands::new("A", "x");
        iz.register("a", "1", false, None, echo());
        iz.register("b", "2", false, None, echo());
        iz.register("a", "3", false, None, echo());
        assert_eq!(iz.names(), ["a", "b"]);
    }

    #[test]
    fn respond_bodies_match_bolt() {
        assert_eq!(respond_body_text("hi"), json!({"text": "hi"}));
        assert_eq!(respond_body_blocks(vec![json!({"type": "section"})]), json!({"blocks": [{"type": "section"}]}));
    }
}

#[cfg(test)]
mod slash_alias_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rss_is_feed() {
        let p = |c: &str, t: &str| json!({"command": c, "text": t, "user_id": "U1", "channel_id": "C1", "response_url": "http://x"});
        assert_eq!(Command::from_slash(&p("/iz", "feed list")).unwrap().text, "feed list");
        assert!(Command::from_slash(&p("/other", "x")).is_none());
        // a hyperlink with its own text reaches every command as its plain address
        assert_eq!(Command::from_slash(&p("/iz", "RIP -b <https://x.slack.com/archives/C1/p1000000005000000|top of it>")).unwrap().text, "RIP -b https://x.slack.com/archives/C1/p1000000005000000");
        // text that gets posted or kept as typed keeps its links
        assert_eq!(Command::from_slash(&p("/iz", "channel see <https://x.example|the doc>")).unwrap().text, "channel see <https://x.example|the doc>");
    }
}
