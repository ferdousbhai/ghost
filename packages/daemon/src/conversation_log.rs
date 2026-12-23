//! The conversation's record, `conversation/.conversation.jsonl` in the ghost
//! home: what the owner said, what the ghost answered, the tools it ran, the
//! owner's `!` commands. The bar, `ghost show` and the phone read it, and each
//! turn is handed it: the model keeps no session of its own.
//!
//! The file is one JSON object per line, appended only. Lengths and limits
//! are in characters, and a cut never lands inside one.
use crate::text;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{Value, json};
use std::borrow::Borrow;
use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A stored text is cut here; the transcript marks truncated entries `contentTruncated`.
pub const MAX_LOG_TEXT: usize = 200_000;
/// Marker prefix written by `run_owner_command` when `!command` output spills past `MAX_LOG_TEXT`.
pub const TRUNCATED_COMMAND_PREFIX: &str = "[...truncated; ";
const PREVIEW_MAX: usize = 120;
pub const LOG_FILENAME: &str = ".conversation.jsonl";

/// One part of what the ghost answered.
#[derive(Debug, Clone, PartialEq)]
pub enum AssistantPart {
    Text {
        text: String,
    },
    /// The model's reasoning before what follows it, as far as it showed it.
    Thinking {
        text: String,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
        failed: bool,
        /// What the call returned, as the model was given it; None for a call
        /// that never ended.
        output: Option<String>,
    },
    /// A document the ghost changed with a command (`changes.rs`): `text` is how the reply shows it, in
    /// Markdown, and to a client it is text like any other. It is never handed back to the model, which knows
    /// what it wrote.
    Change {
        text: String,
        path: String,
        added: usize,
        removed: usize,
    },
    /// What the ghost looked at for this answer (`sources.rs`): the items a client draws as cards under it, and
    /// the rest it looked at. Never handed back to the model.
    Sources {
        cited: Vec<crate::sources::Source>,
        also: Vec<crate::sources::Source>,
    },
    /// A chronological milestone between assistant outputs (e.g. a background task finishing, context compaction,
    /// or an agent notice). Displayed in the turn timeline; never replayed back to the model.
    Notice {
        text: String,
        detail: Option<String>,
        failed: bool,
    },
}

impl AssistantPart {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    /// As the log and the API carry it: `type`, then `text`, or `id`, `name`, `arguments`, `failed` only when true, and `output` once the call has ended.
    pub fn to_json(&self) -> Value {
        match self {
            Self::Text { text } => json!({ "type": "text", "text": text }),
            Self::Thinking { text } => json!({ "type": "thinking", "text": text }),
            Self::Change { text, path, added, removed } => {
                json!({ "type": "text", "text": text, "change": { "path": path, "added": added, "removed": removed } })
            }
            Self::Sources { cited, also } => {
                let list = |sources: &[crate::sources::Source]| sources.iter().map(crate::sources::Source::to_json).collect::<Vec<_>>();
                json!({ "type": "sources", "cited": list(cited), "also": list(also) })
            }
            Self::ToolCall { id, name, arguments, failed, output } => {
                let mut part = json!({ "type": "toolCall", "id": id, "name": name, "arguments": arguments });
                if *failed {
                    part["failed"] = Value::Bool(true);
                }
                if let Some(output) = output {
                    part["output"] = json!(output);
                }
                part
            }
            Self::Notice { text, detail, failed } => {
                let mut part = json!({ "type": "notice", "text": text });
                if let Some(detail) = detail.as_deref().filter(|s| !s.is_empty()) {
                    part["detail"] = json!(detail);
                }
                if *failed {
                    part["failed"] = Value::Bool(true);
                }
                part
            }
        }
    }
}

/// Direct single-pass lenient `serde` deserializers for `.conversation.jsonl` lines so `read_log()`
/// never builds an intermediate `serde_json::Value` DOM or clones 200 KB strings.
mod direct_de {
    use super::*;

