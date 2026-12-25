//! `config.local.yaml`: the box's own settings, merged over the tracked `config.yaml`.
//!
//! `config.yaml` is tracked by git, so the repo can add keys and change defaults. Anything set on the box itself (by
//! hand or by `/iz autostart` and `/iz shutdown-toggle`) lives in the untracked `config.local.yaml` next to it, so a
//! `git pull` never clashes with it and never overwrites it. Mappings merge key by key; any other value in the local
//! file replaces the one in `config.yaml`; `key: null` in the local file removes a key that `config.yaml` sets.
//!
//! When `config.yaml` itself has local edits, `plan` turns them into local-file entries without changing the settings
//! the bot ends up with, and refuses (changing nothing) when it cannot prove that.
use serde_yaml::{Mapping, Value};
use std::path::{Path, PathBuf};

pub const HEADER: &str = "# This box's own settings, merged over config.yaml. Not tracked by git, so updates never touch it.\n\
# A key here wins over config.yaml; `key: null` removes a key that config.yaml sets.\n";

/// `config.yaml` -> `config.local.yaml` (same folder): `<stem>.local.yaml`.
pub fn local_path(path: &Path) -> PathBuf {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "config".into());
    path.with_file_name(format!("{stem}.local.yaml"))
}

/// Parses a YAML document; an empty file is an empty mapping. The root must be a mapping.
pub fn parse_root(text: &str, what: &str) -> Result<Value, String> {
    let v: Value = serde_yaml::from_str(text).map_err(|e| format!("{what} is not valid YAML: {e}"))?;
    match v {
        Value::Null => Ok(Value::Mapping(Mapping::new())),
        Value::Mapping(_) => Ok(v),
        _ => Err(format!("{what} is not a YAML mapping")),
    }
}

/// Applies `overlay` onto `base`: mappings merge key by key, a null removes the key, anything else replaces.
pub fn apply(base: &mut Value, overlay: &Value) {
    match (base, overlay) {
        (Value::Mapping(b), Value::Mapping(o)) => {
            for (k, ov) in o {
                if ov.is_null() {
                    b.remove(k);
                } else if let (Some(bv @ Value::Mapping(_)), Value::Mapping(_)) = (b.get_mut(k), ov) {
                    apply(bv, ov);
                } else {
                    b.insert(k.clone(), strip_nulls(ov));
                }
            }
        }
        (b, o) => *b = strip_nulls(o),
    }
}

/// Stacks two overlays (`upper` wins), keeping nulls as removal markers.
pub fn stack(lower: &Value, upper: &Value) -> Value {
    match (lower, upper) {
        (Value::Mapping(l), Value::Mapping(u)) => {
            let mut out = l.clone();
            for (k, uv) in u {
                let merged = match (out.get(k), uv) {
                    (Some(lv @ Value::Mapping(_)), Value::Mapping(_)) => stack(lv, uv),
                    _ => uv.clone(),
                };
                out.insert(k.clone(), merged);
            }
            Value::Mapping(out)
        }
        (_, u) => u.clone(),
    }
}

/// Drops null-valued keys from mappings at every depth: the bot reads a null key the same as a missing one.
pub fn strip_nulls(v: &Value) -> Value {
    match v {
        Value::Mapping(m) => Value::Mapping(m.iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.clone(), strip_nulls(v))).collect()),
        Value::Sequence(s) => Value::Sequence(s.iter().map(strip_nulls).collect()),
        Value::Tagged(t) => Value::Tagged(Box::new(serde_yaml::value::TaggedValue { tag: t.tag.clone(), value: strip_nulls(&t.value) })),
        _ => v.clone(),
    }
}

/// The overlay that turns `base` into `edited` (both without nulls): changed and new keys, nulls for removed ones.
pub fn diff(base: &Value, edited: &Value) -> Value {
    match (base, edited) {
        (Value::Mapping(b), Value::Mapping(e)) => {
            let mut out = Mapping::new();
            for (k, ev) in e {
                match b.get(k) {
                    Some(bv @ Value::Mapping(_)) if ev.is_mapping() => {
                        let d = diff(bv, ev);
                        if d.as_mapping().is_some_and(|m| !m.is_empty()) {
                            out.insert(k.clone(), d);
                        }
                    }
                    Some(bv) if bv == ev => {}
                    _ => {
                        out.insert(k.clone(), ev.clone());
                    }
                }
            }
            for k in b.keys() {
                if !e.contains_key(k) {
                    out.insert(k.clone(), Value::Null);
                }
            }
            Value::Mapping(out)
        }
        (_, e) => e.clone(),
    }
}

