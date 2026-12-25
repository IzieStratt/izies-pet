//! Block Kit pieces of health_monitor.py: meters, facts, status messages, native charts, slow-render cards.
use super::probe::Values;
use super::{escape_amp, Monitor};
use chrono::{TimeZone, Utc};
use serde_json::{json, Value};

pub const HEADLINES: [(&str, &str); 4] = [("bot_mb", "Bot memory is high"), ("cpu", "Bot CPU is pegged"), ("free_pct", "The box is low on memory"), ("disk_pct", "Disk is filling up")];

/// `METERS`: (key, label).
pub const METERS: [(&str, &str); 4] = [("bot_mb", "Bot memory"), ("cpu", "Bot CPU"), ("free_pct", "Free memory"), ("disk_pct", "Disk")];

pub fn v(values: &Values, k: &str) -> f64 {
    values.get(k).copied().unwrap_or(0.0)
}

/// Python's `round()` (half to even) to an int.
pub fn round_half_even(x: f64) -> i64 {
    let r = x.round();
    if (x - x.trunc()).abs() == 0.5 && (r as i64) % 2 != 0 {
        (r - x.signum()) as i64
    } else {
        r as i64
    }
}

/// Python's `f"{x:g}"`.
pub fn fmt_g(x: f64) -> String {
    if x == 0.0 {
        return "0".into();
    }
    let exp = x.abs().log10().floor() as i32;
    if !(-5..6).contains(&exp) {
        let s = format!("{:e}", x);
        // rust gives 1.5e7 / 1e-7; python gives 1.5e+07 / 1e-07
        let (m, e) = s.split_once('e').unwrap();
        let e: i32 = e.parse().unwrap();
        let m = if m.contains('.') { m.trim_end_matches('0').trim_end_matches('.') } else { m };
        return format!("{m}e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs());
    }
    let s = format!("{:.5}", x);
    // six significant digits
    let digits = 6 - 1 - exp;
    let s = if digits >= 0 { format!("{:.*}", digits as usize, x) } else { s };
    if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s }
}

impl Monitor {
    /// The limit of a meter's metric (`THRESHOLDS`).
    pub fn threshold(&self, key: &str) -> f64 {
        self.state.lock().unwrap().thresholds.get(key).copied().unwrap_or(0.0)
    }

    /// `METERS[i]` value text.
    pub fn meter_text(&self, key: &str, values: &Values) -> String {
        match key {
            "bot_mb" => format!("{:.0} / {:.0} MB", v(values, "bot_mb"), self.threshold("bot_mb")),
            "cpu" => format!("{:.0} / {:.0}%", v(values, "cpu"), self.threshold("cpu")),
            "free_pct" => format!("{:.0} MB ({:.0}%)", v(values, "free_mb"), v(values, "free_pct")),
            _ => format!("{:.0}% used", v(values, "disk_pct")),
        }
    }

    /// Fraction of its limit a meter is at.
    pub fn meter_fraction(&self, key: &str, values: &Values) -> f64 {
        match key {
            "bot_mb" => v(values, "bot_mb") / self.threshold("bot_mb"),
            "cpu" => v(values, "cpu") / self.threshold("cpu"),
            "free_pct" => (100.0 - v(values, "free_pct")) / (100.0 - self.threshold("free_pct")).max(1.0),
            _ => v(values, "disk_pct") / self.threshold("disk_pct"),
        }
    }

    fn limit_note(&self, key: &str) -> String {
        match key {
            "bot_mb" => format!("limit {:.0} MB", self.threshold("bot_mb")),
            "cpu" => format!("limit {:.0}%", self.threshold("cpu")),
            "free_pct" => format!("alerts under {:.0}% free", self.threshold("free_pct")),
            _ => format!("limit {:.0}%", self.threshold("disk_pct")),
        }
    }

    /// `_problems(values)`: `[(key, text)]` for every limit this sample is past (in check order).
    pub fn problems(&self, values: &Values) -> Vec<(String, String)> {
        let mut out = vec![];
        if v(values, "bot_mb") > self.threshold("bot_mb") {
            out.push(("bot_mb".into(), format!("Bot memory is *{:.0} MB* (limit {:.0} MB)", v(values, "bot_mb"), self.threshold("bot_mb"))));
        }
        if v(values, "cpu") > self.threshold("cpu") {
            out.push(("cpu".into(), format!("Bot CPU is *{:.0}%* (limit {:.0}%)", v(values, "cpu"), self.threshold("cpu"))));
        }
        if v(values, "free_pct") < self.threshold("free_pct") {
            out.push(("free_pct".into(), format!("Only *{:.0}%* of memory is free ({:.0} MB, limit {:.0}%)", v(values, "free_pct"), v(values, "free_mb"), self.threshold("free_pct"))));
        }
        if v(values, "disk_pct") > self.threshold("disk_pct") {
            out.push(("disk_pct".into(), format!("Disk is *{:.0}%* full (limit {:.0}%)", v(values, "disk_pct"), self.threshold("disk_pct"))));
        }
        out
    }