    pub(super) struct LenientString(pub Option<String>);
    impl<'de> de::Deserialize<'de> for LenientString {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = LenientString;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("any JSON value")
                }
                fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                    Ok(LenientString(Some(v.to_string())))
                }
                fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                    Ok(LenientString(Some(v)))
                }
                fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                    Ok(LenientString(None))
                }
                fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                    Ok(LenientString(None))
                }
                fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                    Ok(LenientString(None))
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                    Ok(LenientString(None))
                }
                fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(LenientString(None))
                }
                fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(LenientString(None))
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                    Ok(LenientString(None))
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                    Ok(LenientString(None))
                }
            }
            d.deserialize_any(V)
        }
    }

    pub(super) struct LenientBool(pub Option<bool>);
    impl<'de> de::Deserialize<'de> for LenientBool {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = LenientBool;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("any JSON value")
                }
                fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
                    Ok(LenientBool(Some(v)))
                }
                fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                    Ok(LenientBool(None))
                }
                fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                    Ok(LenientBool(None))
                }
                fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                    Ok(LenientBool(None))
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                    Ok(LenientBool(None))
                }
                fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(LenientBool(None))
                }
                fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(LenientBool(None))
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                    Ok(LenientBool(None))
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                    Ok(LenientBool(None))
                }
            }
            d.deserialize_any(V)
        }
    }

    pub(super) struct LenientI64(pub Option<i64>);
    impl<'de> de::Deserialize<'de> for LenientI64 {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = LenientI64;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("any JSON value")
                }
                fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                    Ok(LenientI64(Some(v)))
                }
                fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                    Ok(LenientI64(i64::try_from(v).ok()))
                }
                fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                    Ok(LenientI64(None))
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                    Ok(LenientI64(None))
                }
                fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                    Ok(LenientI64(None))
                }
                fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(LenientI64(None))
                }
                fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(LenientI64(None))
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                    Ok(LenientI64(None))
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                    Ok(LenientI64(None))
                }
            }
            d.deserialize_any(V)
        }
    }

    struct LenientUsize(usize);
    impl<'de> de::Deserialize<'de> for LenientUsize {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = LenientUsize;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("any JSON value")
                }
                fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                    Ok(LenientUsize(v as usize))
                }
                fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                    Ok(LenientUsize(if v >= 0 { v as usize } else { 0 }))
                }
                fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                    Ok(LenientUsize(0))
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                    Ok(LenientUsize(0))
                }
                fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                    Ok(LenientUsize(0))
                }
                fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(LenientUsize(0))
                }
                fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(LenientUsize(0))
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                    Ok(LenientUsize(0))
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                    Ok(LenientUsize(0))
                }
            }
            d.deserialize_any(V)
        }
    }

    struct LenientChange {
        path: String,
        added: usize,
        removed: usize,
    }
    impl<'de> de::Deserialize<'de> for LenientChange {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = LenientChange;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("change object")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let (mut path, mut added, mut removed) = (String::new(), 0usize, 0usize);
                    while let Some(key) = map.next_key::<String>()? {
                        match key.as_str() {
                            "path" => {
                                if let Some(s) = map.next_value::<LenientString>()?.0 {
                                    path = s;
                                }
                            }
                            "added" => added = map.next_value::<LenientUsize>()?.0,
                            "removed" => removed = map.next_value::<LenientUsize>()?.0,
                            _ => {
                                let _: IgnoredAny = map.next_value()?;
                            }
                        }
                    }
                    Ok(LenientChange { path, added, removed })
                }
                fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                    Ok(LenientChange { path: String::new(), added: 0, removed: 0 })
                }
                fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                    Ok(LenientChange { path: String::new(), added: 0, removed: 0 })
                }
                fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                    Ok(LenientChange { path: String::new(), added: 0, removed: 0 })
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                    Ok(LenientChange { path: String::new(), added: 0, removed: 0 })
                }
                fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                    Ok(LenientChange { path: String::new(), added: 0, removed: 0 })
                }
                fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(LenientChange { path: String::new(), added: 0, removed: 0 })
                }
                fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(LenientChange { path: String::new(), added: 0, removed: 0 })
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                    Ok(LenientChange { path: String::new(), added: 0, removed: 0 })
                }
            }
            d.deserialize_any(V)
        }
    }

    struct DirectSource(Option<crate::sources::Source>);
    impl<'de> de::Deserialize<'de> for DirectSource {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = DirectSource;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("source object")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let (mut app, mut id, mut title, mut from, mut text) = (None, None, None, None, None);
                    let (mut how_read, mut read_flag, mut at) = (false, false, None);
                    while let Some(key) = map.next_key::<String>()? {
                        match key.as_str() {
                            "app" => app = map.next_value::<LenientString>()?.0,
                            "id" => id = map.next_value::<LenientString>()?.0,
                            "title" => title = map.next_value::<LenientString>()?.0,
                            "from" => from = map.next_value::<LenientString>()?.0,
                            "text" => text = map.next_value::<LenientString>()?.0,
                            "how" => how_read = map.next_value::<LenientString>()?.0.as_deref() == Some("read"),
                            "read" => read_flag = map.next_value::<LenientBool>()?.0 == Some(true),
                            "at" => at = map.next_value::<LenientI64>()?.0,
                            _ => {
                                let _: IgnoredAny = map.next_value()?;
                            }
                        }
                    }
                    let parsed = match (app.as_deref(), id.as_deref(), title.as_deref()) {
                        (Some(a), Some(i), Some(t)) => {
                            crate::sources::Source::from_parts(a, i, how_read || read_flag, t, from.as_deref(), at, text.as_deref())
                        }
                        _ => None,
                    };
                    Ok(DirectSource(parsed))
                }
                fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                    Ok(DirectSource(None))
                }
                fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                    Ok(DirectSource(None))
                }
                fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                    Ok(DirectSource(None))
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                    Ok(DirectSource(None))
                }
                fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                    Ok(DirectSource(None))
                }
                fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(DirectSource(None))
                }
                fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(DirectSource(None))
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                    Ok(DirectSource(None))
                }
            }
            d.deserialize_any(V)
        }
    }

    struct LenientSources(Vec<crate::sources::Source>);
    impl<'de> de::Deserialize<'de> for LenientSources {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = LenientSources;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("sources array")
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                    let mut out = Vec::new();
                    while let Some(item) = seq.next_element::<DirectSource>()? {
                        if let Some(src) = item.0 {
                            out.push(src);
                        }
                    }
                    Ok(LenientSources(out))
                }
                fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                    Ok(LenientSources(Vec::new()))
                }
                fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                    Ok(LenientSources(Vec::new()))
                }
                fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                    Ok(LenientSources(Vec::new()))
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                    Ok(LenientSources(Vec::new()))
                }
                fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                    Ok(LenientSources(Vec::new()))
                }
                fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(LenientSources(Vec::new()))
                }
                fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(LenientSources(Vec::new()))
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                    Ok(LenientSources(Vec::new()))
                }
            }
            d.deserialize_any(V)
        }
    }

    struct DirectPart(Option<AssistantPart>);
    impl<'de> de::Deserialize<'de> for DirectPart {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = DirectPart;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("assistant part object")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let (mut kind, mut text, mut id, mut name, mut output, mut detail) = (None, None, None, None, None, None);
                    let (mut arguments, mut failed, mut change) = (None, false, None);
                    let (mut cited, mut also) = (Vec::new(), Vec::new());
                    while let Some(key) = map.next_key::<String>()? {
                        match key.as_str() {
                            "type" => kind = map.next_value::<LenientString>()?.0,
                            "text" => text = map.next_value::<LenientString>()?.0,
                            "id" => id = map.next_value::<LenientString>()?.0,
                            "name" => name = map.next_value::<LenientString>()?.0,
                            "output" => output = map.next_value::<LenientString>()?.0,
                            "detail" => detail = map.next_value::<LenientString>()?.0,
                            "arguments" => arguments = Some(map.next_value::<Value>()?),
                            "failed" => failed = map.next_value::<LenientBool>()?.0 == Some(true),
                            "change" => change = Some(map.next_value::<LenientChange>()?),
                            "cited" => cited = map.next_value::<LenientSources>()?.0,
                            "also" => also = map.next_value::<LenientSources>()?.0,
                            _ => {
                                let _: IgnoredAny = map.next_value()?;
                            }
                        }
                    }
                    let part = match kind.as_deref() {
                        Some("text") => match (text, change) {
                            (Some(shown), Some(ch)) => {
                                Some(AssistantPart::Change { text: shown, path: ch.path, added: ch.added, removed: ch.removed })
                            }
                            (Some(text), None) => Some(AssistantPart::Text { text }),
                            _ => None,
                        },
                        Some("thinking") => text.map(|text| AssistantPart::Thinking { text }),
                        Some("sources") => Some(AssistantPart::Sources { cited, also }),
                        Some("toolCall") => match (id, name, arguments) {
                            (Some(id), Some(name), Some(arguments)) => Some(AssistantPart::ToolCall { id, name, arguments, failed, output }),
                            _ => None,
                        },
                        Some("notice") => text.map(|label| AssistantPart::Notice { text: label, detail: detail.filter(|s| !s.is_empty()), failed }),
                        _ => None,
                    };
                    Ok(DirectPart(part))
                }
                fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                    Ok(DirectPart(None))
                }
                fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                    Ok(DirectPart(None))
                }
                fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                    Ok(DirectPart(None))
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                    Ok(DirectPart(None))
                }
                fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                    Ok(DirectPart(None))
                }
                fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(DirectPart(None))
                }
                fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(DirectPart(None))
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                    Ok(DirectPart(None))
                }
            }
            d.deserialize_any(V)
        }
    }

    struct LenientParts(Vec<AssistantPart>);
    impl<'de> de::Deserialize<'de> for LenientParts {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = LenientParts;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("parts array")
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                    let mut out = Vec::new();
                    while let Some(part) = seq.next_element::<DirectPart>()? {
                        if let Some(p) = part.0 {
                            out.push(p);
                        }
                    }
                    Ok(LenientParts(out))
                }
                fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                    Ok(LenientParts(Vec::new()))
                }
                fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                    Ok(LenientParts(Vec::new()))
                }
                fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                    Ok(LenientParts(Vec::new()))
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                    Ok(LenientParts(Vec::new()))
                }
                fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                    Ok(LenientParts(Vec::new()))
                }
                fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(LenientParts(Vec::new()))
                }
                fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(LenientParts(Vec::new()))
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                    Ok(LenientParts(Vec::new()))
                }
            }
            d.deserialize_any(V)
        }
    }

    enum OriginField {
        Absent,
        Valid(Origin),
        Invalid,
    }

    pub(super) struct DirectLogLine(pub Option<LogEntry>);
    impl<'de> de::Deserialize<'de> for DirectLogLine {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = DirectLogLine;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("log entry object")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let (mut kind, mut created_at, mut at, mut text, mut lane, mut error, mut command, mut output) =
                        (None, None, None, None, None, None, None, None);
                    let mut origin = OriginField::Absent;
                    let mut content = Vec::new();
                    let mut exit_code: Option<i32> = None;
                    let mut excluded = false;
                    while let Some(key) = map.next_key::<String>()? {
                        match key.as_str() {
                            "type" => kind = map.next_value::<LenientString>()?.0,
                            "createdAt" => created_at = map.next_value::<LenientString>()?.0,
                            "at" => at = map.next_value::<LenientString>()?.0,
                            "text" => text = map.next_value::<LenientString>()?.0,
                            "origin" => {
                                origin = match map.next_value::<LenientString>()?.0.as_deref() {
                                    Some("follow_up") => OriginField::Valid(Origin::FollowUp),
                                    Some("inbox") => OriginField::Valid(Origin::Inbox),
                                    _ => OriginField::Invalid,
                                };
                            }
                            "lane" => lane = map.next_value::<LenientString>()?.0,
                            "content" => content = map.next_value::<LenientParts>()?.0,
                            "error" => error = map.next_value::<LenientString>()?.0,
                            "command" => command = map.next_value::<LenientString>()?.0,
                            "output" => output = map.next_value::<LenientString>()?.0,
                            "exitCode" => exit_code = map.next_value::<LenientI64>()?.0.and_then(|c| i32::try_from(c).ok()),
                            "excluded" => excluded = map.next_value::<LenientBool>()?.0.unwrap_or(false),
                            _ => {
                                let _: IgnoredAny = map.next_value()?;
                            }
                        }
                    }
                    let clean_lane = |raw: Option<String>| -> Option<String> {
                        let s = raw?;
                        let trimmed = s.trim();
                        (!crate::lanes::is_primary(trimmed) && crate::lanes::is_valid_lane_id(trimmed)).then(|| trimmed.to_string())
                    };
                    let parsed = match kind.as_deref() {
                        Some("conversation") => Some(LogEntry::Conversation { created_at: created_at.unwrap_or_default() }),
                        Some("user") => {
                            let origin = match origin {
                                OriginField::Absent => None,
                                OriginField::Valid(o) => Some(o),
                                OriginField::Invalid => return Ok(DirectLogLine(None)),
                            };
                            Some(LogEntry::User { at: at.unwrap_or_default(), text: text.unwrap_or_default(), origin, lane: clean_lane(lane) })
                        }
                        Some("assistant") => Some(LogEntry::Assistant {
                            at: at.unwrap_or_default(),
                            content,
                            error: error.filter(|e| !e.is_empty()),
                            lane: clean_lane(lane),
                        }),
                        Some("command") => Some(LogEntry::Command {
                            at: at.unwrap_or_default(),
                            command: command.unwrap_or_default(),
                            output: output.unwrap_or_default(),
                            exit_code,
                            excluded,
                        }),
                        _ => None,
                    };
                    Ok(DirectLogLine(parsed))
                }
                fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                    Ok(DirectLogLine(None))
                }
                fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                    Ok(DirectLogLine(None))
                }
                fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                    Ok(DirectLogLine(None))
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                    Ok(DirectLogLine(None))
                }
                fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                    Ok(DirectLogLine(None))
                }
                fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(DirectLogLine(None))
                }
                fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                    Ok(DirectLogLine(None))
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                    Ok(DirectLogLine(None))
                }
            }
            d.deserialize_any(V)
        }
    }
}

