//! Adds people who join a monitored channel to its ping groups, and handles the join and leave buttons.
//!
//! Cross-module API (used by basic_commands and watchall): the `pub fn`s below.
use super::chan_shared::{chan, save_known_ping_group_members, IGNORE_BOTS_IN_AUTOJOIN};
use crate::config::py_format;
use crate::features::groundskeeper::health_monitor::report_error;
use crate::framework::{App, Ctx, Registry};
use crate::slack::api::{SlackApiExt, SlackError};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};

// --- config (lazily, with the shared.py defaults) ---------------------------------------------------------

fn acfg(app: &App, key: &str, default: &str) -> String {
    app.cfg.str_at(&format!("autojoin.{key}")).map(str::to_string).unwrap_or_else(|| default.to_string())
}

fn monitor_channels(app: &App) -> Vec<String> {
    app.cfg.str_list_at("autojoin.monitor_channels")
}

fn autojoin_enabled(app: &App) -> bool {
    app.cfg.bool_at("autojoin.enabled", true)
}

fn ping_group_id(app: &App) -> String {
    app.cfg.ping_group_id()
}

fn ping_group_ids(app: &App) -> Vec<String> {
    app.cfg.autojoin_ping_group_ids()
}

const LEAVE_MESSAGE: &str = "you've been removed from the ping groups. you can rejoin by joining the channel again.";
const ALREADY_IN_MESSAGE: &str = "you're not in any ping group so i can't remove you lol";

fn leave_message(app: &App) -> String {
    acfg(app, "leave_message", LEAVE_MESSAGE)
}
fn already_in_message(app: &App) -> String {
    acfg(app, "already_in_message", ALREADY_IN_MESSAGE)
}
fn leave_button_text(app: &App) -> String {
    acfg(app, "leave_button_text", "Leave ping-group")
}
fn left_admin_message(app: &App) -> String {
    acfg(app, "ping_group_left_admin", ":eyes: <@{user_id}> ({user_name}) left the ping groups")
}
fn joined_admin_message(app: &App) -> String {
    acfg(app, "ping_group_joined_admin", ":tada: <@{user_id}> ({user_name}) joined the ping groups")
}
fn channel_left_admin(app: &App) -> String {
    acfg(app, "channel_left_admin", ":wave: <@{user_id}> ({user_name}) left {channel_name}")
}
fn channel_joined_admin(app: &App) -> String {
    acfg(app, "channel_joined_admin", ":tada: <@{user_id}> ({user_name}) joined {channel_name}")
}
fn channel_left_removed_dm(app: &App) -> String {
    acfg(app, "channel_left_removed_dm", ":eyes: hey it looks like you are no longer in <#{channel_id}>! i've removed you from the ping group :D")
}
fn welcome_message(app: &App) -> String {
    acfg(app, "welcome_message", "hihihihi!!! welcome to my channel, i've gone ahead and added you to {groups}, i dont ping often but if u wanna leave u can click this button right here :blush:")
}
fn shortcut_no_mention(app: &App) -> String {
    acfg(app, "shortcut_no_mention", "this message doesn't have any ping group mentions :cry:")
}
fn shortcut_added(app: &App) -> String {
    acfg(app, "shortcut_added", ":smile: added to <!subteam^{ug_id}|usergroup>")
}
fn shortcut_already(app: &App) -> String {
    acfg(app, "shortcut_already", ":joy: already in <!subteam^{ug_id}|usergroup>")
}
fn shortcut_failed(app: &App) -> String {
    acfg(app, "shortcut_failed", ":x: couldn't add to <!subteam^{ug_id}|usergroup> ({error})")
}
fn shortcut_leave_removed(app: &App) -> String {
    acfg(app, "shortcut_leave_removed", ":smile: removed from <!subteam^{ug_id}|usergroup>")
}
fn shortcut_leave_not_in(app: &App) -> String {
    acfg(app, "shortcut_leave_not_in", ":joy: you're not in <!subteam^{ug_id}|usergroup>")
}
fn shortcut_leave_failed(app: &App) -> String {
    acfg(app, "shortcut_leave_failed", ":x: couldn't remove from <!subteam^{ug_id}|usergroup> ({error})")
}

// --- helpers ----------------------------------------------------------------------------------------------

fn s<'a>(v: &'a Value, ptr: &str) -> &'a str {
    v.pointer(ptr).and_then(Value::as_str).unwrap_or("")
}

fn name_or_id(info: &Value, id: &str) -> String {
    info.pointer("/user/name").and_then(Value::as_str).unwrap_or(id).to_string()
}

fn post_message(app: &App, channel: &str, text: &str) -> Result<Value, SlackError> {
    app.api.bot("chat.postMessage", json!({"channel": channel, "text": text}))
}

fn post_ephemeral(app: &App, channel: &Value, user: &str, text: &str) -> Result<Value, SlackError> {
    app.api.bot("chat.postEphemeral", json!({"channel": channel, "user": user, "text": text}))
}

fn users_list(app: &App, group: &str) -> Result<Vec<String>, SlackError> {
    let r = app.api.bot("usergroups.users.list", json!({"usergroup": group}))?;
    Ok(r.get("users").and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default())
}

fn users_update(app: &App, group: &str, users: &[String]) -> Result<Value, SlackError> {
    app.api.bot("usergroups.users.update", json!({"usergroup": group, "users": users.join(",")}))
}

fn api_err(e: &SlackError) -> String {
    match e {
        SlackError::Api { .. } => e.code().to_string(),
        _ => "unknown_error".to_string(),
    }
}

/// `_is_ignored_bot`.
pub fn is_ignored_bot(user_info: &Value) -> bool {
    let data = user_info.get("user").cloned().unwrap_or(json!({}));
    let name = data.get("name").and_then(Value::as_str).unwrap_or("").to_lowercase();
    let real = data.get("real_name").and_then(Value::as_str).unwrap_or("").to_lowercase();
    if data.get("is_bot").and_then(Value::as_bool).unwrap_or(false) {
        return true;
    }
    IGNORE_BOTS_IN_AUTOJOIN.iter().any(|b| name.contains(b) || real.contains(b))
}

/// `_is_user_in_ping_group`: None when the lookup failed.
pub fn is_user_in_ping_group(app: &Ctx, user_id: &str, group_id: Option<&str>) -> Option<bool> {
    let g = group_id.map(str::to_string).unwrap_or_else(|| ping_group_id(app));
    users_list(app, &g).ok().map(|u| u.iter().any(|x| x == user_id))
}

