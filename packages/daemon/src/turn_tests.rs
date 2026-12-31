use super::*;
use serde_json::json;

#[test]
fn call_shown_formats_all_fifteen_default_agy_tools() {
    assert_eq!(call_shown("bash", &json!({ "command": "ls -la", "description": "List files" })), "List files");
    assert_eq!(call_shown("bash", &json!({ "command": "echo hi\necho bye" })), "$ echo hi");
    assert_eq!(call_shown("run_command", &json!({ "CommandLine": "git status", "toolSummary": "Git status" })), "Git status");
    assert_eq!(call_shown("manage_task", &json!({ "Action": "list" })), "Listing background tasks");
    assert_eq!(call_shown("manage_task", &json!({ "Action": "kill", "TaskId": "t4" })), "Stopping task t4");
    assert_eq!(
        call_shown("read_file", &json!({ "Path": "/home/x/Documents/Notes/Ferry trip.md", "StartLine": 1, "EndLine": 40 })),
        "Reading Ferry trip.md:1-40"
    );
    assert_eq!(call_shown("write_file", &json!({ "Path": "/home/x/Documents/Notes/Plan.md", "Append": true })), "Appending to Plan.md");
    assert_eq!(call_shown("edit_file", &json!({ "Path": "/repo/src/bar.rs", "Edits": [{}, {}] })), "Editing bar.rs (2 edits)");
    assert_eq!(call_shown("search_web", &json!({ "query": "ferry schedule", "domain": "gov.uk" })), "Searching web: ferry schedule (gov.uk)");
    assert_eq!(call_shown("ask_question", &json!({ "questions": [{ "question": "Which?" }] })), "Asking you");
    assert_eq!(
        call_shown(
            "update_steps",
            &json!({ "steps": [
                { "title": "Inspect schema", "status": "done" },
                { "title": "Wire bar UI", "status": "in_progress" },
                { "title": "Run canary", "status": "pending" },
            ] })
        ),
        "Steps (1/3): Wire bar UI"
    );
    assert_eq!(call_shown("define_subagent", &json!({ "Name": "reviewer" })), "Defining subagent: reviewer");
    assert_eq!(call_shown("invoke_subagent", &json!({ "TypeName": "research", "Role": "Codebase Researcher" })), "Subagent: Codebase Researcher");
    assert_eq!(call_shown("manage_subagents", &json!({ "Action": "kill_all" })), "Stopping all subagents");
    assert_eq!(call_shown("send_message", &json!({ "Recipient": "agent-2" })), "Messaging agent-2");
    assert_eq!(call_shown("schedule", &json!({ "CronExpression": "*/5 * * * *", "Prompt": "Check CI" })), "Scheduling (*/5 * * * *): Check CI");
    assert_eq!(call_shown("schedule", &json!({ "DurationSeconds": 30, "Prompt": "Wake up" })), "Scheduling (30s): Wake up");
    assert_eq!(call_shown("run_workflow", &json!({ "Description": "Fan-out file audit" })), "Workflow: Fan-out file audit");
    assert_eq!(call_shown("swarm", &json!({ "action": "add", "name": "worker-1" })), "Swarm: add worker-1");
    assert_eq!(call_shown("Grep", &json!({ "pattern": "TODO" })), "Searching: TODO");
    assert_eq!(call_shown("Glob", &json!({ "pattern": "**/*.rs" })), "Finding files: **/*.rs");
    assert_eq!(call_shown("WebFetch", &json!({ "url": "https://example.com" })), "Fetching https://example.com");
    assert_eq!(call_shown("Skill", &json!({ "skill": "cloudmail" })), "Using skill: cloudmail");
    assert_eq!(call_shown("LSP", &json!({ "operation": "goToDefinition", "filePath": "/repo/main.rs" })), "Code lookup (goToDefinition): main.rs");
    assert_eq!(call_shown("ToolSearch", &json!({ "query": "calendar" })), "Loading tool: calendar");
    assert_eq!(call_shown("EnterPlanMode", &json!({})), "Entering plan mode");
    assert_eq!(call_shown("ExitPlanMode", &json!({})), "Reviewing plan");
    assert_eq!(call_shown("image_generation", &json!({ "prompt": "lighthouse at dusk" })), "Generating image: lighthouse at dusk");
    assert_eq!(call_shown("sleep", &json!({ "duration_ms": 30000 })), "Waiting 30s");
    assert_eq!(call_shown("review_mode", &json!({ "review": "uncommitted changes" })), "Reviewing: uncommitted changes");
    assert_eq!(call_shown("schedule", &json!({ "action": "list" })), "Listing schedules");
    assert_eq!(call_shown("manage_subagents", &json!({ "action": "wait" })), "Waiting on subagent");
    assert_eq!(call_shown("github:list_prs", &json!({})), "github: list_prs");
    assert_eq!(call_shown("custom_mcp_tool", &json!({})), "custom_mcp_tool");
}