/// Who a `user` entry is from when it is not the owner typing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    FollowUp,
    /// What arrived from standalone `for-youd` (`<for-you>` / `<inbox>`), handed to the ghost with the next message.
    Inbox,
}

impl Origin {
    fn as_str(self) -> &'static str {
        match self {
            Self::FollowUp => "follow_up",
            Self::Inbox => "inbox",
        }
    }
}

/// One line of the log. `at` and `created_at` are ISO times as `crate::clock` writes them.
#[derive(Debug, Clone, PartialEq)]
pub enum LogEntry {
    Conversation {
        created_at: String,
    },
    /// `origin` is None for an owner message; `lane` is None for `"main"`.
    User {
        at: String,
        text: String,
        origin: Option<Origin>,
        lane: Option<String>,
    },
    Assistant {
        at: String,
        content: Vec<AssistantPart>,
        error: Option<String>,
        lane: Option<String>,
    },
    /// The owner's `!command`; `exit_code` is None when a signal ended it.
    Command {
        at: String,
        command: String,
        output: String,
        exit_code: Option<i32>,
        excluded: bool,
    },
}

impl LogEntry {
    /// A message added now on the primary lane: the owner's, or with an `origin`, a follow-up or inbox block.
    #[cfg(test)]
    pub fn user(text: impl Into<String>, origin: Option<Origin>) -> Self {
        Self::user_on_lane(text, origin, crate::lanes::PRIMARY_LANE)
    }

    /// A message added now on `lane` (`"main"` is stored as `None`).
    pub fn user_on_lane(text: impl Into<String>, origin: Option<Origin>, lane: &str) -> Self {
        let lane = (!crate::lanes::is_primary(lane)).then(|| lane.to_string());
        Self::User { at: crate::clock::now_iso(), text: text.into(), origin, lane }
    }

    /// The internal execution lane this entry belongs to (`"main"` when unset or for commands).
    pub fn lane_id(&self) -> &str {
        match self {
            Self::User { lane, .. } | Self::Assistant { lane, .. } => lane.as_deref().unwrap_or(crate::lanes::PRIMARY_LANE),
            Self::Conversation { .. } | Self::Command { .. } => crate::lanes::PRIMARY_LANE,
        }
    }

    /// When the entry was added; None for the `conversation` line, which has `created_at`.
    pub(crate) fn at(&self) -> Option<&str> {
        match self {
            Self::Conversation { .. } => None,
            Self::User { at, .. } | Self::Assistant { at, .. } | Self::Command { at, .. } => Some(at),
        }
    }

    /// The line's JSON, its keys in the order the log's tests pin.
    pub fn to_json(&self) -> Value {
        match self {
            Self::Conversation { created_at } => json!({ "type": "conversation", "createdAt": created_at }),
            Self::User { at, text, origin, lane } => {
                let mut entry = json!({ "type": "user", "at": at, "text": text });
                if let Some(origin) = origin {
                    entry["origin"] = json!(origin.as_str());
                }
                if let Some(lane) = lane.as_deref().filter(|l| !crate::lanes::is_primary(l)) {
                    entry["lane"] = json!(lane);
                }
                entry
            }
            Self::Assistant { at, content, error, lane } => {
                let mut entry = json!({ "type": "assistant", "at": at, "content": content.iter().map(AssistantPart::to_json).collect::<Vec<_>>() });
                if let Some(error) = error {
                    entry["error"] = json!(error);
                }
                if let Some(lane) = lane.as_deref().filter(|l| !crate::lanes::is_primary(l)) {
                    entry["lane"] = json!(lane);
                }
                entry
            }
            Self::Command { at, command, output, exit_code, excluded } => {
                json!({ "type": "command", "at": at, "command": command, "output": output, "exitCode": exit_code, "excluded": excluded })
            }
        }
    }
}

pub fn log_path(conversation_dir: &Path) -> PathBuf {
    conversation_dir.join(LOG_FILENAME)
}

/// `text` cut to the stored character limit without splitting a character.
fn bound_in_place(text: &mut String) {
    if text.len() > MAX_LOG_TEXT {
        let keep = text::prefix(text, MAX_LOG_TEXT).len();
        text.truncate(keep);
    }
}

fn needs_bound(entry: &LogEntry) -> bool {
    match entry {
        LogEntry::User { text, .. } => text.len() > MAX_LOG_TEXT,
        LogEntry::Command { output, .. } => output.len() > MAX_LOG_TEXT,
        LogEntry::Assistant { content, error, .. } => {
            error.as_deref() == Some("")
                || content.iter().any(|part| match part {
                    AssistantPart::Text { text } | AssistantPart::Thinking { text } => text.len() > MAX_LOG_TEXT,
                    AssistantPart::Notice { text, detail, .. } => {
                        text.len() > MAX_LOG_TEXT || detail.as_ref().is_some_and(|d| d.len() > MAX_LOG_TEXT)
                    }
                    AssistantPart::ToolCall { output, .. } => output.as_ref().is_some_and(|o| o.len() > MAX_LOG_TEXT),
                    _ => false,
                })
        }
        LogEntry::Conversation { .. } => false,
    }
}

pub(crate) fn bounded_entry(entry: &LogEntry) -> LogEntry {
    let mut entry = entry.clone();
    match &mut entry {
        LogEntry::User { text, .. } => bound_in_place(text),
        LogEntry::Command { output, .. } => bound_in_place(output),
        LogEntry::Assistant { content, error, .. } => {
            for part in content {
                match part {
                    AssistantPart::Text { text } | AssistantPart::Thinking { text } => bound_in_place(text),
                    AssistantPart::Notice { text, detail, .. } => {
                        bound_in_place(text);
                        if let Some(d) = detail {
                            bound_in_place(d);
                        }
                    }
                    AssistantPart::ToolCall { output: Some(out), .. } => bound_in_place(out),
                    _ => {}
                }
            }
            if error.as_deref() == Some("") {
                *error = None;
            }
        }
        LogEntry::Conversation { .. } => {}
    }
    entry
}

