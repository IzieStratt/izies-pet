//! `/iz restart` and `/iz shutdown`. Both act on the bot's own process only, never on the machine.
use super::iz::{Command, Handler, IzCommands, Responder};
use std::sync::Arc;

pub type Action = Arc<dyn Fn() + Send + Sync>;

/// `restart` and `shutdown`: admin only; they answer first, then act.
pub fn register_host_commands(iz: &mut IzCommands, restart: Action, stop: Action) {
    for (name, help, reply, act) in [
        ("restart", "restart - Restart the bot", "Restarting the bot...", restart),
        ("shutdown", "shutdown - Stop the bot", "Stopping the bot...", stop),
    ] {
        let handler: Handler = Arc::new(move |_c: &Command, _a: &str, r: &dyn Responder| {
            r.text(reply);
            act();
        });
        let handler = iz.admin_only(handler);
        iz.register(name, help, true, None, handler);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::slack::iz::tests::Recorder;
    use std::sync::Mutex;

    #[test]
    fn restart_and_shutdown_act_for_the_admin_only() {
        let done: Arc<Mutex<Vec<&str>>> = Arc::default();
        let (a, b) = (done.clone(), done.clone());
        let mut iz = IzCommands::new("UADMIN", "nuh uh :stuck_out_tongue:");
        register_host_commands(&mut iz, Arc::new(move || a.lock().unwrap().push("restart")), Arc::new(move || b.lock().unwrap().push("stop")));
        let run = |user: &str, text: &str| {
            let r = Recorder::default();
            iz.dispatch(&Command { user_id: user.into(), channel_id: "C".into(), text: text.into(), response_url: String::new(), trigger_id: String::new() }, &r);
            let said = r.texts.lock().unwrap()[0].clone();
            said
        };
        assert_eq!(run("UOTHER", "restart"), "nuh uh :stuck_out_tongue:");
        assert_eq!(run("UOTHER", "shutdown"), "nuh uh :stuck_out_tongue:");
        assert!(done.lock().unwrap().is_empty());
        assert_eq!(run("UADMIN", "restart"), "Restarting the bot...");
        assert_eq!(run("UADMIN", "Shutdown"), "Stopping the bot...");
        assert_eq!(*done.lock().unwrap(), ["restart", "stop"]);
    }
}
