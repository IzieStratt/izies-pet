//! The `/iz` commands of `commands/basic.py` that touch stalker state: `paws`, `unpaws`, `autostart`,
//! `stalkers`, `count`, `end`, `review`, `man-add`. (`eepy` lives in `eepy.rs`.)
use super::stalkers::{self, registry, start_stalker, stop_stalker, threads, LastFmStalker};
use crate::framework::{Ctx, IzAccess, Registry};
use crate::slack::api::{paginate_items, Auth, SlackApiExt};
use crate::util::{parse_channel_id, parse_thread_root_ts};
use regex::Regex;
use serde_json::{json, Value};
use std::sync::Mutex;

/// `settings.autostart` as changed at runtime (`CFG["settings"][k] = v`).
#[derive(Default)]
pub struct SettingOverrides {
    pub autostart: Mutex<Option<bool>>,
}

/// The config the toggles belong to (`config.yaml`, relative to the working directory); they are saved in the
/// `config.local.yaml` next to it.
pub struct ConfigPath(pub Mutex<String>);
impl Default for ConfigPath {
    fn default() -> Self {
        ConfigPath(Mutex::new("config.yaml".into()))
    }
}

/// Saves a toggle in `config.local.yaml` next to the config (never in the tracked `config.yaml`, so updates can't
/// clash with it or undo it).
fn rewrite_config(app: &Ctx, key: &str, enabled: bool) -> std::io::Result<()> {
    let path = app.globals.ext::<ConfigPath>().0.lock().unwrap().clone();
    crate::config_overlay::set_setting(&crate::config_overlay::local_path(std::path::Path::new(&path)), key, enabled)
}

fn on_off(b: bool) -> &'static str {
    if b { "on" } else { "off" }
}