/// Add entries to the conversation's log in one write, making its directory (0700) and the file (0600) when new.
pub fn append_log(conversation_dir: &Path, entries: &[LogEntry]) -> io::Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(conversation_dir)?;
    let mut lines = String::new();
    for entry in entries {
        let json = if needs_bound(entry) { bounded_entry(entry).to_json() } else { entry.to_json() };
        lines.push_str(&json.to_string());
        lines.push('\n');
    }
    std::fs::OpenOptions::new().append(true).create(true).mode(0o600).open(log_path(conversation_dir))?.write_all(lines.as_bytes())
}

/// Stream `.jsonl` lines from `path` directly into `T` without buffering the whole file or a `serde_json::Value` DOM.
fn stream_log_file<T>(path: &Path, mut wrap: impl FnMut(LogEntry) -> T) -> io::Result<Option<Vec<T>>> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut entries = Vec::new();
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        let line = buf.strip_suffix(b"\n").unwrap_or(&buf);
        // A partial line is what a crash mid-append leaves; the rest stands.
        if let Some(entry) = parse_entry(line) {
            entries.push(wrap(entry));
        }
    }
    Ok(Some(entries))
}

/// Every well-formed entry from `path`, or None when absent; a torn last line from a crash is skipped.
pub fn read_log_file(path: &Path) -> io::Result<Option<Vec<LogEntry>>> {
    stream_log_file(path, |e| e)
}

/// Every well-formed entry from `path` wrapped directly in `Arc<LogEntry>` for zero-clone log caching.
pub fn read_log_file_arcs(path: &Path) -> io::Result<Option<Vec<Arc<LogEntry>>>> {
    stream_log_file(path, Arc::new)
}

/// Every well-formed entry, or None when the conversation has no log; a torn last line from a crash is skipped.
pub fn read_log(conversation_dir: &Path) -> io::Result<Option<Vec<LogEntry>>> {
    read_log_file(&log_path(conversation_dir))
}

/// Every well-formed entry wrapped in `Arc<LogEntry>`, or None when the conversation has no log.
pub fn read_log_arcs(conversation_dir: &Path) -> io::Result<Option<Vec<Arc<LogEntry>>>> {
    read_log_file_arcs(&log_path(conversation_dir))
}

/// Valid archived session IDs: safe portable filename stems (never `"current"`, never starting with `.`).
pub fn is_valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id != "current"
        && !id.starts_with('.')
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub fn archive_session_path(archive_dir: &Path, id: &str) -> PathBuf {
    archive_dir.join(format!("{id}.jsonl"))
}

/// Metadata summary of a live or archived conversation log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: String,
    pub current: bool,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub message_count: usize,
    pub preview: Option<String>,
    pub bytes: u64,
}

impl SessionSummary {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "current": self.current,
            "createdAt": self.created_at,
            "updatedAt": self.updated_at,
            "messageCount": self.message_count,
            "preview": self.preview,
            "bytes": self.bytes,
        })
    }
}

/// Derive a `SessionSummary` directly from parsed entries (no sidecar index required).
pub fn summarize_session<E: Borrow<LogEntry>>(id: String, current: bool, entries: &[E], bytes: u64) -> SessionSummary {
    let state = log_state(entries);
    let created_at = entries.iter().find_map(|entry| match entry.borrow() {
        LogEntry::Conversation { created_at } => Some(created_at.clone()),
        other => other.at().map(str::to_string),
    });
    SessionSummary { id, current, created_at, updated_at: state.active_at, message_count: state.message_count, preview: state.preview, bytes }
}

fn session_stem_from_iso(iso: &str) -> String {
    let core = iso.get(..19).unwrap_or(iso);
    let stem: String = core
        .chars()
        .map(|ch| match ch {
            ':' => '-',
            c if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') => c,
            _ => '-',
        })
        .collect();
    if stem.is_empty() { "session".to_string() } else { format!("{stem}Z") }
}

/// Copy a non-empty conversation log into `archive_dir/<session_id>.jsonl` atomically with mode 0600.
/// Returns `Ok(None)` when the conversation has no renderable messages.
pub fn archive_log_file(src_conversation_dir: &Path, archive_dir: &Path, now_ms: i64) -> io::Result<Option<String>> {
    let src = log_path(src_conversation_dir);
    let raw = match std::fs::read(&src) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let entries: Vec<LogEntry> = raw.split(|b| *b == b'\n').filter_map(parse_entry).collect();
    let summary = summarize_session(String::new(), false, &entries, raw.len() as u64);
    if summary.message_count == 0 {
        return Ok(None);
    }
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(archive_dir)?;
    let base_iso = summary.created_at.unwrap_or_else(|| crate::clock::iso(now_ms));
    let base_id = session_stem_from_iso(&base_iso);
    let mut id = base_id.clone();
    let mut suffix = 2usize;
    while archive_session_path(archive_dir, &id).exists() {
        id = format!("{base_id}-{suffix}");
        suffix += 1;
    }
    let dst = archive_session_path(archive_dir, &id);
    let tmp = archive_dir.join(format!(".{id}.tmp.{}", std::process::id()));
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?.write_all(&raw)?;
    std::fs::rename(&tmp, &dst)?;
    crate::archive_index::on_archive_created(archive_dir);
    Ok(Some(id))
}

/// List valid archived session IDs in `archive_dir` (newest ID first) without reading file contents.
pub fn list_archived_session_ids(archive_dir: &Path) -> io::Result<Vec<String>> {
    let dir = match std::fs::read_dir(archive_dir) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut ids = Vec::new();
    for entry in dir.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else { continue };
        let Some(id) = name.strip_suffix(".jsonl") else { continue };
        if !is_valid_session_id(id) {
            continue;
        }
        if entry.metadata().is_ok_and(|m| m.is_file()) {
            ids.push(id.to_string());
        }
    }
    ids.sort_by(|a, b| b.cmp(a));
    Ok(ids)
}

/// List archived sessions in `archive_dir`, sorted newest-first. Uses the rebuildable SQLite FTS5
/// sidecar index when available, falling back cleanly to direct `.jsonl` scans if the index cannot open.
pub fn list_archived_sessions(archive_dir: &Path) -> io::Result<Vec<SessionSummary>> {
    if let Ok(indexed) = crate::archive_index::list_sessions(archive_dir) {
        return Ok(indexed);
    }
    let dir = match std::fs::read_dir(archive_dir) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut sessions = Vec::new();
    for entry in dir.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else { continue };
        let Some(id) = name.strip_suffix(".jsonl") else { continue };
        if !is_valid_session_id(id) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        if let Ok(Some(entries)) = read_log_file(&path) {
            sessions.push(summarize_session(id.to_string(), false, &entries, meta.len()));
        }
    }
    sessions.sort_by(|a, b| {
        b.updated_at
            .as_deref()
            .unwrap_or("")
            .cmp(a.updated_at.as_deref().unwrap_or(""))
            .then_with(|| b.created_at.as_deref().unwrap_or("").cmp(a.created_at.as_deref().unwrap_or("")))
            .then_with(|| b.id.cmp(&a.id))
    });
    Ok(sessions)
}

/// Permanently remove one archived session file (privacy wipe) and drop it from the sidecar index. Returns `true` if deleted.
pub fn delete_archived_session(archive_dir: &Path, id: &str) -> io::Result<bool> {
    if !is_valid_session_id(id) {
        return Ok(false);
    }
    match std::fs::remove_file(archive_session_path(archive_dir, id)) {
        Ok(()) => {
            crate::archive_index::on_archive_deleted(archive_dir, id);
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Permanently remove all archived session files and purge the sidecar search index (privacy wipe). Returns count removed.
pub fn delete_all_archived_sessions(archive_dir: &Path) -> io::Result<usize> {
    let dir = match std::fs::read_dir(archive_dir) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            crate::archive_index::purge_index(archive_dir);
            return Ok(0);
        }
        Err(error) => return Err(error),
    };
    let mut removed = 0usize;
    for entry in dir.flatten() {
        let path = entry.path();
        let Some(id) = path.file_name().and_then(|s| s.to_str()).and_then(|n| n.strip_suffix(".jsonl")) else {
            continue;
        };
        if is_valid_session_id(id) && std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    crate::archive_index::purge_index(archive_dir);
    Ok(removed)
}

/// The first line of a new log.
pub fn new_conversation_entry(now_ms: i64) -> LogEntry {
    LogEntry::Conversation { created_at: crate::clock::iso(now_ms) }
}

/// Per-lane attention summary derived from `.conversation.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LaneLogState {
    pub updated_at: String,
    pub last_assistant_at: Option<String>,
    pub failed: bool,
    pub title: String,
    pub preview: String,
}

/// What `GET /api/conversation` says of the log.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LogState {
    /// The first line of the first thing the owner wrote.
    pub preview: Option<String>,
    pub message_count: usize,
    /// When the owner or the ghost last added to the conversation.
    pub active_at: Option<String>,
    /// Per-lane latest activity and failure state (for per-lane unread tracking).
    pub lanes: BTreeMap<String, LaneLogState>,
}

