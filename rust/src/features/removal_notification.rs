//! DM the configured owner when this bot is removed from a Slack channel (`helpers/removal_notification.py`).
use crate::config::py_format;
use crate::features::groundskeeper::health_monitor::report_error;
use crate::framework::{Ctx, Registry};
use crate::slack::api::{SlackApiExt, SlackError};
use serde_json::{json, Value};
use std::sync::Mutex;

pub struct RemovalNotifier {
    enabled: bool,
    owner_user_id: String,
    message: String,
    bot_user_id: Mutex<Option<String>>,
}

impl RemovalNotifier {
    pub fn new(app: &Ctx) -> Self {
        let c = &app.cfg;
        let owner = ["removal_notification.owner_user_id", "slack.admin_user", "slack.userid"].iter().map(|k| c.string_or(k, "")).find(|s| !s.is_empty()).unwrap_or_default();
        RemovalNotifier {
            enabled: c.bool_at("removal_notification.enabled", true),
            owner_user_id: owner.trim().to_string(),
            message: c.string_or("removal_notification.message", ":wave: I was removed from {channel_name} (`{channel_id}`)."),
            bot_user_id: Mutex::new(None),
        }
    }

    fn bot_user_id(&self, app: &Ctx) -> Option<String> {
        let mut cached = self.bot_user_id.lock().unwrap();
        if cached.is_none() {
            match app.api.bot("auth.test", json!({})) {
                Ok(r) => *cached = r.get("user_id").and_then(Value::as_str).map(str::to_string),
                Err(e) => {
            report_error(app, "removal-notification auth_test failed", &e.to_string(), "removal_notification");
            println!("[removal-notification] auth_test failed: {e}");
        }
            }
        }
        cached.clone()
    }

    pub fn handle_event(&self, app: &Ctx, event: &Value) {
        if !self.enabled || self.owner_user_id.is_empty() {
            return;
        }
        let user = event.get("user").and_then(Value::as_str);
        if user.is_none() || user != self.bot_user_id(app).as_deref() {
            return;
        }
        let channel_id = event.get("channel").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if channel_id.is_empty() {
            return;
        }
        let mut channel_name = channel_id.clone();
        match app.api.bot("conversations.info", json!({"channel": channel_id})) {
            Ok(info) => {
                channel_name = info.pointer("/channel/name").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(&channel_id).to_string();
            }
            Err(e @ SlackError::Api { .. }) => {
                // Slack commonly revokes channel access before delivering this event.
                if !matches!(e.code(), "channel_not_found" | "not_in_channel") {
                    report_error(app, "removal-notification channel lookup failed", &e.code(), "removal_notification");
                    println!("[removal-notification] Channel lookup failed: {}", e.code());
                }
            }
            Err(e) => {
                report_error(app, "removal-notification channel lookup failed", &e.to_string(), "removal_notification");
                println!("[removal-notification] Channel lookup failed: {e}");
            }
        }
        let text = py_format(&self.message, &[("channel_id", &channel_id), ("channel_name", &channel_name)]);
        let mut to = vec![self.owner_user_id.clone()];
        if app.admin_switch("admins_get_alerts") {
            to.extend(app.alert_admins().into_iter().filter(|a| *a != self.owner_user_id));
        }
        for user in to {
            self.dm(app, &user, &text);
        }
    }

    fn dm(&self, app: &Ctx, user: &str, text: &str) {
        let dm = match app.api.bot("conversations.open", json!({"users": user})) {
            Ok(r) => r,
            Err(e @ SlackError::Api { .. }) => {
                report_error(app, "removal-notification DM failed", &e.code(), "removal_notification");
                return println!("[removal-notification] DM failed: {}", e.code());
            }
            Err(e) => {
                report_error(app, "removal-notification DM failed", &e.to_string(), "removal_notification");
                return println!("[removal-notification] DM failed: {e}");
            }
        };
        let Some(dm_id) = dm.pointer("/channel/id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return println!("[removal-notification] Invalid message template: Slack did not return a DM channel");
        };
        if let Err(e) = app.api.bot("chat.postMessage", json!({"channel": dm_id, "text": text})) {
            match e {
                SlackError::Api { .. } => {
                    report_error(app, "removal-notification DM failed", &e.code(), "removal_notification");
                    println!("[removal-notification] DM failed: {}", e.code())
                }
                _ => {
                    report_error(app, "removal-notification DM failed", &e.to_string(), "removal_notification");
                    println!("[removal-notification] DM failed: {e}");
                }
            }
        }
    }
}

pub fn register(reg: &mut Registry) {
    let notifier = RemovalNotifier::new(&reg.app());
    reg.on_event("member_left_channel", move |app, event, _| notifier.handle_event(app, event));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::TestApp;

    const CFG: &str = "removal_notification:\n  owner_user_id: UOWNER\n  message: \"removed from {channel_name} ({channel_id})\"\n";

    fn setup(cfg: &str) -> TestApp {
        let t = TestApp::new(cfg, register);
        t.fake.reply_with("auth.test", |_| Ok(json!({"ok": true, "user_id": "UBOT00001"})));
        t.fake.reply_with("conversations.open", |_| Ok(json!({"ok": true, "channel": {"id": "DOWNER"}})));
        t
    }

    fn left(t: &TestApp, user: &str, channel: &str) {
        t.event(json!({"type": "member_left_channel", "user": user, "channel": channel}));
    }

    /// tests/test_removal_notification.py
    #[test]
    fn test_dms_owner_when_bot_is_removed() {
        let t = setup(CFG);
        t.fake.reply_with("conversations.info", |p| Ok(json!({"ok": true, "channel": {"id": p["channel"], "name": "music"}})));
        left(&t, "UBOT00001", "C123");
        assert_eq!(t.fake.calls_to("conversations.open"), [json!({"users": "UOWNER"})]);
        assert_eq!(t.fake.messages(), [json!({"channel": "DOWNER", "text": "removed from music (C123)"})]);
    }

    #[test]
    fn test_ignores_other_members_leaving() {
        let t = setup(CFG);
        left(&t, "USOMEONE", "C123");
        assert!(t.fake.messages().is_empty());
    }

    #[test]
    fn test_uses_channel_id_when_lookup_fails() {
        let t = setup(CFG);
        t.fake.fail("conversations.info", "channel_not_found");
        left(&t, "UBOT00001", "C404");
        assert_eq!(t.fake.calls_to("conversations.open"), [json!({"users": "UOWNER"})]);
        assert_eq!(t.fake.messages(), [json!({"channel": "DOWNER", "text": "removed from C404 (C404)"})]);
    }

    #[test]
    fn test_can_be_disabled() {
        let t = setup("removal_notification:\n  enabled: false\n  owner_user_id: UOWNER\n");
        left(&t, "UBOT00001", "C123");
        assert!(t.fake.messages().is_empty());
    }
}