fn remember_members(app: &Ctx, group_id: &str, members: BTreeSet<String>) {
    let st = chan(app);
    let mut km = st.known_members.lock().unwrap();
    let map = km.get_or_insert_with(HashMap::new);
    map.insert(group_id.to_string(), members);
    save_known_ping_group_members(app, map);
}

/// `_add_user_to_ping_group`: `(Some(true)/Some(false)/None, reason)`.
pub fn add_user_to_ping_group(app: &Ctx, user_id: &str, group_id: Option<&str>) -> (Option<bool>, String) {
    let group_id = group_id.map(str::to_string).unwrap_or_else(|| ping_group_id(app));
    match is_user_in_ping_group(app, user_id, Some(&group_id)) {
        Some(true) => return (Some(false), "already_in_group".into()),
        None => return (None, "failed_to_check".into()),
        Some(false) => {}
    }
    let run = || -> Result<(), SlackError> {
        let mut existing = users_list(app, &group_id)?;
        existing.push(user_id.to_string());
        users_update(app, &group_id, &existing)?;
        remember_members(app, &group_id, existing.into_iter().collect());
        Ok(())
    };
    match run() {
        Ok(()) => (Some(true), "added".into()),
        Err(e) => (None, api_err(&e)),
    }
}

/// The hack-cuddle ping group is only added to and removed from by join/leave events in #izie-noms.
/// Every other autojoin group is unrestricted.
pub(crate) fn group_allowed_in_channel(app: &App, group_id: &str, channel_id: &str) -> bool {
    let hack_cuddle = app.cfg.str_at("slack.hack-cuddle-ping_pinggroup_id").unwrap_or("S0123456789");
    let izie_noms = app.cfg.str_at("slack.izie_noms_channel").unwrap_or("");
    group_id != hack_cuddle || channel_id == izie_noms
}

pub(crate) fn may_join_group(app: &Ctx, actor: &str, group: &str, channel: &str) -> bool {
    !actor.is_empty() && (app.is_admin(actor) || (group_allowed_in_channel(app, group, channel) &&
        (ping_group_ids(app).iter().any(|configured| configured == group))))
}

/// Adds `user_id` to the autojoin groups for a join event in `channel_id`.
fn add_user_to_groups_for_channel(app: &Ctx, user_id: &str, channel_id: &str) -> Vec<(String, (Option<bool>, String))> {
    ping_group_ids(app)
        .into_iter()
        .filter(|g| group_allowed_in_channel(app, g, channel_id))
        .map(|g| { let r = add_user_to_ping_group(app, user_id, Some(&g)); (g, r) })
        .collect()
}

/// Removes `user_id` from the autojoin groups that `channel_id` is allowed to change. Returns the groups removed from.
fn remove_user_from_groups_for_channel(app: &Ctx, user_id: &str, channel_id: &str) -> Vec<String> {
    ping_group_ids(app)
        .into_iter()
        .filter(|g| group_allowed_in_channel(app, g, channel_id))
        .filter(|g| remove_user_from_ping_group(app, user_id, Some(g)).0 == Some(true))
        .collect()
}

/// `_remove_user_from_ping_group`.
pub fn remove_user_from_ping_group(app: &Ctx, user_id: &str, group_id: Option<&str>) -> (Option<bool>, String) {
    let group_id = group_id.map(str::to_string).unwrap_or_else(|| ping_group_id(app));
    match is_user_in_ping_group(app, user_id, Some(&group_id)) {
        Some(false) => return (Some(false), "not_in_group".into()),
        None => return (None, "failed_to_check".into()),
        Some(true) => {}
    }
    let run = || -> Result<(), SlackError> {
        let mut existing = users_list(app, &group_id)?;
        if let Some(i) = existing.iter().position(|u| u == user_id) {
            existing.remove(i);
        }
        users_update(app, &group_id, &existing)?;
        remember_members(app, &group_id, existing.into_iter().collect());
        Ok(())
    };
    match run() {
        Ok(()) => (Some(true), "removed".into()),
        Err(e) => (None, api_err(&e)),
    }
}

/// `_remove_user_from_all_autojoin_ping_groups`.
pub fn remove_user_from_all_autojoin_ping_groups(app: &Ctx, user_id: &str) -> Vec<(String, (Option<bool>, String))> {
    ping_group_ids(app).into_iter().map(|g| { let r = remove_user_from_ping_group(app, user_id, Some(&g)); (g, r) }).collect()
}

/// `_format_removed_admin_message`.
pub fn format_removed_admin_message(user_id: &str, display_name: &str, results: &[(String, (Option<bool>, String))]) -> String {
    let removed: Vec<&String> = results.iter().filter(|(_, (ok, _))| *ok == Some(true)).map(|(g, _)| g).collect();
    let failed: Vec<(&String, &String)> = results.iter().filter(|(_, (ok, _))| ok.is_none()).map(|(g, (_, r))| (g, r)).collect();
    let groups = removed.iter().map(|g| format!("<!subteam^{g}>")).collect::<Vec<_>>().join(", ");
    let mut text = format!(":smile: Removed <@{user_id}> ({display_name}) from {groups}");
    if !failed.is_empty() {
        let errors = failed.iter().map(|(g, r)| format!("<!subteam^{g}> ({r})")).collect::<Vec<_>>().join(", ");
        text += &format!(" - couldn't check {errors}");
    }
    text
}