/// A line that is one attached image and nothing else: `![…](attachments/<name>)`.
fn is_attachment_line(line: &str) -> bool {
    let name = line
        .strip_prefix("![")
        .and_then(|rest| rest.split_once(']'))
        .and_then(|(_, rest)| rest.strip_prefix("(attachments/"))
        .and_then(|rest| rest.strip_suffix(')'));
    name.is_some_and(|name| {
        !name.is_empty() && !name.contains(|character: char| character == ')' || character == '\u{feff}' || character.is_whitespace())
    })
}

/// The first line of `lines` that says anything, cut to the preview's length.
fn first_line<'a>(lines: impl Iterator<Item = &'a str>) -> Option<String> {
    let line = lines.map(str::trim).find(|line| !line.is_empty())?;
    Some(if text::len(line) > PREVIEW_MAX { text::prefix(line, PREVIEW_MAX).trim_end().to_string() } else { line.to_string() })
}

fn prompt_title(text: &str) -> Option<String> {
    let words = text.split('\n').filter(|line| !is_attachment_line(line.strip_suffix('\r').unwrap_or(line)));
    let raw = first_line(words).or_else(|| (!text.trim().is_empty()).then(|| "Photo".to_string()))?;
    Some(if text::len(&raw) > 60 { format!("{}…", text::prefix(&raw, 59).trim_end()) } else { raw })
}

/// Whether an assistant error string represents an aborted turn or command
/// (manual Stop or daemon shutdown) rather than an unexpected model/runtime failure.
pub(crate) fn is_aborted_error(error: &str) -> bool {
    error.starts_with("Turn aborted") || error.starts_with("Command aborted")
}

impl LogState {
    pub fn observe(&mut self, entry: &LogEntry) {
        self.message_count += message_count(entry);
        if let Some(at) = entry.at() {
            self.active_at = (!at.is_empty()).then(|| at.to_string());
        }
        match entry {
            LogEntry::User { at, text, origin, .. } => {
                if origin.is_none() && self.preview.is_none() {
                    // The owner's words, without the lines that only attach an image; a message of attachments alone still says what it was.
                    let words = text.split('\n').filter(|line| !is_attachment_line(line.strip_suffix('\r').unwrap_or(line)));
                    self.preview = first_line(words).or_else(|| (!text.trim().is_empty()).then(|| "Photo".to_string()));
                }
                let lane = self.lanes.entry(entry.lane_id().to_string()).or_default();
                if !at.is_empty() {
                    lane.updated_at = at.clone();
                }
                if lane.title.is_empty()
                    && (origin.is_none() || matches!(origin, Some(Origin::FollowUp)))
                    && let Some(title) = prompt_title(text)
                {
                    lane.title = title;
                }
            }
            LogEntry::Assistant { at, content, error, .. } => {
                let lane = self.lanes.entry(entry.lane_id().to_string()).or_default();
                if !at.is_empty() {
                    lane.updated_at = at.clone();
                    lane.last_assistant_at = Some(at.clone());
                }
                lane.failed = error.as_deref().is_some_and(|e| !is_aborted_error(e));
                let reply_line = error
                    .as_deref()
                    .and_then(|e| first_line(e.split('\n')))
                    .or_else(|| {
                        content.iter().rev().find_map(|part| match part {
                            AssistantPart::Text { text } => first_line(text.split('\n')),
                            _ => None,
                        })
                    })
                    .unwrap_or_default();
                lane.preview = if text::len(&reply_line) > 100 { format!("{}…", text::prefix(&reply_line, 99).trim_end()) } else { reply_line };
            }
            LogEntry::Command { at, command, output, exit_code, excluded: false, .. } => {
                if self.preview.is_none() {
                    self.preview = first_line(format!("!{command}").split('\n'));
                }
                let lane = self.lanes.entry(crate::lanes::PRIMARY_LANE.to_string()).or_default();
                if !at.is_empty() {
                    lane.updated_at = at.clone();
                }
                if let Some(title) = first_line(format!("!{command}").split('\n')) {
                    lane.title = if text::len(&title) > 60 { format!("{}…", text::prefix(&title, 59).trim_end()) } else { title };
                }
                let out_line = first_line(output.split('\n')).unwrap_or_default();
                lane.preview = if text::len(&out_line) > 100 { format!("{}…", text::prefix(&out_line, 99).trim_end()) } else { out_line };
                lane.failed = exit_code.is_some_and(|c| c != 0);
            }
            _ => {}
        }
    }
}

pub(crate) fn first_line_for_index(text: &str) -> Option<String> {
    first_line(text.split('\n'))
}

pub(crate) fn prompt_title_for_index(text: &str) -> Option<String> {
    prompt_title(text)
}

pub fn log_state<E: Borrow<LogEntry>>(entries: &[E]) -> LogState {
    let mut state = LogState::default();
    for entry in entries {
        state.observe(entry.borrow());
    }
    state
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    User,
    Assistant,
    Inbox,
}

impl Role {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Inbox => "inbox",
        }
    }
}

/// One message of a transcript page, as the API serves it.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptMessage {
    role: Role,
    content: Vec<AssistantPart>,
    entry_id: String,
    content_truncated: bool,
    error_message: Option<String>,
    lane: Option<String>,
}

impl TranscriptMessage {
    /// `role`, `content`, `entryId`, then `contentTruncated: true`, `errorMessage`, and non-main `lane` only when they apply.
    pub fn to_json(&self) -> Value {
        let mut message = json!({ "role": self.role.as_str(), "content": self.content.iter().map(AssistantPart::to_json).collect::<Vec<_>>(), "entryId": self.entry_id });
        if self.content_truncated {
            message["contentTruncated"] = Value::Bool(true);
        }
        if let Some(error) = &self.error_message {
            message["errorMessage"] = json!(error);
        }
        if let Some(lane) = self.lane.as_deref().filter(|l| !crate::lanes::is_primary(l)) {
            message["lane"] = json!(lane);
        }
        message
    }
}

fn command_text(output: &str, exit_code: Option<i32>) -> String {
    let status = match exit_code {
        Some(0) => String::new(),
        Some(code) => format!("\n\n(exit {code})"),
        None => "\n\n(exit signal)".to_string(),
    };
    // A fence longer than any backtick run inside, so output holding ``` stays code.
    let (mut fence_length, mut run) = (3, 0);
    for character in output.chars() {
        run = if character == '`' { run + 1 } else { 0 };
        fence_length = fence_length.max(run + 1);
    }
    let fence = "`".repeat(fence_length);
    format!("{fence}\n{}\n{fence}{status}", output.trim_end())
}

fn is_log_truncated(s: &str) -> bool {
    s.len() >= MAX_LOG_TEXT && text::len(s) >= MAX_LOG_TEXT
}

