//! The conversation's read-mark sidecar, beside its log in the conversation
//! directory: `.read.json` records when the owner last read the conversation.
//! Keeping it in that directory ensures the one rename that trashes the
//! conversation takes it with it. It is replaced whole and privately; a
//! missing, malformed, or hand-edited file reads as nothing rather than failing
//! the request.
use crate::clock::{iso, parse_iso};
use crate::private_file::{read_text, write_json_atomic};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

pub fn read_path(conversation_dir: &Path) -> PathBuf {
    conversation_dir.join(".read.json")
}

fn read(path: &Path) -> Option<Value> {
    serde_json::from_str(&read_text(path).ok()??).ok()
}

/// A stored time as Ghost writes one, or None when it does not parse.
fn timestamp(value: &Value) -> Option<String> {
    Some(iso(parse_iso(value.as_str()?)?))
}

/// Global and per-lane read marks stored in `.read.json`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReadState {
    pub read_at: Option<String>,
    pub lanes: BTreeMap<String, String>,
}

impl ReadState {
    /// Effective read timestamp for `lane`: the later of global `readAt` and `lanes[lane]`.
    pub fn effective_read_at(&self, lane: &str) -> Option<&str> {
        let global = self.read_at.as_deref();
        let per_lane = self.lanes.get(lane).map(String::as_str);
        match (global, per_lane) {
            (Some(a), Some(b)) => Some(if a >= b { a } else { b }),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }
}

/// Read global and per-lane read marks; missing or malformed files return an empty state.
pub fn read_read_state(conversation_dir: &Path) -> ReadState {
    let Some(doc) = read(&read_path(conversation_dir)) else { return ReadState::default() };
    let read_at = doc.get("readAt").and_then(timestamp);
    let mut lanes = BTreeMap::new();
    if let Some(obj) = doc.get("lanes").and_then(Value::as_object) {
        for (lane, val) in obj {
            if crate::lanes::is_valid_lane_id(lane)
                && let Some(ts) = timestamp(val)
            {
                lanes.insert(lane.clone(), ts);
            }
        }
    }
    ReadState { read_at, lanes }
}

pub fn write_read_state(conversation_dir: &Path, state: &ReadState) -> io::Result<()> {
    let mut obj = Map::new();
    if let Some(read_at) = &state.read_at {
        obj.insert("readAt".to_string(), json!(read_at));
    }
    if !state.lanes.is_empty() {
        obj.insert("lanes".to_string(), json!(state.lanes));
    }
    write_json_atomic(&read_path(conversation_dir), &Value::Object(obj))
}

/// When the owner last read the conversation globally, as an ISO timestamp.
#[cfg(test)]
pub fn read_read_at(conversation_dir: &Path) -> Option<String> {
    read_read_state(conversation_dir).read_at
}

#[cfg(test)]
pub fn write_read_at(conversation_dir: &Path, read_at: &str) -> io::Result<()> {
    write_read_state(conversation_dir, &ReadState { read_at: Some(read_at.to_string()), lanes: BTreeMap::new() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("ghostd-sidecars-{}", crate::random::uuid()));
            std::fs::create_dir_all(&root).unwrap();
            Self(root)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn the_read_time_takes_missing_and_malformed_state_as_none() {
        let root = Scratch::new();
        assert_eq!(read_read_at(&root.0), None);
        for body in ["", "{", "null", "[]", "{}", r#"{"readAt":"yesterday"}"#, r#"{"readAt":"2026-08-25T12:11:12+02:00"}"#, r#"{"readAt":7}"#] {
            std::fs::write(read_path(&root.0), body).unwrap();
            assert_eq!(read_read_at(&root.0), None, "{body:?}");
        }
    }

    #[test]
    fn the_read_time_round_trips_as_ghost_writes_times_and_is_written_privately() {
        let root = Scratch::new();
        std::fs::write(read_path(&root.0), r#"{"readAt":"2026-08-25T10:11:12Z"}"#).unwrap();
        assert_eq!(read_read_at(&root.0).as_deref(), Some("2026-08-25T10:11:12.000Z"));
        write_read_at(&root.0, "2026-08-25T10:00:00.000Z").unwrap();
        assert_eq!(std::fs::read_to_string(read_path(&root.0)).unwrap(), "{\n  \"readAt\": \"2026-08-25T10:00:00.000Z\"\n}\n");
        assert_eq!(mode(&read_path(&root.0)), 0o600);
        assert_eq!(read_read_at(&root.0).as_deref(), Some("2026-08-25T10:00:00.000Z"));
    }

    #[test]
    fn a_file_over_the_control_file_bound_reads_as_none_without_loading_it() {
        let root = Scratch::new();
        std::fs::write(read_path(&root.0), json!({ "readAt": "2026-08-25T10:00:00.000Z", "pad": "x".repeat(1024 * 1024) }).to_string()).unwrap();
        assert_eq!(read_read_at(&root.0), None);
    }
}
