//! A test-only inventory from real registrations, using fake services and no handler execution.
use super::*;

fn inventory() -> String {
    let cfg = Arc::new(Config::from_str("slack:\n  userid: UTEST\n").unwrap());
    let secrets = Arc::new(Secrets::from_pairs(&[]));
    let fake = crate::testkit::FakeSlack::new();
    let webhook = Arc::new(crate::testkit::FakeWebhook::default());
    let app = Arc::new(App::new(cfg, secrets, fake, webhook));
    let mut reg = Registry::new(app);
    let _governor = governor::test_support::lock();
    crate::features::register_all(&mut reg);

    let mut out = vec!["kind\ttrigger\tmodule or registration gate".to_string()];
    let mut row = |kind: &str, key: &str, detail: &str| out.push(format!("{kind}\t{key}\t{detail}"));
    for (name, gate) in reg.iz.audit_entries() {
        row("/iz", name, gate);
    }
    for (kind, entries) in [("event", &reg.events), ("observer", &reg.observers)] {
        for x in entries { row(kind, &x.key, &x.module); }
    }
    for (pattern, module, _) in &reg.actions {
        match pattern {
            ActionMatch::Id(id) => row("action", id, module),
            ActionMatch::Regex(r) => row("action pattern", r.as_str(), module),
        }
    }
    for x in &reg.views { row("view", &x.key, &x.module); }
    for x in &reg.view_closes { row("view close", &x.key, &x.module); }
    for x in &reg.shortcuts { row("shortcut", &x.key, &x.module); }
    for x in &reg.suggestions { row("suggestion", &x.key, &x.module); }
    for x in &reg.tasks { row("task", &x.name, "review task body"); }
    out.join("\n") + "\n"
}

#[test]
fn registered_surfaces_match_review_inventory() {
    let actual = inventory();
    assert_eq!(actual, include_str!("../../tests/fixtures/entrypoints.tsv"), "Inventory changed. Update the audit for the new or changed handlers before updating the snapshot.\n{actual}");
}
