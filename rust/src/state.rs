//! JSON state files (the *_state.json / daily_stats.json family) with atomic writes.
use serde_json::Value;
use std::io::Write;
use std::path::Path;

/// Missing or unparsable files read as `None`, like the Python loaders' fallback.
pub fn load_json(path: impl AsRef<Path>) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Writes to a sibling `.tmp` file, then renames it over `path`.
pub fn save_json_atomic(path: impl AsRef<Path>, value: &Value) -> std::io::Result<()> {
    let path = path.as_ref();
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        let text = serde_json::to_string_pretty(value).map_err(std::io::Error::other)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn roundtrip_and_missing() {
        let dir = std::env::temp_dir().join(format!("ms-state-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("x_state.json");
        assert!(load_json(&p).is_none());
        save_json_atomic(&p, &json!({"a": 1, "b": ["x"]})).unwrap();
        assert_eq!(load_json(&p).unwrap(), json!({"a": 1, "b": ["x"]}));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
