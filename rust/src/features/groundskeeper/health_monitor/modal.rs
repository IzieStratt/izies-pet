//! The `/iz log` modal (`_modal`) and the ban-notice `str.format` check.
use super::blocks::{facts, fmt_g, strip_stars};
use super::probe::{Values, LEVELS};
use super::recovery::action_text;
use super::{escape, escape_amp, Monitor, SWITCHES};
use serde_json::{json, Value};

fn take(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

impl Monitor {
    pub fn modal(&self, values: &Values, chart_file: Option<&str>, admin: bool) -> Value {
        let problems = self.problems(values);
        let worst = self.worst_fraction(values);
        let (level, text) = if !problems.is_empty() {
            ("error", problems.iter().map(|(_, p)| strip_stars(p)).collect::<Vec<_>>().join("; "))
        } else if worst >= 0.75 {
            ("warning", "Something's getting close to its limit".to_string())
        } else {
            ("success", "Everything's under its limits".to_string())
        };
        let mut blocks = vec![
            json!({"type": "alert", "level": level, "text": {"type": "plain_text", "text": take(&text, 200)}}),
            self.meter_layout(values),
            facts(values, ""),
        ];
        if !admin {
        } else if let Some(f) = chart_file {
            blocks.push(json!({"type": "image", "slack_file": {"id": f}, "alt_text": "resource usage", "title": {"type": "plain_text", "text": format!("Last {}h", fmt_g(self.chart_hours))}}));
        } else {
            blocks.push(json!({"type": "context", "elements": [{"type": "mrkdwn", "text": "drawing the chart…"}]}));
        }
        let gov = self.governor();
        let mut notes: Vec<String> = vec![];
        let limited = gov.limited();
        if !limited.is_empty() {
            notes.push(format!("*Limited now:* {}", limited.iter().map(|p| format!("{} ({})", p.label, LEVELS[p.level as usize])).collect::<Vec<_>>().join(", ")));
        }
        let mut rows = self.usage_rows();
        rows.sort_by(|a, b| b.cpu.partial_cmp(&a.cpu).unwrap_or(std::cmp::Ordering::Equal));
        let busiest: Vec<_> = rows.iter().take(3).filter(|r| r.cpu >= 1.0).collect();
        if !busiest.is_empty() {
            notes.push(format!("*Busiest:* {}", busiest.iter().map(|r| format!("{} {:.0}%", r.label, r.cpu)).collect::<Vec<_>>().join(", ")));
        }
        let recoveries = self.state.lock().unwrap().recoveries.clone();
        if !recoveries.is_empty() && admin {
            let items: Vec<String> = recoveries.iter().rev().take(3).map(|r| {
                let at = r.get("at").and_then(Value::as_f64).unwrap_or(0.0) as i64;
                let action = r.get("action").and_then(Value::as_str).unwrap_or("");
                let part = r.get("part").and_then(Value::as_str).and_then(|p| gov.part(p)).map(|p| format!(" {}", p.label)).unwrap_or_default();
                format!("{}{part} <!date^{at}^{{date_short_pretty}} {{time}}|{at}>", action_text(action))
            }).collect();
            notes.push(format!("*Auto-recovery:* {}", items.join("  ·  ")));
        }
        if !notes.is_empty() {
            blocks.push(json!({"type": "context", "elements": [{"type": "mrkdwn", "text": take(&escape_amp(&notes.join("\n")), 2900)}]}));
        }
        if !admin {
            return json!({"type": "modal", "title": {"type": "plain_text", "text": "Bot health"}, "close": {"type": "plain_text", "text": "Close"}, "blocks": blocks});
        }
        blocks.push(json!({"type": "divider"}));
        blocks.push(json!({"type": "header", "text": {"type": "plain_text", "text": "Recent errors"}}));
        let recent: Vec<(f64, Value)> = self.errors.lock().unwrap().recent.iter().rev().take(5).cloned().collect();
        if recent.is_empty() {
            blocks.push(json!({"type": "section", "text": {"type": "mrkdwn", "text": "nothing since the bot started"}}));
        }
        for (at, error) in recent {
            let at = at as i64;
            let s = |k: &str| error.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            let text = format!("*{}*\n`{}` · <!date^{at}^{{time}}|{at}>", escape(&take(&s("title"), 300)), escape(&take(&s("source"), 60)));
            blocks.push(json!({"type": "section", "text": {"type": "mrkdwn", "text": take(&text, 3000)}}));
        }
        blocks.push(json!({"type": "divider"}));
        blocks.push(json!({"type": "header", "text": {"type": "plain_text", "text": "What gets flagged"}}));
        let (settings, ) = { (self.state.lock().unwrap().settings.clone(), ) };
        for spec in &self.specs {
            blocks.push(json!({"type": "input", "block_id": format!("set_{}", spec.key), "label": {"type": "plain_text", "text": spec.label},
                "hint": {"type": "plain_text", "text": format!("{} · {}–{}", spec.unit, fmt_g(spec.min), fmt_g(spec.max))},
                "element": {"type": "number_input", "action_id": "value", "is_decimal_allowed": spec.decimals,
                    "initial_value": fmt_g(settings.num(spec.key)), "min_value": fmt_g(spec.min), "max_value": fmt_g(spec.max)}}));
        }
        let options: Vec<Value> = SWITCHES.iter().map(|(k, label)| json!({"text": {"type": "plain_text", "text": label}, "value": k})).collect();
        let mut checks = json!({"type": "checkboxes", "action_id": "value", "options": options});
        let on: Vec<Value> = options.iter().filter(|o| settings.switch(o["value"].as_str().unwrap_or(""))).cloned().collect();
        if !on.is_empty() {
            checks["initial_options"] = Value::Array(on);
        }
        blocks.push(json!({"type": "input", "block_id": "switches", "optional": true, "label": {"type": "plain_text", "text": "Switches"}, "element": checks}));
        json!({"type": "modal", "callback_id": "health_settings", "title": {"type": "plain_text", "text": "Bot log & limits"},
            "submit": {"type": "plain_text", "text": "Save limits"}, "close": {"type": "plain_text", "text": "Close"}, "blocks": blocks})
    }
}