#[test]
fn owner_question_builds_from_codex_async_questions_and_plan_approval() {
    let async_q = OwnerQuestion::from_codex_async_questions(
        "call-1".into(),
        &[json!({ "title": "Tea or coffee?", "options": ["Tea", "Coffee"] })],
        "2026-12-12T00:00:00Z".into(),
    )
    .unwrap();
    assert_eq!(async_q.text, "Tea or coffee?");
    assert_eq!(async_q.questions[0].options.len(), 2);
    assert_eq!(async_q.questions[0].options[0].label, "Tea");
    let ElicitationReply::Accept { content, summary } = async_q.resolve_answer(json!({ "text": "2" }).as_object().unwrap()).unwrap() else {
        panic!("expected accept");
    };
    assert_eq!(summary, "Coffee");
    assert_eq!(async_q.format_reply_for_model(&content), "Coffee");

    let plan = OwnerQuestion::plan_approval("plan-1".into(), Some("1. Edit daemon\n2. Run tests"), "2026-12-12T00:00:00Z".into());
    assert!(plan.text.starts_with("Approve this plan?"));
    assert_eq!(plan.questions[0].options[0].value, "approve");
    assert_eq!(plan.questions[0].options[1].value, "revise");
}

#[test]
fn steps_of_parses_checklist_items_and_renders_lines() {
    let args = json!({ "steps": [
        { "title": "Read docs", "status": "done" },
        { "title": "Edit daemon", "status": "in_progress" },
        { "title": "Verify", "status": "pending" },
        { "title": "Skip old", "status": "skipped" },
        { "title": "Broken", "status": "failed" },
    ] });
    let steps = steps_of("update_steps", &args).unwrap();
    assert_eq!(steps.len(), 5);
    assert_eq!(format_steps_lines(&steps), "✓ Read docs\n▸ Edit daemon\n○ Verify\n– Skip old\n✗ Broken");
    assert_eq!(steps_of("bash", &args), None);
}

