//! Tests for part1 (ported from tests/test_unpin.py, tests/test_cleanup.py and the part of
//! tests/test_commands.py that covers these commands).
use super::*;
use crate::testkit::TestApp;

const ADMIN: &str = "UADMIN";
const MAIN_GROUP: &str = "SMAIN00001";
const CHANNEL: &str = "C0000000000";

fn tmp(name: &str) -> String {
    std::env::temp_dir().join(format!("ms-part1-{}-{name}", std::process::id())).to_str().unwrap().to_string()
}

fn app(name: &str) -> TestApp {
    let cfg = format!(
        "slack:\n  userid: {ADMIN}\n  hack-cuddle-ping_pinggroup_id: {MAIN_GROUP}\n  izie_noms_channel: {CHANNEL}\n  autojoin_ping_group_ids: [{MAIN_GROUP}, S0EXAMPLE01]\nautojoin:\n  ping_group_state_file: {}\nsettings:\n  test_send_delay: 1.2\n",
        tmp(name)
    );
    SLEPT.with(|s| s.borrow_mut().clear());
    TestApp::new(&cfg, register)
}

fn slept() -> Vec<f64> {
    SLEPT.with(|s| s.borrow().clone())
}

// --- tests/test_unpin.py -----------------------------------------------------------------------------

// --- tests/test_cleanup.py ---------------------------------------------------------------------------

// --- tests/test_commands.py (TestIzTestCommand, TestAdminOnly, TestRegistry, TestPingGroupParsing) -----

// --- other commands (no pytest file) -----------------------------------------------------------------

#[test]
fn del_retries_with_the_user_token() {
    let t = app("del1");
    t.fake.fail("chat.delete", "cant_delete_message");
    let r = t.slash(ADMIN, "C1", "del https://x.slack.com/archives/C0123ABC/p1700000000123456");
    assert!(r.texts().is_empty());
    let calls = t.fake.full_calls_to("chat.delete");
    assert_eq!(calls.len(), 2);
    assert_eq!((calls[0].auth.clone(), calls[1].auth.clone()), (Auth::Bot, Auth::User));
    assert_eq!(calls[1].params, json!({"channel": "C0123ABC", "ts": "1700000000.123456"}));
    assert_eq!(t.slash(ADMIN, "C1", "del nonsense").texts(), ["Provide a link to the specific message to delete."]);
}

#[test]
fn rip_deletes_own_bot_and_user_messages_and_leaves_others() {
    let t = app("rip1");
    t.fake.reply("auth.test", json!({"ok": true, "bot_id": "BOWN"}));
    t.fake.reply(
        "conversations.replies",
        json!({"ok": true, "messages": [
            {"ts": "1.0", "bot_id": "BOWN"},
            {"ts": "2.0", "user": ADMIN},
            {"ts": "3.0", "bot_id": "BOTHER"},
            {"ts": "4.0", "user": "USOMEONE"},
        ]}),
    );
    let r = t.slash(ADMIN, "C1", "rip https://x.slack.com/archives/C0123ABC/p1700000000123456");
    assert!(r.texts().is_empty());
    let del: Vec<_> = t.fake.full_calls_to("chat.delete").iter().map(|c| (c.auth.clone(), c.params["ts"].as_str().unwrap().to_string())).collect();
    assert_eq!(del, [(Auth::Bot, "1.0".to_string()), (Auth::User, "2.0".to_string())]);
    assert_eq!(slept(), [1.2, 1.2]);
}

#[test]
fn rip_flags_and_failures() {
    let t = app("rip2");
    t.fake.reply("auth.test", json!({"ok": true, "bot_id": "BOWN"}));
    t.fake.reply("conversations.replies", json!({"ok": true, "messages": [{"ts": "1.0", "bot_id": "BOWN"}, {"ts": "2.0", "user": ADMIN}, {"ts": "3.0", "bot_id": "BOTHER"}]}));
    for _ in 0..=RIP_RETRIES {
        t.fake.fail("chat.delete", "ratelimited");
    }
    let r = t.slash(ADMIN, "C1", "rip -b https://x.slack.com/archives/C0123ABC/p1700000000123456");
    assert_eq!(r.texts(), ["Could not delete 1 message(s) even after retrying."]);
    assert_eq!(t.fake.calls_to("chat.delete").len(), 6);
    assert_eq!(t.slash(ADMIN, "C1", "rip").texts(), ["Provide a valid link to the top of the thread."]);
}
