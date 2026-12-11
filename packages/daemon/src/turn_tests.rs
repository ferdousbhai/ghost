use super::*;
use serde_json::json;

#[test]
fn call_shown_prefers_description_then_command_first_line_then_name() {
    assert_eq!(call_shown("bash", &json!({ "command": "ls -la", "description": "List files" })), "List files");
    assert_eq!(call_shown("bash", &json!({ "command": "echo hi\necho bye" })), "$ echo hi");
    assert_eq!(call_shown("view_file", &json!({ "Path": "/tmp/a" })), "view_file");
}

#[test]
fn answered_option_expands_labels_numbers_and_freeform_replies() {
    let opts = vec![QuestionOption::from("North pier"), QuestionOption::from("South pier")];
    assert_eq!(answered_option(&opts, "2"), "User selected: 2. South pier");
    assert_eq!(answered_option(&opts, "North pier"), "User selected: 1. North pier");
    assert_eq!(answered_option(&opts, "Neither"), "User wrote: Neither");
}