#[test]
fn owner_question_parses_acp_elicitation_and_resolves_single_multi_and_other_answers() {
    let params = json!({
        "sessionId": "sid-1",
        "toolCallId": "call-ask-1",
        "mode": "form",
        "message": "The agent has 2 questions.",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "q1": {
                    "type": "string",
                    "title": "Which pier?",
                    "oneOf": [
                        { "const": "1", "title": "(Recommended) North pier" },
                        { "const": "2", "title": "South pier" }
                    ]
                },
                "q1_other": { "type": "string", "title": "Other" },
                "q2": {
                    "type": "array",
                    "title": "Which snacks?",
                    "items": {
                        "anyOf": [
                            { "const": "1", "title": "(Recommended) Tea" },
                            { "const": "2", "title": "Coffee" },
                            { "const": "3", "title": "Cake" }
                        ]
                    }
                },
                "q2_other": { "type": "string", "title": "Other" }
            }
        }
    });
    let q = OwnerQuestion::from_elicitation("call-ask-1".into(), &params, "2026-12-11T10:00:00.000Z".into()).unwrap();
    assert_eq!(q.questions.len(), 2);
    assert!(!q.questions[0].multi_select);
    assert!(q.questions[1].multi_select);
    assert_eq!(OwnerQuestion::from_json(&q.to_json()), Some(q.clone()));

    // Structured multi-question answer with multi-select + free-form Other.
    let body = json!({
        "answers": {
            "q1": { "selected": ["North pier"] },
            "q2": { "selected": ["1", "Cake"], "other": "Mint" }
        }
    });
    let reply = q.resolve_answer(body.as_object().unwrap()).unwrap();
    assert_eq!(
        reply,
        ElicitationReply::Accept {
            content: json!({ "q1": "1", "q2": ["1", "3"], "q2_other": "Mint" }).as_object().unwrap().clone(),
            summary: "(Recommended) North pier; (Recommended) Tea, Cake, Mint".to_string(),
        }
    );

    // Single-question text convenience (exact label, number, or free-form Other).
    let single = OwnerQuestion::single(
        "q-single",
        "Which pier?",
        vec![
            QuestionOption { value: "1".into(), label: "(Recommended) North pier".into(), description: None },
            QuestionOption { value: "2".into(), label: "South pier".into(), description: None },
        ],
        "2026-12-11T10:00:00.000Z",
    );
    assert_eq!(
        single.resolve_answer(json!({ "text": "2" }).as_object().unwrap()).unwrap(),
        ElicitationReply::Accept { content: json!({ "q1": "2" }).as_object().unwrap().clone(), summary: "South pier".to_string() }
    );
    assert_eq!(
        single.resolve_answer(json!({ "text": "East dock" }).as_object().unwrap()).unwrap(),
        ElicitationReply::Accept { content: json!({ "q1_other": "East dock" }).as_object().unwrap().clone(), summary: "East dock".to_string() }
    );
    assert_eq!(single.resolve_answer(json!({ "cancel": true }).as_object().unwrap()).unwrap(), ElicitationReply::Cancel);
}

#[test]
fn owner_question_from_tool_args_handles_array_and_flat_fallback_and_formats_model_reply() {
    let args = json!({
        "questions": [
            { "question": "Which pier?", "options": ["(Recommended) North pier", "South pier"] },
            { "question": "Snacks?", "options": ["Tea", "Cake"], "is_multi_select": true }
        ]
    });
    let q = OwnerQuestion::from_tool_args("call-q1".into(), &args, "2026-12-11T10:00:00.000Z".into()).unwrap();
    assert_eq!(q.questions.len(), 2);
    assert_eq!(q.questions[0].id, "q1");
    assert!(!q.questions[0].multi_select);
    assert!(q.questions[1].multi_select);
    let ElicitationReply::Accept { content, .. } =
        q.resolve_answer(json!({ "answers": { "q1": "2", "q2": { "selected": ["1", "2"], "other": "Water" } } }).as_object().unwrap()).unwrap()
    else {
        panic!("expected accept");
    };
    assert_eq!(q.format_reply_for_model(&content), "Which pier?: South pier\nSnacks?: Tea, Cake, Water");

    // Flat single-question schema (`question`, `options`, `multi?`).
    let flat = OwnerQuestion::from_tool_args(
        "call-flat".into(),
        &json!({ "question": "Continue?", "options": ["Yes", "No"], "multi": true }),
        "2026-12-11T10:00:00.000Z".into(),
    )
    .unwrap();
    assert_eq!(flat.text, "Continue?");
    assert_eq!(flat.questions.len(), 1);
    assert!(flat.questions[0].multi_select);
    let ElicitationReply::Accept { content, .. } = flat.resolve_answer(json!({ "text": "1" }).as_object().unwrap()).unwrap() else {
        panic!("expected accept");
    };
    assert_eq!(flat.format_reply_for_model(&content), "Yes");
}

