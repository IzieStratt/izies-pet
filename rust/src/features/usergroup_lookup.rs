//! Reading user groups. Slack has no `usergroups.info` method (it answers `unknown_method`), so one group is
//! found in `usergroups.list`. The list is kept for a minute so pickers, labels and searches don't call Slack on
//! every use; a caller that saves what it reads (a protect baseline) asks for a fresh list.
use crate::framework::Ctx;
use crate::slack::api::{SlackApiExt, SlackError};
use serde_json::{json, Value};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a `usergroups.list` answer is reused.
pub const TTL: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Cache(Mutex<Option<(Instant, Vec<Value>)>>);

/// Every user group in the workspace, disabled ones included. `fresh` skips the cached list (and refreshes it).
pub fn all(app: &Ctx, fresh: bool) -> Result<Vec<Value>, SlackError> {
    let cache = app.globals.ext::<Cache>();
    if !fresh {
        let c = cache.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, groups)) = c.as_ref() {
            if at.elapsed() < TTL {
                return Ok(groups.clone());
            }
        }
    }
    // No lock across the call: a rate-limit wait mustn't hold up the picker's searches (Slack waits ~3 s).
    let r = app.api.bot("usergroups.list", json!({"include_disabled": true}))?;
    let groups: Vec<Value> = r.get("usergroups").and_then(Value::as_array).cloned().unwrap_or_default();
    *cache.0.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), groups.clone()));
    Ok(groups)
}

/// One group by id (the same object `usergroups.list` gives, with `handle`, `name` and `updated_by`).
/// `Ok(None)` when the workspace has no such group.
pub fn find(app: &Ctx, id: &str, fresh: bool) -> Result<Option<Value>, SlackError> {
    Ok(all(app, fresh)?.into_iter().find(|g| g.get("id").and_then(Value::as_str) == Some(id)))
}

/// A group's handle, or its id when it can't be read (labels only, so a failure never stops the caller).
pub fn handle_or_id(app: &Ctx, id: &str) -> String {
    match find(app, id, false) {
        Ok(Some(g)) => g.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty()).unwrap_or(id).to_string(),
        _ => id.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::TestApp;

    fn app() -> TestApp {
        let t = TestApp::new("slack:\n  userid: UADMIN\n", |_| {});
        t.fake.reply_with("usergroups.list", |p| {
            assert_eq!(p["include_disabled"], json!(true));
            Ok(json!({"ok": true, "usergroups": [{"id": "S1", "handle": "pingers", "name": "Pingers"}, {"id": "S2", "handle": "", "name": "No handle"}]}))
        });
        t
    }

    #[test]
    fn finds_a_group_by_id_and_reuses_the_list() {
        let t = app();
        assert_eq!(find(&t.app, "S1", false).unwrap().unwrap()["name"], "Pingers");
        assert!(find(&t.app, "S9", false).unwrap().is_none());
        assert_eq!(t.fake.calls_to("usergroups.list").len(), 1);
        find(&t.app, "S1", true).unwrap();
        assert_eq!(t.fake.calls_to("usergroups.list").len(), 2);
    }

    #[test]
    fn handle_falls_back_to_the_id() {
        let t = app();
        assert_eq!(handle_or_id(&t.app, "S1"), "pingers");
        assert_eq!(handle_or_id(&t.app, "S2"), "S2");
        assert_eq!(handle_or_id(&t.app, "S9"), "S9");
        t.fake.reply_with("usergroups.list", |_| Err(SlackError::Api { error: "missing_scope".into(), response: json!({}) }));
        assert_eq!(handle_or_id(&t.app, "S1"), "pingers"); // still cached
        assert_eq!(handle_or_id(&t.app, "S7"), "S7");
    }

    /// The fake answers like Slack: there is no `usergroups.info`.
    #[test]
    fn slack_has_no_usergroups_info() {
        let t = app();
        assert!(t.app.api.bot("usergroups.info", json!({"usergroup": "S1"})).unwrap_err().is("unknown_method"));
    }
}