/// One entry's renderable messages from its `skip`th, at most `take` of them;
/// `entry_id` names the entry, e<ordinal>.
fn entry_messages(entry: &LogEntry, entry_id: &str, skip: usize, take: usize) -> Vec<TranscriptMessage> {
    let message = |role, content, entry_id: String, lane: Option<String>| TranscriptMessage {
        role,
        content,
        entry_id,
        content_truncated: false,
        error_message: None,
        lane,
    };
    match entry {
        LogEntry::User { text, origin, lane, .. } => vec![TranscriptMessage {
            content_truncated: is_log_truncated(text),
            ..message(
                match origin {
                    Some(Origin::Inbox) => Role::Inbox,
                    _ => Role::User,
                },
                vec![AssistantPart::text(text.as_str())],
                entry_id.to_string(),
                lane.clone(),
            )
        }],
        LogEntry::Assistant { content, error, lane, .. } => {
            let truncated = content.iter().any(|part| match part {
                AssistantPart::Text { text } | AssistantPart::Thinking { text } => is_log_truncated(text),
                AssistantPart::Notice { text, detail, .. } => is_log_truncated(text) || detail.as_deref().is_some_and(is_log_truncated),
                AssistantPart::ToolCall { output, .. } => output.as_deref().is_some_and(is_log_truncated),
                _ => false,
            });
            vec![TranscriptMessage {
                content_truncated: truncated,
                error_message: error.clone().filter(|error| !error.is_empty()),
                ..message(Role::Assistant, content.clone(), entry_id.to_string(), lane.clone())
            }]
        }
        LogEntry::Command { command, output, exit_code, excluded: false, .. } => {
            // The owner's `!command`, then its output, as the live turn showed them.
            let mut messages = Vec::new();
            if skip == 0 {
                messages.push(message(Role::User, vec![AssistantPart::text(format!("!{command}"))], entry_id.to_string(), None));
            }
            if skip.saturating_add(take) > 1 {
                messages.push(TranscriptMessage {
                    content_truncated: is_log_truncated(output) || output.starts_with(TRUNCATED_COMMAND_PREFIX),
                    ..message(Role::Assistant, vec![AssistantPart::text(command_text(output, *exit_code))], format!("{entry_id}o"), None)
                });
            }
            messages
        }
        _ => Vec::new(),
    }
}

/// How many transcript messages an entry shows: a `!command` is two, the owner's words and its output.
pub(crate) fn message_count(entry: &LogEntry) -> usize {
    match entry {
        LogEntry::Command { excluded, .. } => {
            if *excluded {
                0
            } else {
                2
            }
        }
        LogEntry::User { .. } | LogEntry::Assistant { .. } => 1,
        LogEntry::Conversation { .. } => 0,
    }
}

pub(crate) fn parse_entry(bytes: &[u8]) -> Option<LogEntry> {
    if bytes.is_empty() {
        return None;
    }
    match std::str::from_utf8(bytes) {
        Ok(line) => serde_json::from_str::<direct_de::DirectLogLine>(line).ok()?.0,
        Err(_) => serde_json::from_str::<direct_de::DirectLogLine>(&String::from_utf8_lossy(bytes)).ok()?.0,
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct TranscriptPage {
    pub messages: Vec<TranscriptMessage>,
    /// Every message in the conversation, not only this page's.
    pub total: usize,
}

/// Messages `offset..offset + limit` of the conversation, each named by its entry's place in the log.
pub fn transcript_page<E: Borrow<LogEntry>>(entries: &[E], offset: usize, limit: usize) -> TranscriptPage {
    let end = offset.saturating_add(limit);
    let mut page = TranscriptPage::default();
    for (index, entry) in entries.iter().enumerate() {
        let entry = entry.borrow();
        let count = message_count(entry);
        let first = page.total;
        page.total += count;
        if count == 0 || first >= end || page.total <= offset {
            continue;
        }
        page.messages.extend(entry_messages(entry, &format!("e{index}"), offset.saturating_sub(first), end - offset.max(first)));
    }
    page
}

/// The newest `limit` transcript messages in chronological order, plus their starting `offset`.
pub fn transcript_page_tail<E: Borrow<LogEntry>>(entries: &[E], limit: usize) -> (TranscriptPage, usize) {
    let total: usize = entries.iter().map(|e| message_count(e.borrow())).sum();
    let offset = total.saturating_sub(limit);
    (transcript_page(entries, offset, limit), offset)
}

/// Messages `offset..offset + limit` filtered to one lane, keeping each message's stable global `entryId`.
pub fn transcript_page_for_lane<E: Borrow<LogEntry>>(entries: &[E], lane: &str, offset: usize, limit: usize) -> TranscriptPage {
    let primary = crate::lanes::is_primary(lane);
    let end = offset.saturating_add(limit);
    let mut page = TranscriptPage::default();
    for (index, entry) in entries.iter().enumerate() {
        let entry = entry.borrow();
        if entry.lane_id() != lane || (!primary && matches!(entry, LogEntry::Command { .. })) {
            continue;
        }
        let count = message_count(entry);
        let first = page.total;
        page.total += count;
        if count == 0 || first >= end || page.total <= offset {
            continue;
        }
        page.messages.extend(entry_messages(entry, &format!("e{index}"), offset.saturating_sub(first), end - offset.max(first)));
    }
    page
}

/// The newest `limit` renderable transcript messages for one lane, plus their starting lane-scoped `offset`.
pub fn transcript_page_tail_for_lane<E: Borrow<LogEntry>>(entries: &[E], lane: &str, limit: usize) -> (TranscriptPage, usize) {
    let primary = crate::lanes::is_primary(lane);
    let total: usize = entries
        .iter()
        .map(Borrow::borrow)
        .filter(|e| e.lane_id() == lane && (primary || !matches!(e, LogEntry::Command { .. })))
        .map(message_count)
        .sum();
    let offset = total.saturating_sub(limit);
    (transcript_page_for_lane(entries, lane, offset, limit), offset)
}

/// One matching transcript message from searching live or archived conversation logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptHit {
    /// Session ID when searching across sessions or a non-current archive (`"current"` or archive stem).
    pub session: Option<String>,
    /// 0-based message offset matching `transcript_page()` and `ghost show [--session <id>] --around <offset>`.
    pub offset: usize,
    pub entry_id: String,
    pub at: String,
    pub role: &'static str,
    pub lane: Option<String>,
    pub snippet: String,
    score: usize,
}

impl TranscriptHit {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        session: Option<String>,
        offset: usize,
        entry_id: String,
        at: String,
        role: &'static str,
        lane: Option<String>,
        snippet: String,
        score: usize,
    ) -> Self {
        Self { session, offset, entry_id, at, role, lane, snippet, score }
    }

    pub(crate) fn rank_cmp(&self, other: &Self) -> std::cmp::Ordering {
        other.score.cmp(&self.score).then_with(|| other.at.cmp(&self.at)).then_with(|| other.offset.cmp(&self.offset))
    }

    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "offset": self.offset,
            "entryId": self.entry_id,
            "at": self.at,
            "role": self.role,
            "snippet": self.snippet,
        });
        if let Some(session) = &self.session {
            obj["session"] = json!(session);
        }
        if let Some(lane) = self.lane.as_deref().filter(|l| !crate::lanes::is_primary(l)) {
            obj["lane"] = json!(lane);
        }
        obj
    }
}

/// Ranked results from searching `.conversation.jsonl` by keyword terms.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TranscriptSearch {
    pub matches: Vec<TranscriptHit>,
    pub total_matches: usize,
    pub total_messages: usize,
}

/// One `(session, date, lane)` bucket in `ghost show --index`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptBucket {
    pub session: Option<String>,
    pub date: String,
    pub lane: Option<String>,
    pub messages: usize,
    pub first_offset: usize,
    pub last_offset: usize,
    pub first_at: String,
    pub last_at: String,
    pub preview: String,
}

impl TranscriptBucket {
    pub(crate) fn rank_cmp(&self, other: &Self) -> std::cmp::Ordering {
        other.last_at.cmp(&self.last_at).then_with(|| other.date.cmp(&self.date)).then_with(|| other.last_offset.cmp(&self.last_offset))
    }

    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "date": self.date,
            "messages": self.messages,
            "firstOffset": self.first_offset,
            "lastOffset": self.last_offset,
            "firstAt": self.first_at,
            "lastAt": self.last_at,
            "preview": self.preview,
        });
        if let Some(session) = &self.session {
            obj["session"] = json!(session);
        }
        if let Some(lane) = self.lane.as_deref().filter(|l| !crate::lanes::is_primary(l)) {
            obj["lane"] = json!(lane);
        }
        obj
    }
}

/// Timeline/lane summary over one or more conversation logs (`ghost show --index`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TranscriptIndex {
    pub buckets: Vec<TranscriptBucket>,
    pub total_buckets: usize,
    pub total_messages: usize,
}

