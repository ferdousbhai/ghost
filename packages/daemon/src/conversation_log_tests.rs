use super::*;

/// A scratch conversation directory.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("ghost-log-{}", crate::random::uuid()));
        std::fs::create_dir_all(&root).unwrap();
        Self(root)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const AT: &str = "2026-10-15T00:00:00Z";

fn user_at(at: &str, text: &str) -> LogEntry {
    LogEntry::User { at: at.to_string(), text: text.to_string(), origin: None, lane: None }
}

fn user(text: &str) -> LogEntry {
    user_at(AT, text)
}

fn answer(at: &str, text: &str) -> LogEntry {
    LogEntry::Assistant { at: at.to_string(), content: vec![AssistantPart::text(text)], error: None, lane: None }
}

fn command(at: &str, command: &str, output: &str, exit_code: Option<i32>, excluded: bool) -> LogEntry {
    LogEntry::Command { at: at.to_string(), command: command.to_string(), output: output.to_string(), exit_code, excluded }
}

fn whole(entries: &[LogEntry]) -> TranscriptPage {
    transcript_page(entries, 0, usize::MAX)
}

fn texts(page: &TranscriptPage) -> Vec<Value> {
    page.messages.iter().map(TranscriptMessage::to_json).collect()
}

// ── The file format ─────────────────────────────────────────────────────

