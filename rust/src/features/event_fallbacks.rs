//! No-op catch-all listeners for every subscribed Slack event type (`helpers/event_fallbacks.py`).
//!
//! Bolt only counts a request as handled when a real `@app.event(...)` listener matches it, and runs only the
//! first matching listener, so this module must be registered last: these only receive events nothing else
//! claimed.
use crate::framework::Registry;

pub const SUBSCRIBED_EVENTS: &[&str] = &["app_mention", "channel_left", "group_left", "member_joined_channel", "member_left_channel", "message", "team_join"];

pub fn register(reg: &mut Registry) {
    for event_type in SUBSCRIBED_EVENTS {
        let ty = event_type.to_string();
        reg.event(event_type, move |_, _, _| {
            log::debug!("No handler claimed {ty} event; ignoring");
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::TestApp;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn fallbacks_only_see_events_nothing_else_claimed() {
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let t = TestApp::with("", &[], |reg| {
            reg.event("team_join", move |_, _, _| {
                h.fetch_add(1, Ordering::SeqCst);
            });
            register(reg);
        });
        t.event(json!({"type": "team_join", "user": {"id": "U1"}}));
        t.event(json!({"type": "channel_left", "channel": "C1"}));
        t.event(json!({"type": "message", "channel": "C1", "ts": "1.0"}));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn every_subscribed_event_type_is_registered() {
        let t = TestApp::new("", register);
        // none of these may panic or reach any other handler
        for ty in SUBSCRIBED_EVENTS {
            t.event(json!({"type": ty}));
        }
    }
}