fn collect_subteam_ids(obj: &Value, re: &Regex, out: &mut BTreeSet<String>) {
    match obj {
        Value::Object(m) => {
            if m.get("type").and_then(Value::as_str) == Some("usergroup") {
                if let Some(ug) = m.get("usergroup_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    out.insert(ug.to_string());
                }
            }
            for v in m.values() {
                match v {
                    Value::Object(_) | Value::Array(_) => collect_subteam_ids(v, re, out),
                    Value::String(t) => {
                        for c in re.captures_iter(t) {
                            out.insert(c[1].to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|v| collect_subteam_ids(v, re, out)),
        _ => {}
    }
}

/// `_collect_subteam_ids`.
pub fn collect_subteam_ids_of(obj: &Value) -> BTreeSet<String> {
    let re = Regex::new(r"<!subteam\^([A-Z0-9]+)\|").unwrap();
    let mut out = BTreeSet::new();
    collect_subteam_ids(obj, &re, &mut out);
    out
}

/// `_get_usergroup_handle` (falls back to the id on error). Only used in labels and messages; read from
/// `usergroups.list`, since Slack has no `usergroups.info`.
pub fn get_usergroup_handle(app: &Ctx, ug_id: &str) -> String {
    crate::features::usergroup_lookup::handle_or_id(app, ug_id)
}

fn remember_member_change(app: &Ctx, ug_id: &str, user_id: &str, add: bool) {
    if !ping_group_ids(app).iter().any(|g| g == ug_id) {
        return;
    }
    let st = chan(app);
    let mut km = st.known_members.lock().unwrap();
    if let Some(map) = km.as_mut() {
        let e = map.entry(ug_id.to_string()).or_default();
        if add { e.insert(user_id.to_string()); } else { e.remove(user_id); }
        save_known_ping_group_members(app, map);
    }
}

/// `_add_user_to_usergroup`: "already" | "added".
pub fn add_user_to_usergroup(app: &Ctx, ug_id: &str, user_id: &str) -> Result<String, SlackError> {
    let mut existing = users_list(app, ug_id)?;
    if existing.iter().any(|u| u == user_id) {
        return Ok("already".into());
    }
    existing.push(user_id.to_string());
    users_update(app, ug_id, &existing)?;
    remember_member_change(app, ug_id, user_id, true);
    Ok("added".into())
}

/// `_remove_user_from_usergroup`: "not_in" | "removed".
pub fn remove_user_from_usergroup(app: &Ctx, ug_id: &str, user_id: &str) -> Result<String, SlackError> {
    let mut existing = users_list(app, ug_id)?;
    let Some(i) = existing.iter().position(|u| u == user_id) else { return Ok("not_in".into()) };
    existing.remove(i);
    users_update(app, ug_id, &existing)?;
    remember_member_change(app, ug_id, user_id, false);
    Ok("removed".into())
}

/// `_render_group_choice_blocks`.
pub fn render_group_choice_blocks(title: &str, action_id: &str, group_choices: &[(String, String)], include_all: bool, all_group_ids: &[String]) -> Value {
    let mut blocks = vec![json!({"type": "section", "text": {"type": "mrkdwn", "text": title}})];
    let mut elements = vec![];
    if include_all {
        elements.push(json!({"type": "button", "text": {"type": "plain_text", "text": "All groups"}, "value": format!("all:{}", all_group_ids.join(",")), "action_id": action_id}));
    }
    for (ug_id, handle) in group_choices {
        elements.push(json!({"type": "button", "text": {"type": "plain_text", "text": format!("@{handle}")}, "value": ug_id, "action_id": action_id}));
    }
    if !elements.is_empty() {
        elements.truncate(25);
        blocks.push(json!({"type": "actions", "elements": elements}));
    }
    Value::Array(blocks)
}

// --- events -----------------------------------------------------------------------------------------------

fn channel_name_of(app: &App, channel_id: &str) -> String {
    match app.api.bot("conversations.info", json!({"channel": channel_id})) {
        Ok(r) => r.pointer("/channel/name").and_then(Value::as_str).unwrap_or(channel_id).to_string(),
        Err(_) => channel_id.to_string(),
    }
}

fn user_info_of(app: &App, user_id: &str) -> Result<Value, SlackError> {
    app.api.bot("users.info", json!({"user": user_id}))
}

/// `handle_member_left_channel`.
pub fn handle_member_left_channel(app: &Ctx, event: &Value) {
    let channel_id = s(event, "/channel");
    let user_id = s(event, "/user");
    if !monitor_channels(app).iter().any(|c| c == channel_id) || user_id.is_empty() {
        return;
    }
    let channel_name = channel_name_of(app, channel_id);
    let display_name = match user_info_of(app, user_id) {
        Ok(i) => name_or_id(&i, user_id),
        Err(_) => user_id.to_string(),
    };
    for admin in app.alert_admins() {
        let admin_text = py_format(&channel_left_admin(app), &[("user_id", user_id), ("user_name", &display_name), ("channel_name", &channel_name)]);
        let _ = app.api.bot("chat.postMessage", json!({"channel": admin, "text": admin_text, "blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": admin_text}}]}));
    }
    // Leaving the channel removes the user from the groups this channel controls. No offer, no button.
    let removed = remove_user_from_groups_for_channel(app, user_id, channel_id);
    if removed.is_empty() {
        return;
    }
    let text = py_format(&channel_left_removed_dm(app), &[("channel_id", channel_id)]);
    let _ = app.api.bot("chat.postMessage", json!({"channel": user_id, "text": text}));
}

/// `handle_member_joined_channel`.
pub fn handle_member_joined_channel(app: &Ctx, event: &Value) {
    let channel_id = s(event, "/channel");
    let user_id = s(event, "/user");
    if channel_id.is_empty() || user_id.is_empty() || !monitor_channels(app).iter().any(|c| c == channel_id) {
        return;
    }
    println!("[member_joined] user={user_id} channel={channel_id}");
    let channel_name = channel_name_of(app, channel_id);
    let user_info = user_info_of(app, user_id);
    let display_name = match &user_info {
        Ok(i) => name_or_id(i, user_id),
        Err(_) => user_id.to_string(),
    };
    for admin in app.alert_admins() {
        let _ = post_message(app, &admin, &py_format(&channel_joined_admin(app), &[("user_id", user_id), ("user_name", &display_name), ("channel_name", &channel_name)]));
    }
    if !autojoin_enabled(app) {
        return;
    }
    // Python hits a NameError here when users.info failed; treat that as "not a bot".
    if let Ok(i) = &user_info {
        if is_ignored_bot(i) {
            return;
        }
    }
    let mut added = vec![];
    for (group_id, (success, result)) in add_user_to_groups_for_channel(app, user_id, channel_id) {
        match success {
            None => {
                report_error(app, "autojoin add failed", &format!("{user_id} to {group_id}: {result}"), "autojoin");
                println!("[autojoin] Failed to check/add {user_id} to {group_id}: {result}")
            }
            Some(true) => added.push(group_id),
            Some(false) => println!("[autojoin] {user_id} already in {group_id}"),
        }
    }
    if added.is_empty() {
        return;
    }
    println!("[autojoin] Added {user_id} to {} ping group(s)", added.len());
    let groups = added.iter().map(|g| format!("<!subteam^{g}>")).collect::<Vec<_>>().join(" ");
    let text = py_format(&welcome_message(app), &[("groups", &groups)]);
    let r = app.api.bot("chat.postEphemeral", json!({
        "channel": channel_id, "user": user_id, "text": text,
        "blocks": [
            {"type": "section", "text": {"type": "mrkdwn", "text": text}},
            {"type": "actions", "elements": [{
                "type": "button",
                "text": {"type": "plain_text", "text": leave_button_text(app)},
                "style": "danger",
                "action_id": "leave_ping_group",
                "value": added.join(","),
            }]},
        ],
    }));
    if let Err(e) = r {
        report_error(app, "autojoin welcome failed", &format!("{user_id}: {e}"), "autojoin");
        println!("[autojoin] Failed to send welcome message to {user_id}: {e}");
    }
    for admin in app.alert_admins() {
        let _ = post_message(app, &admin, &py_format(&joined_admin_message(app), &[("user_id", user_id), ("user_name", &display_name)]));
    }
}

// --- actions ----------------------------------------------------------------------------------------------

fn any_ok(results: &[(String, (Option<bool>, String))]) -> bool {
    results.iter().any(|(_, (ok, _))| *ok == Some(true))
}

fn channel_value(p: &Value) -> Value {
    p.pointer("/channel/id").cloned().unwrap_or(Value::Null)
}

/// `handle_leave_ping_group`.
pub fn handle_leave_ping_group(app: &Ctx, body: &Value) {
    let user_id = s(body, "/user/id");
    if user_id.is_empty() {
        return;
    }
    let offered = s(body, "/actions/0/value");
    let all = ping_group_ids(app);
    let group_ids: Vec<&str> = offered.split(',').filter(|g| all.iter().any(|a| a == g)).collect();
    let results: Vec<(String, (Option<bool>, String))> = if !group_ids.is_empty() {
        group_ids.iter().map(|g| (g.to_string(), remove_user_from_ping_group(app, user_id, Some(g)))).collect()
    } else {
        remove_user_from_all_autojoin_ping_groups(app, user_id)
    };
    let channel = channel_value(body);
    let run = || -> Result<(), SlackError> {
        if any_ok(&results) {
            post_ephemeral(app, &channel, user_id, &leave_message(app))?;
            let display = name_or_id(&user_info_of(app, user_id)?, user_id);
            for admin in app.alert_admins() {
                let _ = post_message(app, &admin, &py_format(&left_admin_message(app), &[("user_id", user_id), ("user_name", &display)]));
            }
        } else {
            post_ephemeral(app, &channel, user_id, &already_in_message(app))?;
        }
        Ok(())
    };
    if let Err(e) = run() {
        println!("[leave_ping_group] Failed to send response to {user_id}: {e}");
    }
}

/// `handle_remove_from_ping_group_on_leave`.
pub fn handle_remove_from_ping_group_on_leave(app: &Ctx, body: &Value) {
    let user_id = s(body, "/user/id");
    if user_id.is_empty() {
        return;
    }
    let results = remove_user_from_all_autojoin_ping_groups(app, user_id);
    let success = any_ok(&results);
    let text = if success { leave_message(app) } else { already_in_message(app) };
    let _ = post_ephemeral(app, &channel_value(body), user_id, &text);
    if success {
        let display = match user_info_of(app, user_id) {
            Ok(i) => name_or_id(&i, user_id),
            Err(_) => user_id.to_string(),
        };
        for admin in app.alert_admins() {
            let _ = post_message(app, &admin, &format_removed_admin_message(user_id, &display, &results));
        }
    }
}

/// `handle_admin_remove_from_ping_group`.
pub fn handle_admin_remove_from_ping_group(app: &Ctx, body: &Value) {
    if !app.is_admin(s(body, "/user/id")) {
        return;
    }
    let target = s(body, "/actions/0/value");
    if target.is_empty() {
        return;
    }
    let results = remove_user_from_all_autojoin_ping_groups(app, target);
    let removed = results.iter().any(|(_, (ok, _))| *ok == Some(true));
    let display = match user_info_of(app, target) {
        Ok(i) => name_or_id(&i, target),
        Err(e) => {
            log::error!("admin_remove_from_ping_group: users.info failed: {e}");
            return;
        }
    };
    let text = if removed {
        format_removed_admin_message(target, &display, &results)
    } else {
        let reason = results.first().map(|(_, (_, r))| r.clone()).unwrap_or_else(|| "unknown_error".into());
        format!(":x: Failed to remove <@{target}> from ping group: {reason}")
    };
    // the answer goes to whoever pressed the button, and to everyone else who gets alerts
    let mut to = app.alert_admins();
    let clicker = s(body, "/user/id").to_string();
    if !to.contains(&clicker) {
        to.push(clicker);
    }
    for admin in to {
        let _ = post_message(app, &admin, &text);
    }
}

// --- shortcuts --------------------------------------------------------------------------------------------

struct ShortcutCtx {
    user_id: String,
    channel: Value,
    channel_name: String,
    display_name: String,
    mentions: Vec<String>,
}

/// The shared head of both shortcuts; `None` when the handler should stop.
fn shortcut_head(app: &Ctx, body: &Value) -> Option<ShortcutCtx> {
    let user_id = s(body, "/user/id").to_string();
    if user_id.is_empty() {
        return None;
    }
    let channel = channel_value(body);
    let channel_name = body.pointer("/channel/name").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| channel.as_str().unwrap_or("").to_string());
    let display_name = match user_info_of(app, &user_id) {
        Ok(i) => name_or_id(&i, &user_id),
        Err(_) => user_id.clone(),
    };
    let message = body.get("message").cloned().unwrap_or(json!({}));
    let ids = collect_subteam_ids_of(&message);
    if ids.is_empty() {
        let _ = post_ephemeral(app, &channel, &user_id, &shortcut_no_mention(app));
        return None;
    }
    Some(ShortcutCtx { user_id, channel, channel_name, display_name, mentions: ids.into_iter().collect() })
}

fn membership(app: &Ctx, c: &ShortcutCtx) -> Vec<(String, String, bool)> {
    c.mentions
        .iter()
        .map(|ug| {
            let handle = get_usergroup_handle(app, ug);
            match users_list(app, ug) {
                Ok(u) => (ug.clone(), handle, u.iter().any(|x| *x == c.user_id)),
                Err(_) => (ug.clone(), handle, false),
            }
        })
        .collect()
}

fn lines_text(app: &App, lines: Vec<String>, ch: &Value, user: &str) {
    if !lines.is_empty() {
        let _ = post_ephemeral(app, ch, user, &lines.join("\n"));
    }
}

fn fmt_ug(tpl: &str, ug: &str) -> String {
    py_format(tpl, &[("ug_id", ug)])
}
fn fmt_ug_err(tpl: &str, ug: &str, err: &str) -> String {
    py_format(tpl, &[("ug_id", ug), ("error", err)])
}

/// `handle_add_to_ping_group_shortcut`.
pub fn handle_add_to_ping_group_shortcut(app: &Ctx, body: &Value) {
    let Some(c) = shortcut_head(app, body) else { return };
    let mut c = c;
    c.mentions.retain(|group| may_join_group(app, &c.user_id, group, c.channel.as_str().unwrap_or("")));
    if c.mentions.is_empty() {
        let _ = post_ephemeral(app, &c.channel, &c.user_id, "These groups are not open to self-join. Ask the admin.");
        return;
    }
    let membership = membership(app, &c);
    let not_in: Vec<(String, String)> = membership.iter().filter(|m| !m.2).map(|m| (m.0.clone(), m.1.clone())).collect();
    let already_in: Vec<String> = membership.iter().filter(|m| m.2).map(|m| m.0.clone()).collect();
    if c.mentions.len() > 1 && not_in.len() > 1 {
        let title = if already_in.is_empty() { "You are not in any mentioned groups. Which one should I join you to?" } else { "You are already in some mentioned groups. Which remaining one should I join you to?" };
        let all: Vec<String> = not_in.iter().map(|(u, _)| u.clone()).collect();
        let _ = app.api.bot("chat.postEphemeral", json!({
            "channel": c.channel, "user": c.user_id, "text": "Choose which group(s) to join.",
            "blocks": render_group_choice_blocks(title, "shortcut_join_group_choice", &not_in, already_in.is_empty(), &all),
        }));
        return;
    }
    let (mut added, mut already, mut failed) = (vec![], already_in.clone(), vec![]);
    for (ug_id, _) in &not_in {
        let handle = get_usergroup_handle(app, ug_id);
        match add_user_to_usergroup(app, ug_id, &c.user_id) {
            Ok(r) if r == "already" => {
                already.push(ug_id.clone());
                println!("[shortcut] {} ({}) already in @{handle} (used in #{})", c.display_name, c.user_id, c.channel_name);
            }
            Ok(_) => {
                added.push(ug_id.clone());
                println!("[shortcut] {} ({}) added to @{handle} (used in #{})", c.display_name, c.user_id, c.channel_name);
            }
            Err(e) => {
                let err = api_err(&e);
                println!("[shortcut] {} ({}) FAILED to add to @{handle}: {err} (used in #{})", c.display_name, c.user_id, c.channel_name);
                failed.push((ug_id.clone(), err));
            }
        }
    }
    let mut lines = vec![];
    lines.extend(added.iter().map(|u| fmt_ug(&shortcut_added(app), u)));
    lines.extend(already.iter().map(|u| fmt_ug(&shortcut_already(app), u)));
    lines.extend(failed.iter().map(|(u, e)| fmt_ug_err(&shortcut_failed(app), u, e)));
    lines_text(app, lines, &c.channel, &c.user_id);
}

/// `handle_leave_ping_group_shortcut`.
pub fn handle_leave_ping_group_shortcut(app: &Ctx, body: &Value) {
    let Some(c) = shortcut_head(app, body) else { return };
    let membership = membership(app, &c);
    let removable: Vec<(String, String)> = membership.iter().filter(|m| m.2).map(|m| (m.0.clone(), m.1.clone())).collect();
    let mut not_in: Vec<String> = membership.iter().filter(|m| !m.2).map(|m| m.0.clone()).collect();
    if removable.len() > 1 {
        let all: Vec<String> = removable.iter().map(|(u, _)| u.clone()).collect();
        let _ = app.api.bot("chat.postEphemeral", json!({
            "channel": c.channel, "user": c.user_id, "text": "Choose which group to leave.",
            "blocks": render_group_choice_blocks("Which mentioned group do you want to leave?", "shortcut_leave_group_choice", &removable, true, &all),
        }));
        return;
    }
    let (mut removed, mut failed) = (vec![], vec![]);
    for (ug_id, handle) in &removable {
        match remove_user_from_usergroup(app, ug_id, &c.user_id) {
            Ok(r) if r == "removed" => {
                removed.push(ug_id.clone());
                println!("[shortcut] {} ({}) removed from @{handle} (used in #{})", c.display_name, c.user_id, c.channel_name);
            }
            Ok(_) => {
                not_in.push(ug_id.clone());
                println!("[shortcut] {} ({}) not in @{handle} (leave used in #{})", c.display_name, c.user_id, c.channel_name);
            }
            Err(e) => {
                let err = api_err(&e);
                println!("[shortcut] {} ({}) FAILED to remove from @{handle}: {err} (used in #{})", c.display_name, c.user_id, c.channel_name);
                failed.push((ug_id.clone(), err));
            }
        }
    }
    let mut lines = vec![];
    lines.extend(removed.iter().map(|u| fmt_ug(&shortcut_leave_removed(app), u)));
    lines.extend(not_in.iter().map(|u| fmt_ug(&shortcut_leave_not_in(app), u)));
    lines.extend(failed.iter().map(|(u, e)| fmt_ug_err(&shortcut_leave_failed(app), u, e)));
    lines_text(app, lines, &c.channel, &c.user_id);
}

fn choice_targets(selected: &str) -> Vec<String> {
    match selected.strip_prefix("all:") {
        Some(ids) => ids.split(',').filter(|u| !u.is_empty()).map(str::to_string).collect(),
        None => vec![selected.to_string()],
    }
}

/// `handle_shortcut_join_group_choice`.
pub fn handle_shortcut_join_group_choice(app: &Ctx, body: &Value) {
    let (user_id, channel_id, selected) = (s(body, "/user/id"), s(body, "/channel/id"), s(body, "/actions/0/value"));
    if user_id.is_empty() || channel_id.is_empty() || selected.is_empty() {
        return;
    }
    let (mut added, mut already, mut failed) = (vec![], vec![], vec![]);
    for ug in choice_targets(selected) {
        if !may_join_group(app, user_id, &ug, channel_id) { failed.push((ug, "group_not_open".into())); continue; }
        match add_user_to_usergroup(app, &ug, user_id) {
            Ok(r) if r == "added" => added.push(ug),
            Ok(_) => already.push(ug),
            Err(e) => failed.push((ug, api_err(&e))),
        }
    }
    let mut lines = vec![];
    lines.extend(added.iter().map(|u| fmt_ug(&shortcut_added(app), u)));
    lines.extend(already.iter().map(|u| fmt_ug(&shortcut_already(app), u)));
    lines.extend(failed.iter().map(|(u, e)| fmt_ug_err(&shortcut_failed(app), u, e)));
    lines_text(app, lines, &json!(channel_id), user_id);
}

/// `handle_shortcut_leave_group_choice`.
pub fn handle_shortcut_leave_group_choice(app: &Ctx, body: &Value) {
    let (user_id, channel_id, selected) = (s(body, "/user/id"), s(body, "/channel/id"), s(body, "/actions/0/value"));
    if user_id.is_empty() || channel_id.is_empty() || selected.is_empty() {
        return;
    }
    let (mut removed, mut not_in, mut failed) = (vec![], vec![], vec![]);
    for ug in choice_targets(selected) {
        match remove_user_from_usergroup(app, &ug, user_id) {
            Ok(r) if r == "removed" => removed.push(ug),
            Ok(_) => not_in.push(ug),
            Err(e) => failed.push((ug, api_err(&e))),
        }
    }
    let mut lines = vec![];
    lines.extend(removed.iter().map(|u| fmt_ug(&shortcut_leave_removed(app), u)));
    lines.extend(not_in.iter().map(|u| fmt_ug(&shortcut_leave_not_in(app), u)));
    lines.extend(failed.iter().map(|(u, e)| fmt_ug_err(&shortcut_leave_failed(app), u, e)));
    let text = if lines.is_empty() { ":x: no groups processed".to_string() } else { lines.join("\n") };
    let _ = post_ephemeral(app, &json!(channel_id), user_id, &text);
}

pub fn register(reg: &mut Registry) {
    let app = reg.app();
    if autojoin_enabled(&app) {
        let ch = monitor_channels(&app);
        if !ch.is_empty() {
            println!("[autojoin] Monitoring channels: {}", crate::util::py_list_repr(&ch));
        }
    }
    reg.on_event("member_left_channel", |app, ev, _| handle_member_left_channel(app, ev));
    reg.event("member_joined_channel", |app, ev, _| handle_member_joined_channel(app, ev));
    // Acknowledge subscribed mention events without noisy warnings.
    reg.event("app_mention", |_, _, _| {});
    reg.action("leave_ping_group", |app, i| handle_leave_ping_group(app, &i.payload));
    reg.action("remove_from_ping_group_on_leave", |app, i| handle_remove_from_ping_group_on_leave(app, &i.payload));
    reg.action("admin_remove_from_ping_group", |app, i| handle_admin_remove_from_ping_group(app, &i.payload));
    reg.shortcut("add_to_ping_group", |app, i| handle_add_to_ping_group_shortcut(app, &i.payload));
    reg.shortcut("leave_ping_group", |app, i| handle_leave_ping_group_shortcut(app, &i.payload));
    reg.action("shortcut_join_group_choice", |app, i| handle_shortcut_join_group_choice(app, &i.payload));
    reg.action("shortcut_leave_group_choice", |app, i| handle_shortcut_leave_group_choice(app, &i.payload));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::TestApp;
    use std::sync::{Arc, Mutex};

    const MAIN_GROUP: &str = "SMAIN";
    const SECOND_GROUP: &str = "S0EXAMPLE01";
    const ADMIN: &str = "UADMIN";
    const LEAVER: &str = "U2222222222";

    type Groups = Arc<Mutex<HashMap<String, Vec<String>>>>;

    fn tmp(name: &str) -> String {
        let d = std::env::temp_dir().join(format!("ms-aj-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&d);
        d.to_str().unwrap().to_string()
    }

    fn cfg() -> String {
        format!("slack:\n  admin_user: {ADMIN}\n  hack-cuddle-ping_pinggroup_id: {MAIN_GROUP}\n  izie_noms_channel: CMONITOR001\n  autojoin_ping_group_ids: [{MAIN_GROUP}, {SECOND_GROUP}]\nautojoin:\n  monitor_channels: [CMONITOR001]\n  ping_group_state_file: {}\n", tmp("pg-state.json"))
    }

    /// FakeSlackClient: stateful usergroups and user names.
    fn fake_app(cfg_yaml: &str, groups: &[(&str, &[&str])], names: &[(&str, &str)]) -> (TestApp, Groups) {
        let t = TestApp::new(cfg_yaml, register);
        let g: Groups = Arc::new(Mutex::new(groups.iter().map(|(k, v)| (k.to_string(), v.iter().map(|s| s.to_string()).collect())).collect()));
        let g1 = g.clone();
        t.fake.reply_with("usergroups.users.list", move |p| match g1.lock().unwrap().get(p["usergroup"].as_str().unwrap()) {
            Some(u) => Ok(json!({"ok": true, "users": u})),
            None => Err(SlackError::Api { error: "no_such_usergroup".into(), response: json!({"ok": false, "error": "no_such_usergroup"}) }),
        });
        let g2 = g.clone();
        t.fake.reply_with("usergroups.users.update", move |p| {
            let users = p["users"].as_str().unwrap().split(',').filter(|u| !u.is_empty()).map(str::to_string).collect();
            g2.lock().unwrap().insert(p["usergroup"].as_str().unwrap().to_string(), users);
            Ok(json!({"ok": true}))
        });
        let names: HashMap<String, String> = names.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        t.fake.reply_with("users.info", move |p| {
            let id = p["user"].as_str().unwrap();
            Ok(json!({"ok": true, "user": {"id": id, "name": names.get(id).cloned().unwrap_or(id.to_string())}}))
        });
        (t, g)
    }

    fn msgs_to(t: &TestApp, ch: &str) -> Vec<Value> {
        t.fake.messages().into_iter().filter(|m| m["channel"] == ch).collect()
    }
    fn eph_texts(t: &TestApp) -> Vec<String> {
        t.fake.calls_to("chat.postEphemeral").iter().map(|e| e["text"].as_str().unwrap().to_string()).collect()
    }

    /// tests/test_ping_group_remove.py (TestRemoveFromAllAutojoinPingGroups)
    #[test]
    fn test_removes_from_every_group() {
        let (t, groups) = fake_app(&cfg(), &[(MAIN_GROUP, &[LEAVER, "U111"]), (SECOND_GROUP, &[LEAVER])], &[]);
        let results = remove_user_from_all_autojoin_ping_groups(&t.app, LEAVER);
        let g = groups.lock().unwrap();
        assert_eq!(g[MAIN_GROUP], ["U111"]);
        assert!(g[SECOND_GROUP].is_empty());
        assert_eq!(results, vec![(MAIN_GROUP.to_string(), (Some(true), "removed".to_string())), (SECOND_GROUP.to_string(), (Some(true), "removed".to_string()))]);
        let known = chan(&t.app).known_members.lock().unwrap().clone().unwrap();
        assert_eq!(known[MAIN_GROUP], BTreeSet::from(["U111".to_string()]));
        assert!(known[SECOND_GROUP].is_empty());
    }

    /// tests/test_ping_group_remove.py
    #[test]
    fn test_reports_groups_the_user_is_not_in() {
        let (t, groups) = fake_app(&cfg(), &[(MAIN_GROUP, &["U111"]), (SECOND_GROUP, &[LEAVER])], &[]);
        let results = remove_user_from_all_autojoin_ping_groups(&t.app, LEAVER);
        assert_eq!(results[0].1, (Some(false), "not_in_group".to_string()));
        assert_eq!(results[1].1, (Some(true), "removed".to_string()));
        assert!(groups.lock().unwrap()[SECOND_GROUP].is_empty());
    }

    fn admin_click(t: &TestApp, user: &str, target: &str) {
        t.action_payload(json!({"type": "block_actions", "user": {"id": user}, "actions": [{"action_id": "admin_remove_from_ping_group", "value": target}]}));
    }

    /// tests/test_ping_group_remove.py (TestAdminRemoveButton)
    #[test]
    fn test_removes_from_all_groups_and_reports() {
        let (t, groups) = fake_app(&cfg(), &[(MAIN_GROUP, &[LEAVER, "U111"]), (SECOND_GROUP, &[LEAVER])], &[(LEAVER, "leaver")]);
        admin_click(&t, ADMIN, LEAVER);
        let g = groups.lock().unwrap();
        assert_eq!(g[MAIN_GROUP], ["U111"]);
        assert!(g[SECOND_GROUP].is_empty());
        let m = t.fake.messages();
        assert_eq!(m.len(), 1);
        assert_eq!(m[0]["channel"], ADMIN);
        let text = m[0]["text"].as_str().unwrap();
        assert!(text.contains(&format!("Removed <@{LEAVER}> (leaver)")));
        assert!(text.contains(&format!("<!subteam^{MAIN_GROUP}>")) && text.contains(&format!("<!subteam^{SECOND_GROUP}>")));
    }

    /// tests/test_ping_group_remove.py
    #[test]
    fn test_reports_failure_when_not_in_any_group() {
        let (t, _) = fake_app(&cfg(), &[(MAIN_GROUP, &["U111"]), (SECOND_GROUP, &["U333"])], &[]);
        admin_click(&t, ADMIN, LEAVER);
        assert!(t.fake.calls_to("usergroups.users.update").is_empty());
        let text = t.fake.messages()[0]["text"].as_str().unwrap().to_string();
        assert!(text.starts_with(":x: Failed to remove") && text.contains("not_in_group"));
    }

    /// tests/test_ping_group_remove.py
    #[test]
    fn test_non_admin_cannot_remove() {
        let (t, groups) = fake_app(&cfg(), &[(MAIN_GROUP, &[LEAVER]), (SECOND_GROUP, &[LEAVER])], &[]);
        admin_click(&t, "U9999999999", LEAVER);
        assert_eq!(groups.lock().unwrap()[MAIN_GROUP], [LEAVER]);
        assert!(t.fake.messages().is_empty());
    }

    fn dm_click(t: &TestApp, action: &str) {
        t.action_payload(json!({"type": "block_actions", "user": {"id": LEAVER}, "channel": {"id": "D0000000001"}, "actions": [{"action_id": action, "value": ""}]}));
    }

    /// tests/test_ping_group_remove.py (TestSelfRemoveButtonOnLeave)
    #[test]
    fn test_removes_from_all_groups_and_dms_admin() {
        let (t, groups) = fake_app(&cfg(), &[(MAIN_GROUP, &[LEAVER, "U111"]), (SECOND_GROUP, &[LEAVER])], &[(LEAVER, "leaver")]);
        dm_click(&t, "remove_from_ping_group_on_leave");
        let g = groups.lock().unwrap();
        assert_eq!(g[MAIN_GROUP], ["U111"]);
        assert!(g[SECOND_GROUP].is_empty());
        assert_eq!(eph_texts(&t), [LEAVE_MESSAGE]);
        let m = t.fake.messages();
        assert_eq!(m.len(), 1);
        assert_eq!(m[0]["channel"], ADMIN);
        assert!(m[0]["text"].as_str().unwrap().contains(&format!("Removed <@{LEAVER}> (leaver)")));
    }

    /// tests/test_ping_group_remove.py
    #[test]
    fn test_no_admin_dm_when_nothing_removed() {
        let (t, _) = fake_app(&cfg(), &[(MAIN_GROUP, &["U111"]), (SECOND_GROUP, &["U333"])], &[]);
        dm_click(&t, "remove_from_ping_group_on_leave");
        assert!(t.fake.calls_to("usergroups.users.update").is_empty());
        assert_eq!(eph_texts(&t), [ALREADY_IN_MESSAGE]);
        assert!(t.fake.messages().is_empty());
    }

    /// tests/test_ping_group_remove.py (TestLeavePingGroupEphemeral)
    #[test]
    fn test_leave_removes_from_all_groups() {
        let (t, groups) = fake_app(&cfg(), &[(MAIN_GROUP, &[LEAVER, "U111"]), (SECOND_GROUP, &[LEAVER])], &[(LEAVER, "leaver")]);
        t.action_payload(json!({"type": "block_actions", "user": {"id": LEAVER}, "channel": {"id": "C0000000001"}, "actions": [{"action_id": "leave_ping_group", "value": ""}]}));
        let g = groups.lock().unwrap();
        assert_eq!(g[MAIN_GROUP], ["U111"]);
        assert!(g[SECOND_GROUP].is_empty());
        assert_eq!(eph_texts(&t), [LEAVE_MESSAGE]);
        assert_eq!(t.fake.messages()[0]["channel"], ADMIN);
    }

    fn left_event(t: &TestApp) {
        t.event(json!({"type": "member_left_channel", "channel": "CMONITOR001", "user": LEAVER}));
    }

    /// Leaving izie-noms removes the leaver from the hack-cuddle group and DMs them, with no offer button.
    #[test]
    fn test_leave_removes_from_hack_cuddle_and_dms_without_button() {
        let (t, g) = fake_app(&cfg(), &[(MAIN_GROUP, &[LEAVER, "U111"]), (SECOND_GROUP, &[LEAVER])], &[]);
        left_event(&t);
        assert_eq!(g.lock().unwrap()[MAIN_GROUP], ["U111"]);
        let admin = msgs_to(&t, ADMIN);
        assert_eq!(admin.len(), 1);
        assert!(admin[0]["blocks"].as_array().unwrap().iter().all(|b| b["type"] != "actions"));
        let dm = msgs_to(&t, LEAVER);
        assert_eq!(dm.len(), 1);
        assert!(dm[0].get("blocks").is_none());
        assert_eq!(dm[0]["text"], ":eyes: hey it looks like you are no longer in <#CMONITOR001>! i've removed you from the ping group :D");
    }

    /// Nothing removed means no DM.
    #[test]
    fn test_no_dm_when_not_in_any_group() {
        let (t, _) = fake_app(&cfg(), &[(MAIN_GROUP, &["U111"]), (SECOND_GROUP, &["U333"])], &[]);
        left_event(&t);
        assert_eq!(msgs_to(&t, ADMIN).len(), 1);
        assert!(msgs_to(&t, LEAVER).is_empty());
    }

    /// Leaving a channel other than izie-noms leaves the hack-cuddle group alone.
    #[test]
    fn test_leave_elsewhere_keeps_hack_cuddle_membership() {
        let c = format!("slack:\n  admin_user: {ADMIN}\n  hack-cuddle-ping_pinggroup_id: {MAIN_GROUP}\n  izie_noms_channel: CNOMS0001\n  autojoin_ping_group_ids: [{MAIN_GROUP}]\nautojoin:\n  monitor_channels: [CMONITOR001]\n  ping_group_state_file: {}\n", tmp("pg-leave-elsewhere.json"));
        let (t, g) = fake_app(&c, &[(MAIN_GROUP, &[LEAVER])], &[]);
        left_event(&t);
        assert_eq!(g.lock().unwrap()[MAIN_GROUP], [LEAVER]);
        assert!(msgs_to(&t, LEAVER).is_empty());
    }

    fn join(groups: &[(&str, &[&str])]) -> (TestApp, Groups) {
        let c = format!("slack:\n  admin_user: {ADMIN}\n  hack-cuddle-ping_pinggroup_id: {MAIN_GROUP}\n  izie_noms_channel: CMONITOR001\n  autojoin_ping_group_ids: [{MAIN_GROUP}]\nautojoin:\n  monitor_channels: [CMONITOR001]\n  enabled: true\n  ping_group_state_file: {}\n", tmp("pg-join.json"));
        let (t, g) = fake_app(&c, groups, &[(LEAVER, "leaver")]);
        t.fake.reply_with("conversations.info", |_| Ok(json!({"ok": true, "channel": {"name": "monitored"}})));
        t.event(json!({"type": "member_joined_channel", "channel": "CMONITOR001", "user": LEAVER}));
        (t, g)
    }

    /// tests/test_ping_group_remove.py (TestWelcomeEphemeral)
    #[test]
    fn test_welcome_ephemeral_in_channel_with_red_leave_button() {
        let (t, g) = join(&[(MAIN_GROUP, &["U111"])]);
        assert!(g.lock().unwrap()[MAIN_GROUP].contains(&LEAVER.to_string()));
        let eph = t.fake.calls_to("chat.postEphemeral");
        assert_eq!(eph.len(), 1);
        assert_eq!(eph[0]["channel"], "CMONITOR001");
        assert_eq!(eph[0]["user"], LEAVER);
        assert!(eph[0]["text"].as_str().unwrap().contains(&format!("<!subteam^{MAIN_GROUP}>")));
        let b = &eph[0]["blocks"][1]["elements"][0];
        assert_eq!(b["style"], "danger");
        assert_eq!(b["text"]["text"], "Leave ping-group");
        assert_eq!(b["action_id"], "leave_ping_group");
        assert_eq!(b["value"], MAIN_GROUP);
    }

    /// tests/test_ping_group_remove.py
    #[test]
    fn test_no_welcome_when_already_in_group() {
        let (t, _) = join(&[(MAIN_GROUP, &[LEAVER])]);
        assert!(t.fake.calls_to("chat.postEphemeral").is_empty());
    }

    /// tests/test_ping_group_remove.py
    #[test]
    fn test_button_only_removes_offered_group() {
        let (t, groups) = fake_app(&cfg(), &[(MAIN_GROUP, &[LEAVER]), (SECOND_GROUP, &[LEAVER])], &[]);
        t.action_payload(json!({"type": "block_actions", "user": {"id": LEAVER}, "channel": {"id": "CMONITOR001"}, "actions": [{"action_id": "leave_ping_group", "value": MAIN_GROUP}]}));
        let g = groups.lock().unwrap();
        assert!(g[MAIN_GROUP].is_empty());
        assert_eq!(g[SECOND_GROUP], [LEAVER]);
    }

    #[test]
    fn collects_subteam_ids_from_text_and_blocks() {
        let m = json!({"text": "hi <!subteam^S1|@a>", "blocks": [{"elements": [{"type": "usergroup", "usergroup_id": "S2"}]}]});
        assert_eq!(collect_subteam_ids_of(&m), BTreeSet::from(["S1".to_string(), "S2".to_string()]));
    }

    #[test]
    fn join_shortcut_adds_only_to_allowed_groups() {
        let (t, g) = fake_app(&cfg().replacen(&format!("autojoin_ping_group_ids: [{MAIN_GROUP}, {SECOND_GROUP}]"), "autojoin_ping_group_ids: [S1, S2]", 1), &[("S1", &[])], &[]);
        t.shortcut("add_to_ping_group", json!({"channel": {"id": "C1", "name": "c"}, "message": {"text": "<!subteam^S1|@a>"}}));
        assert_eq!(eph_texts(&t), [":smile: added to <!subteam^S1|usergroup>"]);
        assert!(!g.lock().unwrap()["S1"].is_empty());
    }

    #[test]
    fn join_shortcut_offers_a_menu_for_several_groups() {
        let (t, _) = fake_app(&cfg().replacen(&format!("autojoin_ping_group_ids: [{MAIN_GROUP}, {SECOND_GROUP}]"), "autojoin_ping_group_ids: [S1, S2]", 1), &[("S1", &[]), ("S2", &[])], &[]);
        t.shortcut("add_to_ping_group", json!({"channel": {"id": "C1", "name": "c"}, "message": {"text": "<!subteam^S1|@a> <!subteam^S2|@b>"}}));
        let e = &t.fake.calls_to("chat.postEphemeral")[0];
        assert_eq!(e["text"], "Choose which group(s) to join.");
        assert_eq!(e["blocks"][1]["elements"][0]["value"], "all:S1,S2");
        assert_eq!(e["blocks"][1]["elements"].as_array().unwrap().len(), 3);
    }
}