#[test]
fn writes_each_entry_with_these_keys_in_this_order_and_reads_it_back() {
    let at = "2026-11-25T08:21:20.123Z";
    let written = [
        (new_conversation_entry(1_795_594_880_123), r#"{"type":"conversation","createdAt":"2026-11-25T08:21:20.123Z"}"#),
        (user_at(at, "hé \"you\"\n🐈"), r#"{"type":"user","at":"2026-11-25T08:21:20.123Z","text":"hé \"you\"\n🐈"}"#),
        (
            LogEntry::User { at: at.into(), text: "next".into(), origin: Some(Origin::FollowUp), lane: None },
            r#"{"type":"user","at":"2026-11-25T08:21:20.123Z","text":"next","origin":"follow_up"}"#,
        ),
        (
            LogEntry::Assistant {
                at: at.into(),
                content: vec![
                    AssistantPart::Thinking { text: "List it first.".into() },
                    AssistantPart::text("hi"),
                    AssistantPart::ToolCall {
                        id: "c1".into(),
                        name: "bash".into(),
                        arguments: json!({ "command": "ls", "timeout": 5 }),
                        failed: false,
                        output: Some("a.txt\nb.txt\n".into()),
                    },
                    AssistantPart::ToolCall { id: "c2".into(), name: "read".into(), arguments: json!({}), failed: true, output: None },
                ],
                error: None,
                lane: None,
            },
            r#"{"type":"assistant","at":"2026-11-25T08:21:20.123Z","content":[{"type":"thinking","text":"List it first."},{"type":"text","text":"hi"},{"type":"toolCall","id":"c1","name":"bash","arguments":{"command":"ls","timeout":5},"output":"a.txt\nb.txt\n"},{"type":"toolCall","id":"c2","name":"read","arguments":{},"failed":true}]}"#,
        ),
        (
            LogEntry::Assistant { at: at.into(), content: Vec::new(), error: Some("The model stopped.".into()), lane: None },
            r#"{"type":"assistant","at":"2026-11-25T08:21:20.123Z","content":[],"error":"The model stopped."}"#,
        ),
        (
            LogEntry::User { at: at.into(), text: "flight?".into(), origin: None, lane: Some("l2".into()) },
            r#"{"type":"user","at":"2026-11-25T08:21:20.123Z","text":"flight?","lane":"l2"}"#,
        ),
        (
            LogEntry::Assistant { at: at.into(), content: vec![AssistantPart::text("NH848")], error: None, lane: Some("l2".into()) },
            r#"{"type":"assistant","at":"2026-11-25T08:21:20.123Z","content":[{"type":"text","text":"NH848"}],"lane":"l2"}"#,
        ),
        (
            command(at, "pwd", "/tmp\n", Some(0), false),
            r#"{"type":"command","at":"2026-11-25T08:21:20.123Z","command":"pwd","output":"/tmp\n","exitCode":0,"excluded":false}"#,
        ),
        (
            command(at, "sleep 9", "", None, true),
            r#"{"type":"command","at":"2026-11-25T08:21:20.123Z","command":"sleep 9","output":"","exitCode":null,"excluded":true}"#,
        ),
    ];
    let root = Scratch::new();
    for (entry, line) in &written {
        assert_eq!(entry.to_json().to_string(), *line);
        // Each line reads back as the same entry.
        assert_eq!(parse_entry(line.as_bytes()).as_ref(), Some(entry), "{line}");
    }
    let entries: Vec<LogEntry> = written.iter().map(|(entry, _)| entry.clone()).collect();
    // The directory is made with the first entry.
    let dir = root.0.join("conversation");
    append_log(&dir, &entries).unwrap();
    append_log(&dir, &[]).unwrap();
    let expected: String = written.iter().map(|(_, line)| format!("{line}\n")).collect();
    assert_eq!(std::fs::read_to_string(log_path(&dir)).unwrap(), expected);
    assert_eq!(read_log(&dir).unwrap(), Some(entries));
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(log_path(&dir)).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(log_path(&dir), root.0.join("conversation/.conversation.jsonl"));
}

#[test]
fn drops_a_part_it_does_not_write() {
    let line = r#"{"type":"assistant","at":"now","content":[{"type":"image","url":"x"},{"type":"toolCall","id":"1","name":"read"},{"type":"text","text":"ok"}]}"#;
    let LogEntry::Assistant { content, .. } = parse_entry(line.as_bytes()).unwrap() else { panic!("an assistant entry") };
    assert_eq!(content, vec![AssistantPart::text("ok")]);
}

#[test]
fn stores_a_long_text_cut_to_the_limit_and_marks_it_truncated() {
    let root = Scratch::new();
    let exact = "x".repeat(MAX_LOG_TEXT - 1);
    let long = "x".repeat(MAX_LOG_TEXT + 5);
    // The cut is in characters: the cat is the last one kept.
    let split = format!("{}🐈tail", "x".repeat(MAX_LOG_TEXT - 1));
    append_log(
        &root.0,
        &[
            user(&exact),
            user(&long),
            user(&split),
            command(AT, "yes", &long, Some(0), false),
            answer(AT, &long),
            LogEntry::Assistant {
                at: AT.into(),
                content: vec![AssistantPart::ToolCall {
                    id: "1".into(),
                    name: "bash".into(),
                    arguments: json!({ "command": long }),
                    failed: false,
                    output: None,
                }],
                error: None,
                lane: None,
            },
        ],
    )
    .unwrap();
    let entries = read_log(&root.0).unwrap().unwrap();
    let text = |index: usize| match &entries[index] {
        LogEntry::User { text, .. } | LogEntry::Command { output: text, .. } => text.clone(),
        LogEntry::Assistant { content, .. } => match &content[0] {
            AssistantPart::Text { text } => text.clone(),
            other => other.to_json()["arguments"]["command"].as_str().unwrap().to_string(),
        },
        other => panic!("{other:?}"),
    };
    assert_eq!(text(0), exact);
    assert_eq!(text(1), "x".repeat(MAX_LOG_TEXT));
    assert_eq!(text(2), format!("{}🐈", "x".repeat(MAX_LOG_TEXT - 1)));
    assert_eq!(text::len(&text(2)), MAX_LOG_TEXT);
    assert_eq!(text(3), "x".repeat(MAX_LOG_TEXT));
    assert_eq!(text(4), "x".repeat(MAX_LOG_TEXT));
    // A tool's arguments are the model's own and are stored whole.
    assert_eq!(text(5), long);
    let truncated: Vec<bool> = entries.iter().take(3).map(|entry| entry_messages(entry, "e", 0, 1)[0].content_truncated).collect();
    assert_eq!(truncated, [false, true, true]);
    assert_eq!(entry_messages(&entries[1], "e1", 0, 1)[0].to_json()["contentTruncated"], json!(true));
    // Truncated command output and assistant text/tool output also surface `contentTruncated: true`.
    assert_eq!(entry_messages(&entries[3], "e3", 0, 2)[1].to_json()["contentTruncated"], json!(true));
    assert_eq!(entry_messages(&entries[4], "e4", 0, 1)[0].to_json()["contentTruncated"], json!(true));
    assert_eq!(
        entry_messages(&entries[0], "e0", 0, 1)[0].to_json().to_string(),
        format!(r#"{{"role":"user","content":[{{"type":"text","text":"{exact}"}}],"entryId":"e0"}}"#)
    );
}

#[test]
fn an_assistant_error_and_user_origins_reach_the_transcript() {
    let failed =
        LogEntry::Assistant { at: AT.into(), content: vec![AssistantPart::text("partial")], error: Some("The model stopped.".into()), lane: None };
    assert_eq!(
        entry_messages(&failed, "e3", 0, 1)[0].to_json().to_string(),
        r#"{"role":"assistant","content":[{"type":"text","text":"partial"}],"entryId":"e3","errorMessage":"The model stopped."}"#
    );
    let follow_up = LogEntry::User { at: AT.into(), text: "later".into(), origin: Some(Origin::FollowUp), lane: None };
    assert_eq!(entry_messages(&follow_up, "e5", 0, 1)[0].role, Role::User);
    let aside = LogEntry::User { at: AT.into(), text: "flight?".into(), origin: None, lane: Some("l2".into()) };
    assert_eq!(entry_messages(&aside, "e6", 0, 1)[0].to_json()["lane"], json!("l2"));
}

// ── The preview ─────────────────────────────────────────────────────────

#[test]
fn the_preview_skips_attachment_lines_and_names_a_message_of_photos_alone() {
    let at = "2026-10-05T00:00:00.000Z";
    assert_eq!(log_state(&[user_at(at, "![image](attachments/a-0123abcd.png)\nlook at this")]).preview.as_deref(), Some("look at this"));
    assert_eq!(log_state(&[user_at(at, "![a photo](attachments/a.png)\r\n\r\n  then this  \r\n")]).preview.as_deref(), Some("then this"));
    // Only a whole line of exactly that shape is an attachment.
    for said in ["see ![image](attachments/a.png)", "![image](elsewhere/a.png)", "![image](attachments/a b.png)", "![image](attachments/)"] {
        assert_eq!(log_state(&[user_at(at, said)]).preview.as_deref(), Some(said));
    }
    let photo = log_state(&[user_at(at, "![image](attachments/a-0123abcd.png)")]);
    assert_eq!(photo.preview.as_deref(), Some("Photo"));
    // A long first line is cut to 120, without trailing white space.
    let long = format!("{} tail that is cut", "word ".repeat(24));
    assert_eq!(log_state(&[user_at(at, &long)]).preview, Some("word ".repeat(24).trim_end().to_string()));
    // A `!command` that opens the conversation previews it; an excluded one does not.
    let ran = [command(at, "secret", "", Some(0), true), command(at, "ls -la", "", Some(0), false), user_at(at, "now list the big files")];
    assert_eq!(log_state(&ran[..1]).preview, None);
    let state = log_state(&ran);
    assert_eq!((state.preview.as_deref(), state.message_count), (Some("!ls -la"), 3));
}

#[test]
fn the_preview_ignores_messages_the_owner_did_not_type() {
    let at = "2026-10-05T00:00:00.000Z";
    let state = log_state(&[LogEntry::User { at: at.into(), text: "Scheduled check now".into(), origin: Some(Origin::FollowUp), lane: None }]);
    assert_eq!((state.preview, state.message_count, state.active_at.as_deref()), (None, 1, Some(at)));
}

// ── Transcript pages ────────────────────────────────────────────────────

#[test]
fn pages_preserve_message_ids_split_command_pairs_totals_and_out_of_range_pages() {
    let ran = command("now", "pwd", "```\n/tmp", Some(1), false);
    let entries =
        [new_conversation_entry(0), user_at("now", "hello"), ran.clone(), command("now", "pwd", "```\n/tmp", Some(1), true), answer("now", "answer")];
    let all = whole(&entries);
    assert_eq!(all.total, 4);
    assert_eq!(all.messages.iter().map(|message| message.entry_id.as_str()).collect::<Vec<_>>(), ["e1", "e2", "e2o", "e4"]);
    assert_eq!(
        texts(&all),
        [
            json!({ "role": "user", "content": [{ "type": "text", "text": "hello" }], "entryId": "e1" }),
            json!({ "role": "user", "content": [{ "type": "text", "text": "!pwd" }], "entryId": "e2" }),
            json!({ "role": "assistant", "content": [{ "type": "text", "text": "````\n```\n/tmp\n````\n\n(exit 1)" }], "entryId": "e2o" }),
            json!({ "role": "assistant", "content": [{ "type": "text", "text": "answer" }], "entryId": "e4" }),
        ]
    );
    for offset in 0..8 {
        for limit in 1..8 {
            let expected: Vec<TranscriptMessage> = all.messages.iter().skip(offset).take(limit).cloned().collect();
            assert_eq!(transcript_page(&entries, offset, limit), TranscriptPage { messages: expected, total: 4 });
        }
    }
    // Only the half of a command pair that is on the page is rendered.
    assert_eq!(transcript_page(std::slice::from_ref(&ran), 0, 1).messages.iter().map(|m| m.entry_id.as_str()).collect::<Vec<_>>(), ["e0"]);
    assert_eq!(transcript_page(std::slice::from_ref(&ran), 1, 1).messages.iter().map(|m| m.entry_id.as_str()).collect::<Vec<_>>(), ["e0o"]);
    assert_eq!(transcript_page(&[ran], 2, 1), TranscriptPage { messages: Vec::new(), total: 2 });
}

#[test]
fn a_commands_output_is_fenced_past_its_own_backticks_and_says_how_it_ended() {
    assert_eq!(command_text("ok\n\n", Some(0)), "```\nok\n```");
    assert_eq!(command_text("a ```` b ` c", Some(2)), "`````\na ```` b ` c\n`````\n\n(exit 2)");
    assert_eq!(command_text("", None), "```\n\n```\n\n(exit signal)");
}

// ── Reads from the file ─────────────────────────────────────────────────

#[test]
fn skips_malformed_blank_and_torn_lines_and_reads_a_last_line_once_it_is_whole() {
    let root = Scratch::new();
    let path = log_path(&root.0);
    let append = |text: &str| std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(text.as_bytes()).unwrap();
    let entry = user_at("now", &"🐈".repeat(40_000));
    std::fs::write(&path, format!("\n{}\nmalformed\nnull\n{{}}\n{{\"type\":", entry.to_json())).unwrap();
    assert_eq!(read_log(&root.0).unwrap(), Some(vec![entry.clone()]));
    // The torn line is an entry once the rest of it lands, with or without its newline.
    append(r#""user","at":"now","text":"recovered"}"#);
    let recovered = user_at("now", "recovered");
    assert_eq!(read_log(&root.0).unwrap(), Some(vec![entry.clone(), recovered.clone()]));
    append("\n");
    append_log(&root.0, &[user("last")]).unwrap();
    assert_eq!(read_log(&root.0).unwrap(), Some(vec![entry, recovered, user("last")]));
    assert_eq!(read_log(&root.0.join("missing")).unwrap(), None);
}

/// A line ends at a line feed and nowhere else: U+2028 and U+2029 are written
/// unescaped inside a text, and the entry holding one reads back whole.
#[test]
fn a_text_holding_a_unicode_line_separator_is_one_entry() {
    let root = Scratch::new();
    let entries = [user("first\u{2028}second"), answer(AT, "one\u{2029}two\r"), user("third")];
    append_log(&root.0, &entries).unwrap();
    assert!(std::fs::read_to_string(log_path(&root.0)).unwrap().contains("first\u{2028}second"));
    assert_eq!(read_log(&root.0).unwrap().as_deref(), Some(&entries[..]));
}

#[test]
fn append_log_normalizes_empty_assistant_error_to_none_on_disk() {
    let root = Scratch::new();
    let entry = LogEntry::Assistant { at: AT.into(), content: vec![AssistantPart::text("ok")], error: Some(String::new()), lane: None };
    append_log(&root.0, &[entry]).unwrap();
    let raw = std::fs::read_to_string(log_path(&root.0)).unwrap();
    assert!(!raw.contains("\"error\""), "{raw}");
    assert_eq!(read_log(&root.0).unwrap(), Some(vec![answer(AT, "ok")]));
}

#[test]
fn skips_records_it_does_not_write() {
    let root = Scratch::new();
    let owner = user_at("2026-10-15T00:00:00Z", "hello");
    // A kind of record this version does not write, and a message from an origin it does not know.
    let others = [
        json!({ "type": "future", "at": "2026-10-30T00:00:00Z", "text": "later" }),
        json!({ "type": "user", "at": "2026-10-30T00:00:00Z", "text": "someone else's", "origin": "elsewhere" }),
    ];
    let body: String = std::iter::once(owner.to_json()).chain(others).map(|line| format!("{line}\n")).collect();
    std::fs::write(log_path(&root.0), body).unwrap();
    let read = read_log(&root.0).unwrap().unwrap();
    assert_eq!(read, [owner]);
    let state = log_state(&read);
    assert_eq!((state.active_at.as_deref(), state.message_count), (Some("2026-10-15T00:00:00Z"), 1));
}

#[test]
fn search_transcript_matches_across_roles_tools_lanes_and_aligns_with_page_offsets() {
    let entries = [
        new_conversation_entry(0),
        user_at("2026-12-10T08:00:00Z", "Still using Blue Bottle when out early."),
        command("2026-12-10T08:05:00Z", "echo invoice-77", "invoice-77 paid", Some(0), false),
        LogEntry::Assistant {
            at: "2026-12-11T09:15:00Z".into(),
            content: vec![
                AssistantPart::ToolCall {
                    id: "c1".into(),
                    name: "bash".into(),
                    arguments: json!({ "command": "grep blue bottle notes" }),
                    failed: false,
                    output: Some("matched 🧬 blue bottle cafe".into()),
                },
                AssistantPart::text("Checked the cafe note."),
            ],
            error: None,
            lane: Some("l2".into()),
        },
        LogEntry::User { at: "2026-12-12T10:00:00Z".into(), text: "blue bottle order".into(), origin: None, lane: Some("l2".into()) },
    ];

    let found = search_transcript(&entries, "blue bottle", None, None, None, 10);
    assert_eq!(found.total_messages, 5);
    assert_eq!(found.total_matches, 3);
    // Exact offsets align 1:1 with `transcript_page()` so callers can jump straight to context.
    for hit in &found.matches {
        let page = transcript_page(&entries, hit.offset, 1);
        assert_eq!(page.messages.len(), 1);
        assert_eq!(page.messages[0].entry_id, hit.entry_id);
    }

    // Lane filter scopes results to l2 only.
    let l2 = search_transcript(&entries, "blue bottle", Some("l2"), None, None, 10);
    assert_eq!(l2.total_matches, 2);
    assert!(l2.matches.iter().all(|h| h.lane.as_deref() == Some("l2")));

    // Date-window filter works both with a query and as a pure temporal listing.
    let dec11 = search_transcript(&entries, "", None, Some("2026-12-11"), Some("2026-12-11"), 10);
    assert_eq!(dec11.total_matches, 1);
    assert_eq!(dec11.matches[0].entry_id, "e3");

    // Command output half lands at offset 2 (entry_id e2o).
    let cmd = search_transcript(&entries, "invoice-77 paid", None, None, None, 10);
    assert_eq!(cmd.total_matches, 1);
    assert_eq!((cmd.matches[0].offset, cmd.matches[0].entry_id.as_str()), (2, "e2o"));
}

#[test]
fn archive_log_file_saves_unique_sessions_lists_newest_first_searches_across_and_deletes() {
    let root = Scratch::new();
    let conv = root.0.join("conversation");
    let archive = root.0.join("archive");

    // Empty conversation produces no archive file.
    assert_eq!(archive_log_file(&conv, &archive, 0).unwrap(), None);

    let s1 = [new_conversation_entry(1_765_000_000_000), user_at("2026-12-06T05:00:00Z", "First session blue bottle")];
    append_log(&conv, &s1).unwrap();
    let id1 = archive_log_file(&conv, &archive, 1_765_000_000_000).unwrap().expect("archived s1");
    assert!(is_valid_session_id(&id1));
    // Archiving the exact same second produces a distinct suffixed ID without overwriting.
    let id2 = archive_log_file(&conv, &archive, 1_765_000_000_000).unwrap().expect("archived s2");
    assert_ne!(id1, id2);
    assert_eq!(list_archived_sessions(&archive).unwrap().len(), 2);

    let live = [new_conversation_entry(1_765_500_000_000), user_at("2026-12-12T10:00:00Z", "Live session blue bottle")];
    let arch_entries = read_log_file(&archive_session_path(&archive, &id1)).unwrap().unwrap();
    let cross = search_sessions(&[(Some("current"), &live), (Some(&id1), &arch_entries)], "blue bottle", None, None, None, None, 0, 10);
    assert_eq!(cross.total_matches, 2);
    assert_eq!(cross.matches[0].session.as_deref(), Some("current"));
    assert_eq!(cross.matches[1].session.as_deref(), Some(id1.as_str()));

    assert!(delete_archived_session(&archive, &id1).unwrap());
    assert!(!delete_archived_session(&archive, &id1).unwrap());
    assert_eq!(delete_all_archived_sessions(&archive).unwrap(), 1);
    assert!(list_archived_sessions(&archive).unwrap().is_empty());
}

#[test]
fn search_supports_phrases_or_exclude_stemming_partial_coverage_roles_and_timeline_index() {
    let entries = [
        new_conversation_entry(0),
        user_at("2026-03-03T10:00:00Z", "Finally moved into the Lisbon flat."),
        LogEntry::Assistant {
            at: "2026-03-03T10:01:00Z".into(),
            content: vec![AssistantPart::text("Noted your Lisbon apartment move in Notes.")],
            error: None,
            lane: None,
        },
        user_at("2026-03-09T09:00:00Z", "Draft invoice for client Acme."),
        command("2026-03-09T09:05:00Z", "cat invoices.csv", "INV-99 final invoice paid", Some(0), false),
        LogEntry::User {
            at: "2026-03-10T14:00:00Z".into(),
            text: "Blue sky over a glass bottle.".into(),
            origin: Some(Origin::Inbox),
            lane: Some("l2".into()),
        },
    ];

    // 3-term query with inflection (`move` -> `moved`) matches both the exact 3/3 hit (ranked first)
    // and the 2/3 partial-coverage hit ("finally moved into the Lisbon flat").
    let lisbon = search_sessions(&[(None, &entries)], "Lisbon apartment move", None, None, None, None, 0, 10);
    assert_eq!(lisbon.total_matches, 2);
    assert_eq!(lisbon.matches[0].entry_id, "e2");
    assert_eq!(lisbon.matches[1].entry_id, "e1");

    // Quoted phrase requires contiguous match; `OR` disjunction matches either clause; `-exclude` drops drafts.
    let phrase = search_sessions(&[(None, &entries)], "\"blue bottle\"", None, None, None, None, 0, 10);
    assert_eq!(phrase.total_matches, 0);
    let or_hits = search_sessions(&[(None, &entries)], "flat OR \"INV-99\"", None, None, None, None, 0, 10);
    assert_eq!(or_hits.total_matches, 2);
    let no_draft = search_sessions(&[(None, &entries)], "invoice -draft", None, None, None, None, 0, 10);
    assert_eq!(no_draft.total_matches, 2);
    assert!(no_draft.matches.iter().all(|h| h.entry_id != "e3"));

    // `--role` separates `command`, `inbox`, `user`, and `assistant` cleanly.
    let cmd_only = search_sessions(&[(None, &entries)], "invoice", None, Some("command"), None, None, 0, 10);
    assert_eq!(cmd_only.total_matches, 2);
    assert!(cmd_only.matches.iter().all(|h| h.entry_id == "e4" || h.entry_id == "e4o"));
    let inbox_only = search_sessions(&[(None, &entries)], "", None, Some("inbox"), None, None, 0, 10);
    assert_eq!(inbox_only.total_matches, 1);
    assert_eq!(inbox_only.matches[0].role, "inbox");

    // `index_sessions` groups messages into newest-first `(session, date, lane)` buckets with exact offset spans.
    let idx = index_sessions(&[(Some("current"), &entries)], None, None, None, 0, 10);
    assert_eq!(idx.total_messages, 6);
    assert_eq!(idx.total_buckets, 3);
    assert_eq!(
        (idx.buckets[0].date.as_str(), idx.buckets[0].lane.as_deref(), idx.buckets[0].first_offset, idx.buckets[0].last_offset),
        ("2026-03-10", Some("l2"), 5, 5)
    );
    assert_eq!(
        (idx.buckets[1].date.as_str(), idx.buckets[1].first_offset, idx.buckets[1].last_offset, idx.buckets[1].messages),
        ("2026-03-09", 2, 4, 3)
    );
    assert_eq!(
        (idx.buckets[2].date.as_str(), idx.buckets[2].first_offset, idx.buckets[2].last_offset, idx.buckets[2].preview.as_str()),
        ("2026-03-03", 0, 1, "Finally moved into the Lisbon flat.")
    );
}

#[test]
fn notice_parts_round_trip_are_searchable_and_lane_preview_prefers_latest_text_output() {
    let entry = LogEntry::Assistant {
        at: AT.into(),
        content: vec![
            AssistantPart::text("Kicked off the build in the background."),
            AssistantPart::Notice { text: "Cargo build failed".into(), detail: Some("error[E0308] in server.rs".into()), failed: true },
            AssistantPart::text("Build failed with 1 type error in server.rs."),
        ],
        error: None,
        lane: Some("l2".into()),
    };
    let line = entry.to_json().to_string();
    assert_eq!(parse_entry(line.as_bytes()), Some(entry.clone()));

    let state = log_state(&[user("Build it"), entry.clone()]);
    assert_eq!(state.lanes["l2"].preview, "Build failed with 1 type error in server.rs.");

    let hits = search_sessions(&[(None, &[entry])], "E0308", None, None, None, None, 0, 10);
    assert_eq!(hits.total_matches, 1);

    // Search and index pagination honor `offset` and `limit` while preserving total counts.
    let many = [
        new_conversation_entry(0),
        user_at("2026-03-01T10:00:00Z", "alpha match 1"),
        user_at("2026-03-02T10:00:00Z", "alpha match 2"),
        user_at("2026-03-03T10:00:00Z", "alpha match 3"),
    ];
    let page2 = search_sessions(&[(None, &many)], "alpha", None, None, None, None, 1, 1);
    assert_eq!(page2.total_matches, 3);
    assert_eq!(page2.matches.len(), 1);
    assert_eq!(page2.matches[0].entry_id, "e2");

    let idx2 = index_sessions(&[(None, &many)], None, None, None, 1, 1);
    assert_eq!(idx2.total_buckets, 3);
    assert_eq!(idx2.buckets.len(), 1);
    assert_eq!(idx2.buckets[0].date, "2026-03-02");
}

#[test]
fn direct_deserializer_handles_all_variants_and_lenient_edge_cases() {
    let dir = Scratch::new();
    let lines = [
        // Conversation header with extra unknown field
        json!({"type":"conversation","v":1,"createdAt":AT,"extra":123}).to_string(),
        // User with primary lane normalized to None and extra unknown nested field ignored
        json!({"type":"user","at":AT,"text":"Hello","origin":"follow_up","lane":"main","extra":{"nested":true}}).to_string(),
        // User with unknown origin is rejected (matches legacy from_json)
        json!({"type":"user","at":AT,"text":"Skip me","origin":"unknown"}).to_string(),
        // Command with wrong excluded type defaults to false
        json!({"type":"command","at":AT,"command":"ls","output":"ok","excluded":"nope"}).to_string(),
        // Assistant with Change, Thinking, ToolCall, Notice, Sources, missing-args ToolCall skipped, unknown part skipped
        json!({
            "type":"assistant",
            "at":AT,
            "lane":"l3",
            "content":[
                {"type":"thinking","text":"pondering"},
                {"type":"text","text":"Changed note","change":{"path":"Notes/A.md","added":2,"removed":1}},
                {"type":"toolCall","id":"c1","name":"bash","arguments":{"command":"ls"},"output":"done","failed":false},
                {"type":"toolCall","id":"c2","name":"bash"},
                {"type":"notice","text":"heads up","detail":"details","failed":true},
                {"type":"sources","cited":[{"app":"hey","id":"m1","read":true,"title":"Flight","from":"airline","at":1700000000000_i64,"text":"board 9am","extra":1}],"also":[{"app":"notes","id":"n1","title":"Trip"}]},
                {"type":"futurePart","payload":[1,2,3]}
            ]
        })
        .to_string(),
        // Malformed JSON is skipped cleanly without dropping neighbors
        "{not valid json".to_string(),
        // Known assistant entry with non-array content keeps its index slot with empty content
        json!({"type":"assistant","at":AT,"content":"not-an-array"}).to_string(),
    ];
    std::fs::write(log_path(&dir.0), format!("{}\n", lines.join("\n"))).unwrap();

    let arcs = read_log_arcs(&dir.0).unwrap().unwrap();
    assert_eq!(arcs.len(), 5);
    assert!(matches!(arcs[0].as_ref(), LogEntry::Conversation { created_at } if created_at == AT));
    assert!(matches!(arcs[1].as_ref(), LogEntry::User { text, origin: Some(Origin::FollowUp), lane: None, .. } if text == "Hello"));
    assert!(matches!(arcs[2].as_ref(), LogEntry::Command { command, output, excluded: false, .. } if command == "ls" && output == "ok"));
    let LogEntry::Assistant { content, lane, .. } = arcs[3].as_ref() else { panic!("expected assistant") };
    assert_eq!(lane.as_deref(), Some("l3"));
    assert_eq!(content.len(), 5);
    assert!(matches!(&content[0], AssistantPart::Thinking { text } if text == "pondering"));
    assert!(matches!(&content[1], AssistantPart::Change { path, added: 2, removed: 1, .. } if path == "Notes/A.md"));
    assert!(
        matches!(&content[2], AssistantPart::ToolCall { id, name, arguments, output: Some(out), failed: false } if id == "c1" && name == "bash" && *arguments == json!({"command":"ls"}) && out == "done")
    );
    assert!(matches!(&content[3], AssistantPart::Notice { text, detail: Some(d), failed: true } if text == "heads up" && d == "details"));
    let AssistantPart::Sources { cited, also } = &content[4] else { panic!("expected sources") };
    assert_eq!(cited.len(), 1);
    assert_eq!(cited[0].app, "hey");
    assert!(cited[0].read);
    assert_eq!(cited[0].at, Some(1_700_000_000_000));
    assert_eq!(also.len(), 1);
    assert_eq!(also[0].id, "n1");
    assert!(matches!(arcs[4].as_ref(), LogEntry::Assistant { content, .. } if content.is_empty()));
}

#[test]
fn aborted_turn_variants_do_not_mark_lane_failed() {
    let mut state = LogState::default();
    for msg in ["Turn aborted.", "Command aborted.", "Turn aborted (ghostd stopped).", "Turn aborted while waiting for your answer (ghostd stopped)."]
    {
        state.observe(&LogEntry::Assistant { at: AT.to_string(), content: Vec::new(), error: Some(msg.to_string()), lane: None });
        assert!(!state.lanes["main"].failed, "{msg} should not mark lane failed");
    }
    state.observe(&LogEntry::Assistant {
        at: AT.to_string(),
        content: Vec::new(),
        error: Some("API Error: upstream timeout".to_string()),
        lane: None,
    });
    assert!(state.lanes["main"].failed);
}