/// What the bot reads from `config` with `overlay` on top.
pub fn effective(config: &Value, overlay: &Value) -> Value {
    let mut v = config.clone();
    apply(&mut v, overlay);
    strip_nulls(&v)
}

/// The new `config.local.yaml` after moving the edits in `edited` (relative to the committed `base`) into it, on top
/// of which the existing `old_overlay` still wins. Checks that `base` + the result reads exactly like `edited` + the
/// existing local file, which is what the bot read before; `Err` (nothing to write) when it does not.
pub fn plan(base: &str, edited: &str, old_overlay: Option<&str>) -> Result<Value, String> {
    let base = parse_root(base, "the committed config.yaml")?;
    let edited = parse_root(edited, "the edited config.yaml")?;
    let old = match old_overlay {
        Some(t) => parse_root(t, "config.local.yaml")?,
        None => Value::Mapping(Mapping::new()),
    };
    let d = diff(&strip_nulls(&base), &strip_nulls(&edited));
    let new = stack(&d, &old);
    if effective(&base, &new) != effective(&edited, &old) {
        return Err("the edits could not be expressed as config.local.yaml entries".into());
    }
    Ok(new)
}

pub fn is_empty(v: &Value) -> bool {
    v.as_mapping().is_some_and(Mapping::is_empty)
}

/// `<file>.<stamp>.bak` next to `file` (`*.bak` is gitignored). Returns the copy's path.
pub fn backup(file: &Path, stamp: &str) -> std::io::Result<PathBuf> {
    let name = file.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let to = file.with_file_name(format!("{name}.{stamp}.bak"));
    std::fs::copy(file, &to)?;
    Ok(to)
}

/// Writes `text` to `path` through a temp file and a rename, so the file is never half written.
pub fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let name = path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.tmp"));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

/// Serialises an overlay with the header, writes it, reads it back and checks it parses to the same value.
pub fn write_overlay(path: &Path, overlay: &Value) -> Result<(), String> {
    let body = serde_yaml::to_string(overlay).map_err(|e| e.to_string())?;
    write_atomic(path, &format!("{HEADER}{body}")).map_err(|e| format!("could not write {}: {e}", path.display()))?;
    let back = std::fs::read_to_string(path).map_err(|e| format!("could not read back {}: {e}", path.display()))?;
    if parse_root(&back, "config.local.yaml")? != *overlay {
        return Err(format!("{} did not read back the same", path.display()));
    }
    Ok(())
}

