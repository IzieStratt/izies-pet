//! `commands/basic.py`, first half: rip, del.
use crate::features::chan_shared::read_auth;
use crate::framework::{Ctx, IzAccess, Registry};
use crate::slack::api::{Auth, Body, SlackApiExt, SlackError, SlackResult};
use crate::slack::iz::{Command, Responder};
use crate::util::{parse_channel_id, parse_thread_root_ts, parse_thread_ts};
use serde_json::{json, Value};

const RIP_RETRIES: u32 = 5;

#[cfg(test)]
thread_local! {
    pub(crate) static SLEPT: std::cell::RefCell<Vec<f64>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// `time.sleep` that wakes on shutdown; tests record the request on the calling thread instead of waiting.
fn nap(app: &Ctx, secs: f64) {
    #[cfg(test)]
    {
        let _ = app;
        SLEPT.with(|s| s.borrow_mut().push(secs));
    }
    #[cfg(not(test))]
    {
        app.shutdown.sleep(std::time::Duration::from_secs_f64(secs));
    }
}

fn is_ratelimited(e: &SlackError) -> bool {
    e.code() == "ratelimited"
}

/// `max(1, min(Retry-After or 1, 60))`.
fn retry_delay(e: &SlackError) -> f64 {
    let d = match e {
        SlackError::RateLimited { retry_after } => *retry_after as f64,
        _ => 1.0,
    };
    d.clamp(1.0, 60.0)
}

fn call(app: &Ctx, auth: &Auth, method: &str, params: Value) -> SlackResult {
    app.api.call(auth, method, Body::Json(params))
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

// --- rip -----------------------------------------------------------------------------------------------

fn rip(app: &Ctx, _cmd: &Command, args: &str, respond: &dyn Responder) {
    let parts: Vec<&str> = args.split_whitespace().collect();
    let has = |a: &str, b: &str| parts.contains(&a) || parts.contains(&b);
    let bot_only = has("-b", "--bot");
    let no_user = has("-x", "--no-user");
    let (Some(ts), Some(channel_id)) = (parse_thread_root_ts(args), parse_channel_id(args)) else {
        return respond.text("Provide a valid link to the top of the thread.");
    };
    let delete_delay = app.cfg.delete_delay();
    let delete = |auth: &Auth, message: &Value| -> bool {
        for attempt in 0..=RIP_RETRIES {
            match call(app, auth, "chat.delete", json!({"channel": channel_id, "ts": s(message, "ts")})) {
                Ok(_) => {
                    nap(app, delete_delay);
                    return true;
                }
                Err(e) => {
                    if !is_ratelimited(&e) || attempt == RIP_RETRIES {
                        return false;
                    }
                    nap(app, retry_delay(&e));
                }
            }
        }
        false
    };

    let read = read_auth(app);
    let mut messages: Vec<Value> = vec![];
    let mut cursor: Option<String> = None;
    loop {
        let mut p = json!({"channel": channel_id, "ts": ts, "limit": 200});
        if let Some(c) = &cursor {
            p["cursor"] = json!(c);
        }
        match call(app, &read, "conversations.replies", p) {
            Ok(r) => {
                messages.extend(r.get("messages").and_then(Value::as_array).cloned().unwrap_or_default());
                let next = r.pointer("/response_metadata/next_cursor").and_then(Value::as_str).unwrap_or("").to_string();
                let has_more = r.get("has_more").and_then(Value::as_bool).unwrap_or(false);
                if !has_more || next.is_empty() {
                    break;
                }
                cursor = Some(next);
            }
            Err(e) => return respond.text(&format!("Error: {}", e.code())),
        }
    }

    let mut failed = 0;
    let own_bot_id = match app.api.bot("auth.test", json!({})) {
        Ok(r) => r.get("bot_id").and_then(Value::as_str).map(str::to_string),
        Err(e) => {
            log::error!("rip: auth.test failed: {e}");
            return;
        }
    };
    for message in &messages {
        let is_bot = !s(message, "bot_id").is_empty() || s(message, "subtype") == "bot_message";
        let auth = if is_bot {
            if own_bot_id.as_deref().is_none_or(str::is_empty) || Some(s(message, "bot_id")) != own_bot_id.as_deref() {
                continue;
            }
            Auth::Bot
        } else if s(message, "user") == app.cfg.string_or("slack.userid", "") && !bot_only && !no_user {
            if !app.api.has_user_token() {
                continue;
            }
            Auth::User
        } else {
            continue;
        };
        if !delete(&auth, message) {
            failed += 1;
        }
    }

    if failed > 0 {
        respond.text(&format!("Could not delete {failed} message(s) even after retrying."));
    }
}


// --- del -----------------------------------------------------------------------------------------------

fn del(app: &Ctx, _cmd: &Command, args: &str, respond: &dyn Responder) {
    let (Some(ts), Some(channel_id)) = (parse_thread_ts(args), parse_channel_id(args)) else {
        return respond.text("Provide a link to the specific message to delete.");
    };
    if let Err(e) = call(app, &Auth::Bot, "chat.delete", json!({"channel": channel_id, "ts": ts})) {
        // Bot can only delete its own messages; retry with the user token for the rest.
        if !app.api.has_user_token() {
            return respond.text(&format!("Could not delete: {}", e.code()));
        }
        if let Err(ue) = call(app, &Auth::User, "chat.delete", json!({"channel": channel_id, "ts": ts})) {
            respond.text(&format!("Could not delete: {}", ue.code()));
        }
    }
}

pub fn register(reg: &mut Registry) {
    reg.iz_command(
        "rip",
        "rip [link] [-b] [-x] - Delete your and our bot's messages in a thread (-b deletes only our bot's messages; -x/--no-user keeps your messages)",
        IzAccess::Admin,
        |app, c, a, r| rip(app, c, a, r),
    );
    reg.iz_command("del", "del [link] - Delete one message", IzAccess::Admin, |app, c, a, r| del(app, c, a, r));
}

#[cfg(test)]
#[path = "part1_tests.rs"]
mod tests;