    fn cards(&self, values: &Values) -> Vec<Value> {
        METERS.iter().map(|(key, label)| {
            let f = self.meter_fraction(key, values);
            json!({"type": "card", "title": {"type": "mrkdwn", "text": label},
                "subtitle": {"type": "plain_text", "text": self.meter_text(key, values)},
                "body": {"type": "mrkdwn", "text": format!("`{}` {}", bar(f, 10), state_word(f))},
                "subtext": {"type": "plain_text", "text": self.limit_note(key)}})
        }).collect()
    }

    fn meter_fields(&self, values: &Values) -> Vec<Value> {
        METERS.iter().map(|(key, label)| {
            json!({"type": "mrkdwn", "text": format!("*{label}*\n{} · {}", self.meter_text(key, values), state_word(self.meter_fraction(key, values)))})
        }).collect()
    }

    /// 2 x 2 grid of cards; older clients get plain fields.
    pub fn meter_layout(&self, values: &Values) -> Value {
        let cards = self.cards(values);
        let rows: Vec<Value> = cards.chunks(2).map(|c| json!({"items": c.iter().map(|b| json!({"block": b})).collect::<Vec<_>>()})).collect();
        json!({"type": "layout", "label": "Resource meters", "rows": rows,
            "fallback": [{"type": "section", "fields": self.meter_fields(values)}]})
    }

    pub fn worst_fraction(&self, values: &Values) -> f64 {
        METERS.iter().map(|(k, _)| self.meter_fraction(k, values)).fold(f64::MIN, f64::max)
    }
}

/// Python's `f"{x:.0f}"`.
pub fn fmt_f0(x: f64) -> String {
    format!("{x:.0}")
}

pub fn bar(fraction: f64, width: usize) -> String {
    let filled = round_half_even(fraction * width as f64).clamp(0, width as i64) as usize;
    format!("{}{}", "█".repeat(filled), "░".repeat(width - filled))
}

pub fn state_word(fraction: f64) -> &'static str {
    if fraction >= 1.0 { "over" } else if fraction >= 0.75 { "close" } else { "ok" }
}

pub fn duration(seconds: f64) -> String {
    let s = seconds as i64;
    let (days, rest) = (s.div_euclid(86400), s.rem_euclid(86400));
    let (hours, rest) = (rest.div_euclid(3600), rest.rem_euclid(3600));
    if days > 0 { format!("{days}d {hours}h") } else { format!("{hours}h {}m", rest / 60) }
}

pub fn facts(values: &Values, extra: &str) -> Value {
    let children = v(values, "children") as i64;
    json!({"type": "context", "elements": [{"type": "mrkdwn", "text": format!(
        "up {} · {} worker{} · {} threads · {:.0} runnable{extra}",
        duration(v(values, "uptime")), children, if children != 1 { "s" } else { "" }, v(values, "threads") as i64, v(values, "load"))}]})
}

pub fn open_accessory() -> Value {
    json!({"type": "button", "action_id": "health_open_log", "text": {"type": "plain_text", "text": "Open log"}})
}

pub fn strip_stars(s: &str) -> String {
    s.replace('*', "")
}

pub fn hhmm(t: f64) -> String {
    Utc.timestamp_opt(t as i64, 0).single().map(|d| d.format("%H:%M").to_string()).unwrap_or_default()
}

impl Monitor {
    /// Up to `count` evenly spaced (label, values) over the last `hours`, for a native chart.
    fn series_points(&self, keys: &[&str], count: usize) -> Vec<(String, Values)> {
        let hours = self.chart_hours;
        let mut points: Vec<(f64, Values)> = self.chart_history(hours, None).into_iter().filter(|(_, vals)| keys.iter().all(|k| vals.contains_key(*k))).collect();
        if points.len() > count {
            let step = (points.len() - 1) as f64 / (count - 1) as f64;
            points = (0..count).map(|i| points[round_half_even(i as f64 * step) as usize].clone()).collect();
        }
        let mut seen = std::collections::HashSet::new();
        let mut out = vec![];
        for (t, vals) in points {
            let label = hhmm(t);
            if !seen.insert(label.clone()) {
                continue;
            }
            let rounded: Values = keys.iter().map(|k| (k.to_string(), super::round_to(v(&vals, k), 1))).collect();
            out.push((label, rounded));
        }
        out
    }