/// Sets `settings.<key>: <value>` in the local file (the runtime toggles). An existing `key: true|false` line is
/// replaced in place, so comments stay; otherwise the key is added (and the file rewritten).
pub fn set_setting(path: &Path, key: &str, value: bool) -> std::io::Result<()> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        // unreadable (permissions, not UTF-8): never rewrite it from scratch
        Err(e) => return Err(e),
    };
    let reads_back = |t: &str| {
        parse_root(t, "config.local.yaml").ok().and_then(|v| v.get("settings").and_then(|s| s.get(key)).and_then(Value::as_bool)) == Some(value)
    };
    if let Some(t) = &text {
        let re = regex::Regex::new(&format!(r"(?im)^([ \t]*){}:[ \t]*(true|false)\b", regex::escape(key))).unwrap();
        if re.find_iter(t).count() == 1 {
            let out = re.replace(t, |c: &regex::Captures| format!("{}{key}: {value}", &c[1])).into_owned();
            if reads_back(&out) {
                return write_atomic(path, &out);
            }
        }
        // add the line under an existing `settings:` block, or a new block at the end, keeping everything else
        let head = regex::Regex::new(r"(?m)^settings:[ \t]*(#.*)?$").unwrap();
        let out = match head.find(t) {
            Some(m) => {
                let after = &t[m.end()..];
                let indent = after
                    .lines()
                    .skip(1)
                    .find(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
                    .map(|l| &l[..l.len() - l.trim_start().len()])
                    .filter(|i| !i.is_empty())
                    .unwrap_or("  ");
                format!("{}\n{indent}{key}: {value}{}", &t[..m.end()], after)
            }
            None => format!("{}{}settings:\n  {key}: {value}\n", t, if t.is_empty() || t.ends_with('\n') { "" } else { "\n" }),
        };
        if reads_back(&out) {
            return write_atomic(path, &out);
        }
    }
    let mut root = match &text {
        Some(t) => parse_root(t, "config.local.yaml").map_err(std::io::Error::other)?,
        None => Value::Mapping(Mapping::new()),
    };
    let m = root.as_mapping_mut().expect("root is a mapping");
    let settings = m.entry(Value::from("settings")).or_insert_with(|| Value::Mapping(Mapping::new()));
    if !settings.is_mapping() {
        *settings = Value::Mapping(Mapping::new());
    }
    settings.as_mapping_mut().unwrap().insert(Value::from(key), Value::Bool(value));
    let body = serde_yaml::to_string(&root).map_err(std::io::Error::other)?;
    write_atomic(path, &format!("{HEADER}{body}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn y(t: &str) -> Value {
        parse_root(t, "t").unwrap()
    }

    #[test]
    fn local_path_sits_next_to_the_config() {
        assert_eq!(local_path(Path::new("config.yaml")), PathBuf::from("config.local.yaml"));
        assert_eq!(local_path(Path::new("/a/b/other.yaml")), PathBuf::from("/a/b/other.local.yaml"));
    }

    #[test]
    fn overlay_merges_mappings_replaces_values_and_null_removes() {
        let mut base = y("settings:\n  a: 1\n  b: [1, 2]\n  c: x\nstyle:\n  e: ':x:'\n");
        apply(&mut base, &y("settings:\n  a: 2\n  b: [3]\n  c: null\n  d: new\nfeed:\n  on: true\n"));
        assert_eq!(base, y("settings:\n  a: 2\n  b: [3]\n  d: new\nstyle:\n  e: ':x:'\nfeed:\n  on: true\n"));
    }

    #[test]
    fn plan_moves_edits_and_keeps_the_effective_config() {
        let base = "settings:\n  autostart: true # comment\n  x: 1\nfeed:\n  sort: hot\n  list: [a, b]\nold: 5\n";
        let edited = "settings:\n  autostart: false\n  x: 1\n  added: yes\nfeed:\n  sort: hot\n  list: [a]\n";
        let new = plan(base, edited, None).unwrap();
        assert_eq!(new, y("settings:\n  autostart: false\n  added: yes\nfeed:\n  list: [a]\nold: null\n"));
        assert_eq!(effective(&y(base), &new), effective(&y(edited), &y("{}")));
        // a repo change to a key the box never touched still comes through
        let newer = y("settings:\n  autostart: true\n  x: 2\nfeed:\n  sort: new\n  list: [a, b]\nold: 5\n");
        assert_eq!(effective(&newer, &new), y("settings:\n  autostart: false\n  x: 2\n  added: yes\nfeed:\n  sort: new\n  list: [a]\n"));
    }

    #[test]
    fn plan_keeps_an_existing_local_file_on_top() {
        let base = "settings:\n  a: 1\n  b: 1\n";
        let edited = "settings:\n  a: 2\n  b: 2\n";
        let old = "settings:\n  b: 9\nfeed:\n  token: f\n";
        let new = plan(base, edited, Some(old)).unwrap();
        assert_eq!(new, y("settings:\n  a: 2\n  b: 9\nfeed:\n  token: f\n"));
        assert_eq!(plan(base, base, None).unwrap(), y("{}"));
    }

    #[test]
    fn plan_refuses_what_it_cannot_read() {
        assert!(plan("a: 1\n", "a: [\n", None).unwrap_err().contains("not valid YAML"));
        assert!(plan("a: 1\n", "- 1\n", None).unwrap_err().contains("not a YAML mapping"));
        assert!(plan("a: 1\n", "a: 2\n", Some("x: [")).is_err());
    }

    #[test]
    fn set_setting_edits_in_place_or_adds_the_key() {
        let dir = std::env::temp_dir().join(format!("ms-overlay-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("config.local.yaml");
        let _ = std::fs::remove_file(&f);
        set_setting(&f, "autostart", false).unwrap();
        let t = std::fs::read_to_string(&f).unwrap();
        assert!(t.starts_with(HEADER), "{t}");
        assert_eq!(y(&t), y("settings:\n  autostart: false\n"));
        std::fs::write(&f, "# mine\nsettings:\n  autostart: false # keep me\n  ping_autostart: true\n").unwrap();
        set_setting(&f, "autostart", true).unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "# mine\nsettings:\n  autostart: true # keep me\n  ping_autostart: true\n");
        set_setting(&f, "shutdown_on_start", true).unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "# mine\nsettings:\n  shutdown_on_start: true\n  autostart: true # keep me\n  ping_autostart: true\n");
        std::fs::write(&f, "feed:\n  token: x # mine\n").unwrap();
        set_setting(&f, "autostart", true).unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "feed:\n  token: x # mine\nsettings:\n  autostart: true\n");
        std::fs::write(&f, b"settings:\n  autostart: false # caf\xe9\n").unwrap();
        assert!(set_setting(&f, "autostart", true).is_err());
        assert_eq!(std::fs::read(&f).unwrap(), b"settings:\n  autostart: false # caf\xe9\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