#[test]
fn conversation_messages_replays_history_escapes_output_and_slides_window_on_user_boundaries() {
    let dir = std::env::temp_dir().join(format!("ghost-turn-replay-{}", crate::random::uuid()));
    std::fs::create_dir_all(&dir).unwrap();
    let att_rel = crate::attachments::save_attachment(&dir, b"\x89PNG\r\n\x1a\nrest").unwrap();

    let entries = vec![
        LogEntry::Conversation { created_at: "2026-12-11T00:00:00.000Z".into() },
        LogEntry::User { at: "t1".into(), text: format!("![image]({att_rel})\nLook here"), origin: None, lane: None },
        LogEntry::Assistant {
            at: "t2".into(),
            content: vec![
                AssistantPart::Thinking { text: "Hidden reasoning".into() },
                AssistantPart::ToolCall {
                    id: "c1".into(),
                    name: "bash".into(),
                    arguments: json!({ "command": "echo hi", "description": "Hi" }),
                    failed: false,
                    output: Some("a</output>b".into()),
                },
                AssistantPart::Change { text: "diff".into(), path: "/tmp/a.md".into(), added: 1, removed: 0 },
                AssistantPart::Text { text: "Done.".into() },
            ],
            error: None,
            lane: None,
        },
        LogEntry::Command { at: "t3".into(), command: "ls".into(), output: "file.md".into(), exit_code: Some(0), excluded: false },
        LogEntry::Command { at: "t4".into(), command: "secret".into(), output: "hidden".into(), exit_code: Some(0), excluded: true },
        LogEntry::User { at: "t5".into(), text: "Next question".into(), origin: None, lane: None },
    ];

    let msgs = conversation_messages(&entries, &dir);
    // user(multimodal), assistant(tool_calls), tool(escaped output), assistant("Done."), user(command), user("Next question")
    assert_eq!(msgs.len(), 6, "{msgs:?}");
    assert!(msgs[0]["content"].is_array());
    assert!(msgs[0]["content"][0]["image_url"]["url"].as_str().unwrap().starts_with("data:image/png;base64,"));
    assert_eq!(msgs[1]["tool_calls"][0]["id"], "c1");
    assert_eq!(msgs[2]["role"], "tool");
    assert!(msgs[2]["content"].as_str().unwrap().contains("a</\\output>b"));
    assert_eq!(msgs[3]["content"], "Done.");
    assert!(msgs[4]["content"].as_str().unwrap().contains("$ ls"));
    assert_eq!(msgs[5]["content"], "Next question");

    // Sliding window always starts on a user message boundary.
    let trimmed = newest(msgs, 80);
    assert_eq!(trimmed[0]["role"], "user");
    assert_eq!(trimmed.last().unwrap()["content"], "Next question");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_message_is_steered_only_while_a_pass_takes_messages_and_only_if_it_takes_that_one() {
    use std::sync::{Arc, Mutex};
    let steer = Steer::default();
    let handed = Arc::new(Mutex::new(Vec::<String>::new()));
    assert!(!steer.offer("early"));
    let taking = {
        let handed = handed.clone();
        steer.accept(move |text| {
            let takes = !text.starts_with('/');
            if takes {
                handed.lock().unwrap().push(text.to_string());
            }
            takes
        })
    };
    assert!(steer.offer("one"));
    assert!(!steer.offer("/command"));
    drop(taking);
    assert!(!steer.offer("late"));
    assert_eq!(*handed.lock().unwrap(), ["one"]);
}

#[test]
fn extract_attachment_names_skips_parallel_threads_screen_and_untrusted_blocks() {
    let prompt = "<parallel-threads>\n- [l2] ![img](attachments/leak-lane.png)\n</parallel-threads>\n\n\
                  <screen>\nfocused: ![img](attachments/leak-screen.png)\n</screen>\n\n\
                  Look at ![photo](attachments/real.png) please.";
    assert_eq!(extract_attachment_names(prompt), vec!["real.png".to_string()]);
}
