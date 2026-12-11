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
    assert_eq!(call_shown("custom_mcp_tool", &json!({})), "custom_mcp_tool");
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