    /// Native `data_visualization` line chart; `series`: (name, key, constant). A constant series draws a flat line.
    pub fn line_chart(&self, title: &str, series: &[(&str, &str, Option<f64>)], y_label: &str) -> Option<Value> {
        let keys: Vec<&str> = series.iter().filter(|(_, _, c)| c.is_none()).map(|(_, k, _)| *k).collect();
        let points = self.series_points(&keys, 20);
        if points.len() < 2 {
            return None;
        }
        let categories: Vec<&String> = points.iter().map(|(l, _)| l).collect();
        let series_json: Vec<Value> = series.iter().map(|(name, key, constant)| {
            let data: Vec<Value> = points.iter().map(|(label, vals)| json!({"label": label, "value": constant.unwrap_or_else(|| v(vals, key))})).collect();
            json!({"name": name.chars().take(20).collect::<String>(), "data": data})
        }).collect();
        Some(json!({"type": "data_visualization", "title": title.chars().take(50).collect::<String>(), "chart": {
            "type": "line", "axis_config": {"categories": categories, "x_label": "time (UTC)", "y_label": y_label}, "series": series_json}}))
    }

    pub fn memory_chart(&self) -> Option<Value> {
        self.line_chart(&format!("Bot memory, last {}h", fmt_g(self.chart_hours)), &[("memory MB", "bot_mb", None), ("limit", "bot_mb", Some(self.threshold("bot_mb")))], "MB")
    }

    pub fn machine_chart(&self) -> Option<Value> {
        self.line_chart(&format!("Container CPU and free memory, last {}h", fmt_g(self.chart_hours)), &[("container CPU %", "sys_cpu", None), ("free memory %", "free_pct", None)], "%")
    }

    /// `status_blocks`: one line saying what's wrong, the meters as two columns, a chart only for what's wrong.
    pub fn status_blocks(&self, values: &Values, problems: &[(String, String)], recovered: &[String]) -> (String, Vec<Value>) {
        if problems.is_empty() {
            let names: Vec<&str> = recovered.iter().map(|k| METERS.iter().find(|(m, _)| m == k).map(|(_, l)| *l).unwrap_or(k.as_str())).collect();
            let line = format!("*Back to normal:* {} recovered", if names.is_empty() { "everything".to_string() } else { names.join(", ") });
            return (strip_stars(&line), vec![json!({"type": "section", "text": {"type": "mrkdwn", "text": line}}), facts(values, "")]);
        }
        let first = &problems[0].0;
        let headline = format!("{}{}", HEADLINES.iter().find(|(k, _)| k == first).map(|(_, h)| *h).unwrap_or(""),
            if problems.len() > 1 { format!(" (+{} more)", problems.len() - 1) } else { String::new() });
        let detail = problems.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>().join("  ·  ");
        let fields: Vec<Value> = METERS.iter().map(|(key, label)| {
            json!({"type": "mrkdwn", "text": format!("`{}` {label} {}", bar(self.meter_fraction(key, values), 10), self.meter_text(key, values))})
        }).collect();
        let mut blocks = vec![
            json!({"type": "section", "text": {"type": "mrkdwn", "text": format!("*{headline}*\n{detail}")}, "accessory": open_accessory()}),
            json!({"type": "section", "fields": fields}),
        ];
        let has = |k: &str| problems.iter().any(|(p, _)| p == k);
        if has("bot_mb") {
            blocks.extend(self.memory_chart());
        } else if has("cpu") || has("free_pct") {
            blocks.extend(self.machine_chart());
        }
        blocks.push(facts(values, ""));
        (format!("{headline}: {}", strip_stars(&detail)), blocks)
    }

    pub fn post_status(&self, values: &Values, problems: &[(String, String)], recovered: &[String]) -> Result<(), String> {
        let (text, blocks) = self.status_blocks(values, problems, recovered);
        self.post(&blocks, &text).map(|_| ()).map_err(|e| e.to_string())
    }
}

#[allow(dead_code)]
fn _amp(s: &str) -> String {
    escape_amp(s)
}