pub fn register(reg: &mut Registry) {
    reg.iz_command("man-add", "man-add <link> - Add tracks from thread to daily stats", IzAccess::Admin, |app, _c, args, respond| {
        let (ts, channel_id) = (parse_thread_root_ts(args), parse_channel_id(args));
        let (Some(ts), Some(channel_id)) = (ts, channel_id) else {
            return respond.text("Provide a valid link to a thread.");
        };
        let auth = if app.api.has_user_token() { Auth::User } else { Auth::Bot };
        let result = match app.api.call(&auth, "conversations.replies", crate::slack::api::Body::Json(json!({"channel": channel_id, "ts": ts}))) {
            Ok(r) => r,
            Err(e) => return respond.text(&format!("Error: {}", e.code())),
        };
        let messages = result.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
        if messages.is_empty() {
            return respond.text("No messages found in thread.");
        }
        let re = Regex::new(r"\|([^>]+)> \(([^)]+)\)").unwrap();
        let (mut artists, mut songs, mut track_count) = (stalkers::Counter::default(), stalkers::Counter::default(), 0i64);
        for m in &messages {
            let text = m.get("text").and_then(Value::as_str).unwrap_or("");
            if let Some(c) = re.captures(text) {
                if let Some((artist, track)) = c[1].split_once(" - ") {
                    let (artist, track) = (artist.trim(), track.trim());
                    println!("man-add: {artist} - {track}");
                    artists.add(artist, 1);
                    songs.add(&format!("{artist} - {track}"), 1);
                    track_count += 1;
                }
            }
        }
        if track_count == 0 {
            return respond.text("No tracks found in thread (no matching track message format).");
        }
        // Through the running stalker: it holds today's stats in memory.
        let active = registry(app).active.lock().unwrap().clone();
        let Some(stalker) = active.iter().find_map(|s| s.as_any().downcast_ref::<LastFmStalker>().map(|_| s.clone())) else {
            return respond.text("The music tracker isn't running, so there are no daily stats to add to.");
        };
        let lf = stalker.as_any().downcast_ref::<LastFmStalker>().unwrap();
        if !lf.add_thread_to_daily(&ts, &artists, &songs, track_count) {
            return respond.text("This thread has already been added to today's stats.");
        }
        let total = lf.st.lock().unwrap().daily_track_count;
        respond.text(&format!("Added {track_count} tracks from thread. Total today: {total}"));
    });

    reg.iz_command("count", "Compare channel vs group member counts", IzAccess::Admin, |app, cmd, _args, respond| {
        let counted = (|| {
            let members = paginate_items(&*app.api, &Auth::Bot, "conversations.members", json!({"channel": cmd.channel_id, "limit": 200}), "members", None)?;
            let group = app.api.bot("usergroups.users.list", json!({"usergroup": app.cfg.ping_group_id()}))?;
            Ok::<_, crate::slack::api::SlackError>((members.len(), group.get("users").and_then(Value::as_array).map(Vec::len).unwrap_or(0)))
        })();
        match counted {
            Ok((c, g)) => respond.text(&format!("📊 *Current Stats:*\n• Channel members: {c}\n• Ping group members: {g}")),
            Err(e) => respond.text(&format!("❌ Error: {}", e.code())),
        }
    });

    reg.iz_command("paws", "paws - Pause session from timing out", IzAccess::Admin, |app, _c, _a, respond| {
        if app.globals.is_paused() {
            respond.text("Session is already paused :zzz:");
        } else {
            app.globals.pause();
            respond.text("Session paused. Use `/iz unpaws` to resume listening.");
        }
    });

    reg.iz_command("unpaws", "unpaws - Resume session checking", IzAccess::Admin, |app, _c, _a, respond| {
        if !app.globals.is_paused() {
            return respond.text("Session is not paused :shrug:");
        }
        let elapsed = app.globals.paused_at().map(|t| (stalkers::now_secs() - t) as i64).unwrap_or(0);
        app.globals.unpause();
        respond.text(&format!("Session unpawsed! Listening resumed (paused for {elapsed}s)."));
    });

    reg.iz_command("autostart", "autostart [on|off] - Toggle autostart on boot", IzAccess::Admin, |app, _c, args, respond| {
        if args.is_empty() {
            let current = app.globals.ext::<SettingOverrides>().autostart.lock().unwrap().unwrap_or_else(|| super::stalkers::yaml_truthy(app.cfg.setting("autostart"), false));
            return respond.text(&format!("Autostart is currently *{}*", on_off(current)));
        }
        let arg = args.trim().to_lowercase();
        if arg != "on" && arg != "off" {
            return respond.text("Usage: `/iz autostart on` or `/iz autostart off`");
        }
        let enabled = arg == "on";
        *app.globals.ext::<SettingOverrides>().autostart.lock().unwrap() = Some(enabled);
        if let Err(e) = rewrite_config(app, "autostart", enabled) {
            log::error!("autostart: could not save config.local.yaml: {e}");
            return;
        }
        if enabled {
            app.globals.unpause();
            respond.text("Autostart enabled! Stalkers are now active.");
        } else {
            app.globals.start_paused();
            respond.text("Autostart disabled. Stalkers paused.");
        }
    });

    reg.iz_command("stalkers", "stalkers [list|start|stop] [music|steam] - Control stalkers live", IzAccess::Admin, |app, _c, args, respond| {
        let mut it = args.splitn(2, char::is_whitespace);
        let first = it.next().unwrap_or("");
        let action = if first.is_empty() { "list".to_string() } else { first.to_lowercase() };
        let name = it.next().map(|s| s.trim().to_lowercase()).unwrap_or_default();
        let canonical = |n: &str| match n {
            "music" | "lastfm" => Some("lastfm"),
            "steam" => Some("steam"),
            _ => None,
        };
        if action == "list" {
            let mut lines = vec![];
            for (key, label) in [("lastfm", "music"), ("steam", "steam")] {
                let running = threads(app).is_alive(key);
                lines.push(format!("• *{label}*: {}", if running { "running :green_circle:" } else { "stopped :red_circle:" }));
            }
            return respond.text(&format!("*Stalker status:*\n{}", lines.join("\n")));
        }
        if action == "start" || action == "stop" {
            if name.is_empty() {
                return respond.text(&format!("Usage: `/iz stalkers {action} [music|steam]`"));
            }
            let Some(canon) = canonical(&name) else {
                return respond.text(&format!("Unknown stalker `{name}` — valid names: `music`, `steam`"));
            };
            if action == "start" {
                if threads(app).is_alive(canon) {
                    return respond.text(&format!("`{name}` is already running."));
                }
                match start_stalker(app, canon) {
                    Ok(()) => respond.text(&format!(":smile: `{name}` started!")),
                    Err(e) => respond.text(&format!("Error starting `{name}`: {e}")),
                }
                return;
            }
            // stop
            if !threads(app).is_alive(canon) {
                return respond.text(&format!("`{name}` is not running."));
            }
            stop_stalker(app, canon);
            return respond.text(&format!(":octagonal_sign: `{name}` stopped."));
        }
        respond.text("Usage: `/iz stalkers list` · `/iz stalkers start [music|steam]` · `/iz stalkers stop [music|steam]`");
    });

    reg.iz_command("end", "end - End current music/steam session", IzAccess::Admin, |app, _c, _a, respond| {
        let reg = registry(app);
        let mut ended = false;
        for name in ["lastfm", "steam"] {
            if let Some(s) = reg.instance(name) {
                if s.has_session() {
                    s.end_session();
                    ended = true;
                }
            }
        }
        respond.text(if ended { "Session ended!" } else { "Nothing to end — no active sessions." });
    });

    reg.iz_command("review", "review - Post a daily review", IzAccess::Admin, |app, cmd, _a, respond| {
        let Some(poster) = registry(app).review.lock().unwrap().clone() else {
            return respond.text("Daily review poster not initialized.");
        };
        if cmd.channel_id.is_empty() {
            return respond.text("Could not detect the current channel.");
        }
        respond.text(if poster.post_test_review(&cmd.channel_id) { "Review posted!" } else { "Failed to post review." });
    });
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use super::*;
    use crate::features::stalkers::{track, SteamStalker};
    use crate::features::stalkers::lastfm::tests::{numbered_posts, real_cfg, tmp_dir};
    use crate::testkit::TestApp;

    const ADMIN: &str = "UADMIN";

    fn app(extra: impl FnOnce(&mut serde_yaml::Value)) -> TestApp {
        let cfg = real_cfg(|v| {
            v["slack"]["admin_user"] = ADMIN.into();
            extra(v);
        });
        let t = TestApp::with(&cfg, &[], |reg| register(reg));
        numbered_posts(&t.fake);
        t
    }

    fn say(t: &TestApp, text: &str) -> Vec<String> {
        t.slash(ADMIN, "C1", text).texts()
    }

    #[test]
    fn all_commands_are_admin_only() {
        let t = app(|_| {});
        for c in ["paws", "unpaws", "autostart", "stalkers", "count", "end", "review", "man-add x"] {
            assert_eq!(t.slash("UOTHER", "C1", c).texts(), [t.app.cfg.permission_denied_message()], "{c}");
        }
    }

    #[test]
    fn paws_and_unpaws() {
        let t = app(|_| {});
        assert_eq!(say(&t, "unpaws"), ["Session is not paused :shrug:"]);
        assert_eq!(say(&t, "paws"), ["Session paused. Use `/iz unpaws` to resume listening."]);
        assert!(t.app.globals.is_paused());
        assert_eq!(say(&t, "paws"), ["Session is already paused :zzz:"]);
        let r = say(&t, "unpaws");
        assert!(r[0].starts_with("Session unpawsed! Listening resumed (paused for ") && r[0].ends_with("s)."), "{r:?}");
        assert!(!t.app.globals.is_paused());
        assert!(t.app.globals.unpause_warmup());
    }

    #[test]
    fn autostart_saves_to_the_local_file() {
        let t = app(|_| {});
        let dir = tmp_dir("toggle");
        let file = dir.join("config.yaml");
        let tracked = "settings:\n  autostart: false\n  shutdown_on_start: False # x\n";
        std::fs::write(&file, tracked).unwrap();
        let local = dir.join("config.local.yaml");
        std::fs::write(&local, "settings:\n  shutdown_on_start: false # x\n").unwrap();
        *t.app.globals.ext::<ConfigPath>().0.lock().unwrap() = file.to_str().unwrap().into();
        assert_eq!(say(&t, "autostart bogus"), ["Usage: `/iz autostart on` or `/iz autostart off`"]);
        assert_eq!(say(&t, "autostart on"), ["Autostart enabled! Stalkers are now active."]);
        assert_eq!(say(&t, "autostart"), ["Autostart is currently *on*"]);
        assert!(std::fs::read_to_string(&local).unwrap().contains("autostart: true"));
        assert_eq!(say(&t, "autostart off"), ["Autostart disabled. Stalkers paused."]);
        assert!(t.app.globals.is_paused());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), tracked, "the tracked config.yaml is never written");
        let cfg = crate::config::Config::load(&file).unwrap();
        assert!(!cfg.autostart());
    }

    #[test]
    fn stalkers_list_and_usage() {
        let t = app(|_| {});
        assert_eq!(say(&t, "stalkers"), ["*Stalker status:*\n• *music*: stopped :red_circle:\n• *steam*: stopped :red_circle:"]);
        assert_eq!(say(&t, "stalkers start"), ["Usage: `/iz stalkers start [music|steam]`"]);
        assert_eq!(say(&t, "stalkers start nope"), ["Unknown stalker `nope` — valid names: `music`, `steam`"]);
        assert_eq!(say(&t, "stalkers stop music"), ["`music` is not running."]);
        assert_eq!(say(&t, "stalkers bogus"), ["Usage: `/iz stalkers list` · `/iz stalkers start [music|steam]` · `/iz stalkers stop [music|steam]`"]);
    }

    #[test]
    fn stalkers_stop_ends_a_running_stalker() {
        let t = app(|_| {});
        let dir = tmp_dir("stopcmd");
        let s: Arc<dyn stalkers::Stalker> = Arc::new(SteamStalker::with_file(t.app.clone(), dir.join("s.json").to_str().unwrap()));
        track(&t.app, s.clone());
        threads(&t.app).set_alive("steam", true);
        assert!(say(&t, "stalkers")[0].contains("• *steam*: running :green_circle:"));
        assert_eq!(say(&t, "stalkers start steam"), ["`steam` is already running."]);
        assert_eq!(say(&t, "stalkers stop steam"), [":octagonal_sign: `steam` stopped."]);
        assert!(registry(&t.app).instance("steam").is_none());
        assert!(say(&t, "stalkers")[0].contains("• *steam*: stopped :red_circle:"));
    }

    #[test]
    fn start_music_reports_a_constructor_failure_like_python() {
        let cfg = real_cfg(|v| {
            v["slack"]["admin_user"] = ADMIN.into();
            v["settings"]["listens_db"] = "/nonexistent-dir/listens.db".into();
        });
        let t = TestApp::with(&cfg, &[("SPOTIFY_CLIENT_ID", "a"), ("SPOTIFY_CLIENT_SECRET", "b"), ("SPOTIFY_REFRESH_TOKEN", "c")], |reg| register(reg));
        let r = say(&t, "stalkers start music");
        assert!(r[0].starts_with("Error starting `music`: "), "{r:?}");
        assert!(!threads(&t.app).is_alive("lastfm"));
        assert!(registry(&t.app).instance("lastfm").is_none());
    }

    #[test]
    fn end_ends_active_sessions() {
        let t = app(|_| {});
        assert_eq!(say(&t, "end"), ["Nothing to end — no active sessions."]);
        let dir = tmp_dir("endcmd");
        let lf = Arc::new(LastFmStalker::with_files(t.app.clone(), dir.join("l.json").to_str().unwrap(), dir.join("d.json").to_str().unwrap()));
        {
            let mut st = lf.st.lock().unwrap();
            st.core.current_thread_ts = Some("1.0".into());
            st.core.session_start = Some(100);
        }
        track(&t.app, lf.clone());
        assert_eq!(say(&t, "end"), ["Session ended!"]);
        assert!(lf.st.lock().unwrap().core.current_thread_ts.is_none());
        assert_eq!(t.fake.messages().last().unwrap()["thread_ts"], "1.0");
    }

    #[test]
    fn review_posts_to_the_current_channel() {
        let t = app(|_| {});
        assert_eq!(say(&t, "review"), ["Daily review poster not initialized."]);
        let dir = tmp_dir("reviewcmd");
        let p = Arc::new(stalkers::DailyReviewPoster::with_files(t.app.clone(), dir.join("r.json").to_str().unwrap(), dir.join("d.json").to_str().unwrap()));
        *registry(&t.app).review.lock().unwrap() = Some(p);
        assert_eq!(say(&t, "review"), ["Review posted!"]);
        assert_eq!(t.fake.messages()[0]["channel"], "C1");
        t.fake.fail("chat.postMessage", "x");
        assert_eq!(say(&t, "review"), ["Failed to post review."]);
    }

    #[test]
    fn count_compares_channel_and_group() {
        let t = app(|_| {});
        t.fake.reply("conversations.members", json!({"ok": true, "members": ["U1", "U2", "U3"]}));
        t.fake.reply("usergroups.users.list", json!({"ok": true, "users": ["U1"]}));
        assert_eq!(say(&t, "count"), ["📊 *Current Stats:*\n• Channel members: 3\n• Ping group members: 1"]);
        t.fake.fail("conversations.members", "channel_not_found");
        assert_eq!(say(&t, "count"), ["❌ Error: channel_not_found"]);
    }

    #[test]
    fn man_add_folds_a_thread_into_the_daily_stats() {
        let t = app(|_| {});
        let link = "https://hackclub.slack.com/archives/C0123456789/p1700000000000100";
        assert_eq!(say(&t, "man-add nope"), ["Provide a valid link to a thread."]);
        t.fake.reply("conversations.replies", json!({"ok": true, "messages": []}));
        assert_eq!(say(&t, &format!("man-add {link}")), ["No messages found in thread."]);
        t.fake.reply("conversations.replies", json!({"ok": true, "messages": [{"text": "hello"}]}));
        assert_eq!(say(&t, &format!("man-add {link}")), ["No tracks found in thread (no matching track message format)."]);
        let msgs = json!({"ok": true, "messages": [
            {"text": ":x: <http://l|Artist - Song One> (Album)"},
            {"text": ":x: <http://l|Artist - Song Two> (Album)"},
            {"text": "chatter"},
        ]});
        t.fake.reply("conversations.replies", msgs.clone());
        assert_eq!(say(&t, &format!("man-add {link}")), ["The music tracker isn't running, so there are no daily stats to add to."]);
        let dir = tmp_dir("manadd");
        let lf = Arc::new(LastFmStalker::with_files(t.app.clone(), dir.join("l.json").to_str().unwrap(), dir.join("d.json").to_str().unwrap()));
        track(&t.app, lf.clone());
        t.fake.reply("conversations.replies", msgs.clone());
        assert_eq!(say(&t, &format!("man-add {link}")), ["Added 2 tracks from thread. Total today: 2"]);
        t.fake.reply("conversations.replies", msgs);
        assert_eq!(say(&t, &format!("man-add {link}")), ["This thread has already been added to today's stats."]);
        assert_eq!(lf.st.lock().unwrap().daily_artists.get("Artist"), 2);
        t.fake.fail("conversations.replies", "thread_not_found");
        assert_eq!(say(&t, &format!("man-add {link}")), ["Error: thread_not_found"]);
    }
}
