//! The `purge_messages` message shortcut (`commands/basic.py`).
use crate::features::chan_shared::fetch_thread_messages;
use crate::framework::{Ctx, Interaction, Registry};
use crate::slack::api::{Auth, SlackApiExt, SlackError};
use serde_json::{json, Value};
use std::time::Duration;

#[cfg(test)]
thread_local! {
    static DELAYS: std::cell::RefCell<Vec<f64>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// `time.sleep`: wakes on shutdown, and is skipped in unit tests so they do not wait.
fn delay(app: &Ctx, secs: f64) {
    #[cfg(test)]
    DELAYS.with(|d| d.borrow_mut().push(secs));
    if cfg!(test) || secs <= 0.0 {
        return;
    }
    app.shutdown.sleep(Duration::from_secs_f64(secs));
}

/// `e.response.get("error", ...)` for a `SlackApiError`.
fn code(e: &SlackError) -> String {
    e.code().to_string()
}

// ------------------------------------------------------------------------------------------------------------
// purge_messages shortcut

pub(crate) fn purge_messages(app: &Ctx, i: &Interaction) {
    let user_id = i.user_id().to_string();
    let admin = app.admin_user();
    if !app.has_own_tools(&user_id) || !app.api.has_user_token() {
        return;
    }
    let message = i.payload.get("message").cloned().unwrap_or(json!({}));
    let target_ts = message.get("ts").and_then(Value::as_str).unwrap_or("").to_string();
    let channel_id = i.payload.pointer("/channel/id").and_then(Value::as_str).unwrap_or("").to_string();
    let thread_ts = message.get("thread_ts").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    if target_ts.is_empty() || channel_id.is_empty() {
        return;
    }
    println!("[purge] Starting purge by {user_id} in {channel_id}, target={target_ts}, thread={}", thread_ts.clone().unwrap_or_else(|| "None".into()));
    let ephemeral = |text: &str| {
        let _ = app.api.bot("chat.postEphemeral", json!({"channel": channel_id, "user": user_id, "text": text}));
    };
    let mut to_delete: Vec<String> = vec![];
    let res: Result<(), SlackError> = (|| {
        if let Some(t) = &thread_ts {
            let msgs = fetch_thread_messages(app, &Auth::User, &channel_id, t)?;
            let mut found = false;
            for m in msgs {
                if m.get("ts").and_then(Value::as_str) == Some(&target_ts) {
                    found = true;
                }
                if found && m.get("user").and_then(Value::as_str) == Some(&admin) {
                    to_delete.push(m.get("ts").and_then(Value::as_str).unwrap_or("").to_string());
                }
            }
            to_delete.reverse();
        } else {
            let mut cursor: Option<String> = None;
            loop {
                let mut p = json!({"channel": channel_id, "oldest": target_ts, "inclusive": true, "limit": 200});
                if let Some(c) = &cursor {
                    p["cursor"] = json!(c);
                }
                let r = app.api.user("conversations.history", p)?;
                for m in r.get("messages").and_then(Value::as_array).cloned().unwrap_or_default() {
                    if m.get("user").and_then(Value::as_str) == Some(&admin) {
                        to_delete.push(m.get("ts").and_then(Value::as_str).unwrap_or("").to_string());
                    }
                }
                cursor = r.pointer("/response_metadata/next_cursor").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
                if cursor.is_none() {
                    break;
                }
            }
        }
        Ok(())
    })();
    if let Err(e) = res {
        println!("[purge] Slack API error: {}", code(&e));
        return ephemeral(&format!("Purge failed: {}", code(&e)));
    }
    if to_delete.is_empty() {
        return ephemeral("No messages of yours found to purge.");
    }
    let mut deleted = 0;
    for ts in &to_delete {
        match app.api.user("chat.delete", json!({"channel": channel_id, "ts": ts})) {
            Ok(_) => {
                deleted += 1;
                delay(app, app.cfg.delete_delay());
            }
            Err(e) => println!("[purge] Failed to delete {ts}: {}", code(&e)),
        }
    }
    ephemeral(&format!("Purged {deleted}/{} of your messages.", to_delete.len()));
}

pub fn register(reg: &mut Registry) {
    reg.shortcut("purge_messages", purge_messages);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::TestApp;


    fn cfg() -> &'static str {
        "slack:\n  userid: UADMIN\n"
    }

    // --- purgechannel ---------------------------------------------------------------------------------

    // --- kick -----------------------------------------------------------------------------------------

    // --- purge_messages shortcut ----------------------------------------------------------------------

    #[test]
    fn purge_messages_deletes_admin_messages_from_target_on() {
        let t = TestApp::new(cfg(), super::register);
        t.fake.reply("conversations.history", json!({"ok": true, "messages": [{"ts": "3", "user": "UADMIN"}, {"ts": "2", "user": "U2"}, {"ts": "1", "user": "UADMIN"}]}));
        t.shortcut("purge_messages", json!({"user": {"id": "UADMIN"}, "channel": {"id": "C1"}, "message": {"ts": "1"}}));
        assert_eq!(t.fake.calls_to("chat.delete").len(), 2);
        assert_eq!(t.fake.calls_to("chat.postEphemeral")[0]["text"], "Purged 2/2 of your messages.");
        t.fake.clear();
        t.shortcut("purge_messages", json!({"user": {"id": "U2"}, "channel": {"id": "C1"}, "message": {"ts": "1"}}));
        assert!(t.fake.calls().is_empty());
    }

    // --- addmetoallchannels ---------------------------------------------------------------------------

}
