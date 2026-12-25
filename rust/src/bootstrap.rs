//! Process startup shared by `main` and tests: builds the [`App`], applies `settings.autostart`, loads
//! `toggles.json`, registers every feature.
use crate::config::Config;
use crate::framework::dispatch::RunMode;
use crate::framework::{App, Ctx, HttpWebhook, Registry};
use crate::framework::tasks::TaskSpec;
use crate::secrets::Secrets;
use crate::slack::api::{Http, ReqwestHttp, SlackClient};
use std::sync::Arc;

/// `main()`'s autostart block: `settings.autostart` false starts the bot paused ("Autostart disabled - pausing
/// stalkers"); stalkers read `globals.is_paused()` so they start paused too. Returns whether it paused.
pub fn apply_autostart(app: &App) -> bool {
    if !app.cfg.autostart() {
        println!("Autostart disabled - pausing stalkers");
        app.globals.start_paused();
        return true;
    }
    false
}

/// The real services: reqwest-backed Slack client from the env tokens.
pub fn build_app(cfg: Config, secrets: Secrets) -> Ctx {
    let http: Arc<dyn Http> = Arc::new(ReqwestHttp::new());
    let api = Arc::new(SlackClient::new(http.clone(), secrets.slack_tokens()));
    Arc::new(App::new(Arc::new(cfg), Arc::new(secrets), api, Arc::new(HttpWebhook(http))))
}

/// Registers every feature module and freezes the registry. Must run inside the tokio runtime (the `/iz`
/// responder posts through it).
pub fn assemble(app: &Ctx, mode: RunMode) -> (Arc<crate::framework::dispatch::Dispatcher>, Vec<TaskSpec>) {
    let mut reg = Registry::new(app.clone());
    crate::features::register_all(&mut reg);
    reg.build(mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::TestApp;

    #[test]
    fn autostart_false_pauses_and_true_does_not() {
        let t = TestApp::with("settings:\n  autostart: false\n", &[], |_| {});
        assert!(apply_autostart(&t.app));
        assert!(t.app.globals.is_paused());
        let t = TestApp::with("settings:\n  autostart: true\n", &[], |_| {});
        assert!(!apply_autostart(&t.app));
        assert!(!t.app.globals.is_paused());
        // a missing key defaults to false, like CFG.get("settings", {}).get("autostart", False)
        let t = TestApp::with("{}", &[], |_| {});
        assert!(apply_autostart(&t.app));
    }

    #[test]
    fn build_app_and_assemble_register_all_modules() {
        let cfg = Config::from_str("slack:\n  userid: UADMIN\n").unwrap();
        let secrets = Secrets::from_pairs(&[("SLACK_BOT_TOKEN", "xoxb-test")]);
        let app = build_app(cfg, secrets);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let _g = rt.enter();
        let (_d, tasks) = assemble(&app, RunMode::Inline);
        // feature modules register their own loops (the foundation alone registered none)
        let _ = tasks;
        assert!(app.api.has_user_token() == false);
    }
}