/// Valid `--role` values accepted by transcript search.
pub fn is_valid_search_role(role: &str) -> bool {
    matches!(role, "user" | "assistant" | "command" | "inbox")
}

fn push_searchable(out: &mut String, piece: &str) {
    let trimmed = piece.trim();
    if trimmed.is_empty() {
        return;
    }
    if !out.is_empty() {
        out.push(' ');
    }
    out.push_str(trimmed);
}

pub(crate) fn entry_searchable_messages(entry: &LogEntry, entry_id: &str) -> Vec<(String, &'static str, bool, String)> {
    match entry {
        LogEntry::User { text, origin, .. } => {
            let role = match origin {
                Some(Origin::Inbox) => Role::Inbox.as_str(),
                _ => Role::User.as_str(),
            };
            vec![(entry_id.to_string(), role, false, text.clone())]
        }
        LogEntry::Assistant { content, error, .. } => {
            let mut text = String::new();
            for part in content {
                match part {
                    AssistantPart::Text { text: t } | AssistantPart::Thinking { text: t } => push_searchable(&mut text, t),
                    AssistantPart::Change { text: t, path, .. } => {
                        push_searchable(&mut text, path);
                        push_searchable(&mut text, t);
                    }
                    AssistantPart::ToolCall { name, arguments, output, .. } => {
                        push_searchable(&mut text, name);
                        push_searchable(&mut text, &arguments.to_string());
                        if let Some(out) = output {
                            push_searchable(&mut text, out);
                        }
                    }
                    AssistantPart::Notice { text: t, detail, .. } => {
                        push_searchable(&mut text, t);
                        if let Some(d) = detail {
                            push_searchable(&mut text, d);
                        }
                    }
                    AssistantPart::Sources { cited, also } => {
                        for src in cited.iter().chain(also.iter()) {
                            push_searchable(&mut text, &src.title);
                            push_searchable(&mut text, &src.id);
                            if let Some(from) = &src.from {
                                push_searchable(&mut text, from);
                            }
                            if let Some(snippet) = &src.text {
                                push_searchable(&mut text, snippet);
                            }
                        }
                    }
                }
            }
            if let Some(err) = error {
                push_searchable(&mut text, err);
            }
            vec![(entry_id.to_string(), Role::Assistant.as_str(), false, text)]
        }
        LogEntry::Command { command, output, excluded: false, .. } => vec![
            (entry_id.to_string(), Role::User.as_str(), true, format!("!{command}")),
            (format!("{entry_id}o"), Role::Assistant.as_str(), true, output.clone()),
        ],
        _ => Vec::new(),
    }
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Lightweight ASCII English stemmer for words >= 4 letters (`moved`/`moving`/`move` -> `mov`,
/// `invoices`/`invoiced`/`invoice` -> `invoic`, `cities`/`city` -> `cit`). Both query and document
/// words must be >= 4 ASCII letters so short words like `not` never collide with `note`/`notes`.
pub(crate) fn ascii_stem(word: &str) -> Option<&str> {
    if word.len() < 4 || !word.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let mut s = word;
    if s.len() >= 6 && (s.ends_with("ies") || s.ends_with("ied")) {
        s = &s[..s.len() - 3];
    } else if s.len() >= 6 && s.ends_with("ing") {
        s = &s[..s.len() - 3];
        let b = s.as_bytes();
        if b.len() >= 4 && b[b.len() - 1] == b[b.len() - 2] {
            s = &s[..b.len() - 1];
        }
    } else if s.len() >= 5 && (s.ends_with("ed") || s.ends_with("es")) {
        s = &s[..s.len() - 2];
        let b = s.as_bytes();
        if b.len() >= 4 && b[b.len() - 1] == b[b.len() - 2] {
            s = &s[..b.len() - 1];
        }
    } else if s.len() >= 4 && s.ends_with('s') && !s.ends_with("ss") {
        s = &s[..s.len() - 1];
    }
    if s.len() >= 4 && (s.ends_with('e') || s.ends_with('y')) {
        s = &s[..s.len() - 1];
    }
    (s.len() >= 3).then_some(s)
}

#[derive(Debug, Default)]
pub(crate) struct QueryClause {
    pub(crate) phrases: Vec<String>,
    pub(crate) terms: Vec<String>,
    pub(crate) neg_phrases: Vec<String>,
    pub(crate) neg_terms: Vec<String>,
}

impl QueryClause {
    fn is_empty(&self) -> bool {
        self.phrases.is_empty() && self.terms.is_empty() && self.neg_phrases.is_empty() && self.neg_terms.is_empty()
    }
}

/// Parse query into `OR`-separated clauses supporting `"quoted phrases"`, `-term`, and `-"quoted phrase"`.
pub(crate) fn parse_query_clauses(query: &str) -> Vec<QueryClause> {
    let mut clauses: Vec<QueryClause> = Vec::new();
    let mut current = QueryClause::default();
    let chars: Vec<char> = query.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        // Quoted phrase or negated quoted phrase (`-"..."`).
        let negated = chars[i] == '-' && i + 1 < chars.len() && !chars[i + 1].is_whitespace();
        if negated {
            i += 1;
        }
        if i < chars.len() && chars[i] == '"' {
            i += 1;
            let start = i;
            while i < chars.len() && chars[i] != '"' {
                i += 1;
            }
            let phrase: String = chars[start..i].iter().collect();
            if i < chars.len() && chars[i] == '"' {
                i += 1;
            }
            let norm = collapse_whitespace(&phrase).to_lowercase();
            if !norm.is_empty() {
                if negated {
                    current.neg_phrases.push(norm);
                } else {
                    current.phrases.push(norm);
                }
            }
            continue;
        }
        let start = i;
        while i < chars.len() && !chars[i].is_whitespace() {
            i += 1;
        }
        let raw: String = chars[start..i].iter().collect();
        if !negated && raw == "OR" {
            if !current.is_empty() {
                clauses.push(std::mem::take(&mut current));
            }
            continue;
        }
        let lower = raw.to_lowercase();
        if lower.is_empty() {
            continue;
        }
        if negated {
            current.neg_terms.push(lower);
        } else {
            current.terms.push(lower);
        }
    }
    if !current.is_empty() {
        clauses.push(current);
    }
    clauses
}

/// Score one parsed clause against lowercased text, returning `(score, matched_needles)` for snippet centering.
pub(crate) fn score_clause(clause: &QueryClause, lower: &str, role: &str) -> Option<(usize, Vec<String>)> {
    if clause.neg_phrases.iter().any(|p| lower.contains(p.as_str())) || clause.neg_terms.iter().any(|t| lower.contains(t.as_str())) {
        return None;
    }
    for phrase in &clause.phrases {
        if !lower.contains(phrase.as_str()) {
            return None;
        }
    }
    let mut matched_needles: Vec<String> = clause.phrases.clone();
    let mut score = clause.phrases.len() * 12;
    if !clause.terms.is_empty() {
        let mut doc_words: Option<Vec<&str>> = None;
        let mut matched = 0usize;
        for term in &clause.terms {
            if lower.contains(term.as_str()) {
                matched += 1;
                let hits = lower.matches(term.as_str()).count().min(4);
                score += hits * 3;
                matched_needles.push(term.clone());
            } else if let Some(q_stem) = ascii_stem(term) {
                let words = doc_words.get_or_insert_with(|| lower.split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() >= 4).collect());
                if let Some(&hit_word) = words.iter().find(|&&w| ascii_stem(w) == Some(q_stem)) {
                    matched += 1;
                    score += 2;
                    matched_needles.push(hit_word.to_string());
                }
            }
        }
        let required = if clause.terms.len() <= 2 { clause.terms.len() } else { clause.terms.len().div_ceil(2) };
        if matched < required {
            return None;
        }
        if matched == clause.terms.len() {
            score += 20;
            if clause.terms.len() > 1 {
                let joined = clause.terms.join(" ");
                if lower.contains(&joined) {
                    score += 10;
                }
            }
        }
    }
    let role_bonus = usize::from(role == "user" || role == "assistant");
    Some((score + role_bonus + 1, matched_needles))
}

pub(crate) fn match_snippet(raw: &str, needles: &[String], max_chars: usize) -> String {
    let flat = collapse_whitespace(raw);
    let chars: Vec<char> = flat.chars().collect();
    if chars.len() <= max_chars {
        return flat;
    }
    let lower = flat.to_lowercase();
    let first_byte = needles.iter().filter_map(|t| lower.find(t.as_str())).min().unwrap_or(0);
    let center_char = lower[..first_byte].chars().count();
    let half = max_chars / 2;
    let start = center_char.saturating_sub(half).min(chars.len().saturating_sub(max_chars));
    let end = (start + max_chars).min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(&chars[start..end]);
    if end < chars.len() {
        out.push('…');
    }
    out
}

pub(crate) fn matches_date_window(at: &str, since: Option<&str>, until: Option<&str>) -> bool {
    if let Some(s) = since
        && (at.is_empty() || at < s)
    {
        return false;
    }
    if let Some(u) = until {
        if at.is_empty() {
            return false;
        }
        let within = if u.len() == 10 { at.get(..10).is_some_and(|day| day <= u) } else { at <= u };
        if !within {
            return false;
        }
    }
    true
}

pub(crate) fn matches_role_filter(wanted: Option<&str>, role: &str, is_command: bool) -> bool {
    match wanted {
        None => true,
        Some("command") => is_command,
        Some(target) => !is_command && role == target,
    }
}

/// Search or filter one or more sessions (each tagged with an optional session ID) by flexible query
/// (`"phrases"`, `OR`, `-exclude`, inflection-aware term matching), lane, role, and/or ISO date bounds,
/// ranked by match strength then timestamp then offset.
#[allow(clippy::too_many_arguments)]
pub fn search_sessions<E: Borrow<LogEntry>>(
    sessions: &[(Option<&str>, &[E])],
    query: &str,
    lane: Option<&str>,
    role_filter: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
    offset: usize,
    limit: usize,
) -> TranscriptSearch {
    let clauses = parse_query_clauses(query);
    let has_filter = lane.is_some() || role_filter.is_some() || since.is_some() || until.is_some();
    struct PendingHit<'a> {
        session: Option<&'a str>,
        offset: usize,
        entry_id: String,
        at: &'a str,
        role: &'static str,
        lane: Option<String>,
        text: String,
        needles: Vec<String>,
        score: usize,
    }
    let mut total_messages = 0usize;
    let mut pending: Vec<PendingHit<'_>> = Vec::new();

    for &(session_id, entries) in sessions {
        let mut session_offset = 0usize;
        for (index, raw_entry) in entries.iter().enumerate() {
            let entry = raw_entry.borrow();
            let count = message_count(entry);
            let first = session_offset;
            session_offset += count;
            total_messages += count;
            if count == 0 || (clauses.is_empty() && !has_filter) {
                continue;
            }
            if let Some(wanted) = lane
                && entry.lane_id() != wanted
            {
                continue;
            }
            let at = entry.at().unwrap_or_default();
            if !matches_date_window(at, since, until) {
                continue;
            }
            // Skip building expensive searchable text (e.g. 200 KB tool outputs) when a single-role entry cannot match role_filter.
            let single_role_match = match entry {
                LogEntry::User { origin: Some(Origin::Inbox), .. } => matches_role_filter(role_filter, "inbox", false),
                LogEntry::User { .. } => matches_role_filter(role_filter, "user", false),
                LogEntry::Assistant { .. } => matches_role_filter(role_filter, "assistant", false),
                LogEntry::Command { .. } | LogEntry::Conversation { .. } => true,
            };
            if !single_role_match {
                continue;
            }
            let entry_lane = (!crate::lanes::is_primary(entry.lane_id())).then(|| entry.lane_id().to_string());
            for (rel, (entry_id, role, is_command, text)) in entry_searchable_messages(entry, &format!("e{index}")).into_iter().enumerate() {
                if !matches_role_filter(role_filter, role, is_command) {
                    continue;
                }
                let (score, needles) = if clauses.is_empty() {
                    (1, Vec::new())
                } else {
                    let lower = text.to_lowercase();
                    let Some(best) = clauses.iter().filter_map(|c| score_clause(c, &lower, role)).max_by_key(|(s, _)| *s) else {
                        continue;
                    };
                    best
                };
                pending.push(PendingHit {
                    session: session_id,
                    offset: first + rel,
                    entry_id,
                    at,
                    role,
                    lane: entry_lane.clone(),
                    text,
                    needles,
                    score,
                });
            }
        }
    }

    let total_matches = pending.len();
    pending.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| b.at.cmp(a.at)).then_with(|| b.offset.cmp(&a.offset)));
    let hits = pending
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|h| TranscriptHit {
            session: h.session.map(str::to_string),
            offset: h.offset,
            entry_id: h.entry_id,
            at: h.at.to_string(),
            role: h.role,
            lane: h.lane,
            snippet: match_snippet(&h.text, &h.needles, 180),
            score: h.score,
        })
        .collect();
    TranscriptSearch { matches: hits, total_matches, total_messages }
}

/// Group messages across one or more sessions into `(session, YYYY-MM-DD, lane)` timeline buckets
/// with exact offset ranges and first-prompt previews (`ghost show --index`).
pub fn index_sessions<E: Borrow<LogEntry>>(
    sessions: &[(Option<&str>, &[E])],
    lane: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
    offset: usize,
    limit: usize,
) -> TranscriptIndex {
    let mut total_messages = 0usize;
    let mut map: BTreeMap<(Option<String>, String, Option<String>), TranscriptBucket> = BTreeMap::new();

    for &(session_id, entries) in sessions {
        let mut session_offset = 0usize;
        for raw_entry in entries {
            let entry = raw_entry.borrow();
            let count = message_count(entry);
            let first = session_offset;
            session_offset += count;
            total_messages += count;
            if count == 0 {
                continue;
            }
            if let Some(wanted) = lane
                && entry.lane_id() != wanted
            {
                continue;
            }
            let at = entry.at().unwrap_or_default();
            if !matches_date_window(at, since, until) {
                continue;
            }
            let day = at.get(..10).filter(|d| d.len() == 10).unwrap_or("undated").to_string();
            let entry_lane = (!crate::lanes::is_primary(entry.lane_id())).then(|| entry.lane_id().to_string());
            let key = (session_id.map(str::to_string), day.clone(), entry_lane.clone());
            let candidate_preview = match entry {
                LogEntry::User { text, origin: None, .. } => prompt_title(text),
                LogEntry::Command { command, excluded: false, .. } => first_line(format!("!{command}").split('\n')),
                _ => None,
            };
            let last_offset = first + count - 1;
            map.entry(key)
                .and_modify(|b| {
                    b.messages += count;
                    b.last_offset = last_offset;
                    if !at.is_empty() {
                        if b.first_at.is_empty() {
                            b.first_at = at.to_string();
                        }
                        b.last_at = at.to_string();
                    }
                    if b.preview.is_empty()
                        && let Some(p) = &candidate_preview
                    {
                        b.preview = p.clone();
                    }
                })
                .or_insert_with(|| TranscriptBucket {
                    session: session_id.map(str::to_string),
                    date: day,
                    lane: entry_lane,
                    messages: count,
                    first_offset: first,
                    last_offset,
                    first_at: at.to_string(),
                    last_at: at.to_string(),
                    preview: candidate_preview.unwrap_or_default(),
                });
        }
    }

    let mut buckets: Vec<TranscriptBucket> = map.into_values().collect();
    let total_buckets = buckets.len();
    buckets.sort_by(|a, b| b.last_at.cmp(&a.last_at).then_with(|| b.date.cmp(&a.date)).then_with(|| b.last_offset.cmp(&a.last_offset)));
    let buckets = buckets.into_iter().skip(offset).take(limit).collect();
    TranscriptIndex { buckets, total_buckets, total_messages }
}

/// Search or filter a single conversation log by flexible query terms, lane, role, and/or ISO date bounds.
#[cfg(test)]
pub fn search_transcript(
    entries: &[LogEntry],
    query: &str,
    lane: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
    limit: usize,
) -> TranscriptSearch {
    search_sessions(&[(None, entries)], query, lane, None, since, until, 0, limit)
}

#[cfg(test)]
#[path = "conversation_log_tests.rs"]
mod tests;
