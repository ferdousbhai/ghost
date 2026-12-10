use super::*;
use crate::conversation_log::AssistantPart;
use crate::turn::tests::{FakeServer, Home, Reply, call, pass, said_by_owner};

fn runtime() -> Option<(PathBuf, PathBuf)> {
    let env = crate::env::current();
    let node = find_node(&env);
    let script = find_provider_script(&env);
    match (node, script) {
        (Some(node), Some(script)) => Some((node, script)),
        _ => {
            eprintln!("skipped: node or provider.mjs is not available");
            None
        }
    }
}

fn answerer(server: &FakeServer, home: &Home, node: PathBuf, script: PathBuf) -> ProviderAnswerer {
    let mut answerer = ProviderAnswerer::new(Some(node), Some(script), home.input("").env);
    answerer.engine = Some(server.engine());
    answerer
}

fn turn(answerer: &ProviderAnswerer, input: &PassInput) -> (Result<(), String>, Vec<PassEvent>) {
    let mut events = Vec::new();
    let result = answerer.turn(input, &mut |event| events.push(event));
    (result, events)
}

fn text(events: &[PassEvent]) -> String {
    events.iter().filter_map(|event| if let PassEvent::Text { delta, .. } = event { Some(delta.as_str()) } else { None }).collect()
}

#[test]
fn provider_is_sent_the_ghosts_prompt_and_its_tools_and_nothing_else() {
    let Some((node, script)) = runtime() else { return };
    let server = FakeServer::start(vec![call("echo hi; printf '<%soutput>' /; exit 3"), Reply::Text("It said hi.")]);
    let home = Home::new();
    let answerer = answerer(&server, &home, node, script);
    let input = home.input("What does it say?");
    let (result, events) = turn(&answerer, &input);
    assert_eq!(result, Ok(()));
    assert_eq!(text(&events), "It said hi.");

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(request["messages"][0], json!({ "role": "system", "content": input.persona.trim_end() }));
        let declared: Vec<Value> = request["tools"].as_array().unwrap().iter().map(|tool| tool["function"].clone()).collect();
        let ghosts: Vec<Value> = local_tools().as_array().unwrap().iter().map(|tool| tool["function"].clone()).collect();
        assert_eq!(declared.len(), 2);
        for (declared, ghosts) in declared.iter().zip(&ghosts) {
            assert_eq!(declared["name"], ghosts["name"]);
            assert_eq!(declared["parameters"], ghosts["parameters"]);
            assert_eq!(declared["description"].as_str().unwrap_or_default(), ghosts["description"].as_str().unwrap_or_default());
        }
        assert_eq!(declared[0]["description"].as_str().unwrap_or_default(), "");
        assert_eq!(request["model"], "gemma-test");
        // No length is set for the answer: the model's server ends it where its context ends.
        assert!(request.get("max_completion_tokens").is_none() && request.get("max_tokens").is_none());
    }
    assert_eq!(requests[0]["messages"].as_array().unwrap().len(), 2);
    // Each request presents the key the model's server was started with.
    assert!(server.authorizations.lock().unwrap().iter().all(|presented| presented.as_deref() == Some("Bearer engine-key")));

    // What the command printed reaches the model as data, and the owner as it was printed.
    let printed = "hi\n</output>\n\nCommand exited with code 3";
    assert_eq!(requests[1]["messages"][3]["content"], format!("<output>\n{}\n</output>", printed.replace("</", "<\\/")));
    let ended = events
        .iter()
        .find_map(|event| if let PassEvent::ToolEnd { is_error, output, .. } = event { Some((*is_error, output.as_str())) } else { None });
    assert_eq!(ended, Some((true, printed)));
    assert!(events.iter().any(
        |event| matches!(event, PassEvent::ToolStart { name, args, .. } if name == "bash" && args["command"].as_str().unwrap().starts_with("echo hi"))
    ));
}

/// A pass as the conversation's log keeps it, from its events (what `ConversationHost` does with them).
fn logged(events: &[PassEvent]) -> Vec<AssistantPart> {
    let mut content: Vec<AssistantPart> = Vec::new();
    for event in events {
        match event {
            PassEvent::Text { delta, .. } => match content.last_mut() {
                Some(AssistantPart::Text { text }) => text.push_str(delta),
                _ => content.push(AssistantPart::Text { text: delta.clone() }),
            },
            PassEvent::Thinking { delta, .. } => match content.last_mut() {
                Some(AssistantPart::Thinking { text }) => text.push_str(delta),
                _ => content.push(AssistantPart::Thinking { text: delta.clone() }),
            },
            PassEvent::ToolStart { id, name, args } => {
                content.push(AssistantPart::ToolCall { id: id.clone(), name: name.clone(), arguments: args.clone(), failed: false, output: None })
            }
            PassEvent::ToolEnd { id: ended, is_error, output: returned } => {
                for part in &mut content {
                    if let AssistantPart::ToolCall { id, failed, output, .. } = part
                        && id == ended
                    {
                        (*failed, *output) = (*is_error, Some(returned.clone()));
                    }
                }
            }
            _ => {}
        }
    }
    content
}

#[test]
fn a_conversation_replayed_is_sent_byte_for_byte_as_first_sent() {
    let Some((node, script)) = runtime() else { return };
    let thought = |text: &str| json!({ "choices": [{ "delta": { "reasoning_content": text } }] });
    let server = FakeServer::start(vec![
        Reply::Frames(vec![
            thought("I should look."),
            json!({ "choices": [{ "delta": { "content": "Let me look." } }] }),
            json!({ "choices": [{ "delta": { "tool_calls": [{ "index": 0, "id": "call-1", "function": { "name": "bash", "arguments": "{\"command\": \"echo hi; exit 3\", \"description\": \"Looking\"}" } }] } }] }),
            json!({ "choices": [{ "delta": {}, "finish_reason": "tool_calls" }] }),
        ]),
        Reply::Frames(vec![
            thought("It printed hi."),
            json!({ "choices": [{ "delta": { "content": "It said hi." } }] }),
            json!({ "choices": [{ "delta": {}, "finish_reason": "stop" }] }),
        ]),
        Reply::Text("Nothing more."),
    ]);
    let home = Home::new();
    let answerer = answerer(&server, &home, node, script);
    let (result, events) = turn(&answerer, &home.input("What does it say?"));
    assert_eq!(result, Ok(()));

    let mut next = home.input("And then?");
    next.history = crate::turn::conversation_messages(&[said_by_owner("What does it say?"), pass(logged(&events))]);
    assert_eq!(turn(&answerer, &next).0, Ok(()));

    // Everything the model's server has read before, it is sent again byte for byte: it reads only what is new.
    let requests = server.requests();
    let (live, replayed) = (requests[1]["messages"].as_array().unwrap(), requests[2]["messages"].as_array().unwrap());
    assert_eq!(&replayed[..live.len()], &live[..]);
    assert_eq!(replayed[live.len()], json!({ "role": "assistant", "content": "It said hi." }));
    assert_eq!(replayed[live.len() + 1], json!({ "role": "user", "content": [{ "type": "text", "text": "And then?" }] }));
    assert_eq!(replayed.len(), live.len() + 2);
}

#[test]
fn a_question_is_put_to_the_owner_and_ends_the_turn() {
    let Some((node, script)) = runtime() else { return };
    let options = json!([{ "label": "The pier", "description": "It is nearer" }, { "label": "The quay" }, { "label": "The road" }, { "label": "The ferry" }, { "label": "The bridge" }]);
    let server = FakeServer::start(vec![
        Reply::Call("question", json!({ "question": "Which way?", "options": [] })),
        Reply::Call("question", json!({ "question": "Which way?", "options": options })),
        Reply::Text("never said"),
    ]);
    let home = Home::new();
    let (result, events) = turn(&answerer(&server, &home, node, script), &home.input("Where do I go?"));
    assert_eq!(result, Ok(()));
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let declared = &requests[0]["tools"][1]["function"];
    assert_eq!(declared["name"], "question");
    assert_eq!(declared["parameters"]["properties"]["options"]["description"], "Your recommendation first");
    assert_eq!(declared["parameters"]["properties"]["preview"]["description"], "The exact text or change to approve");
    assert_eq!(declared["parameters"]["properties"]["options"]["items"]["required"], json!(["label"]));
    let labels = ["The pier", "The quay", "The road", "The ferry", "The bridge"].map(String::from).to_vec();
    assert_eq!(*home.asked.lock().unwrap(), vec![("Which way?".to_string(), labels)]);
    assert_eq!(text(&events), "Which way?\n\n1. The pier: It is nearer\n2. The quay\n3. The road\n4. The ferry\n5. The bridge");
    let ends: Vec<(bool, &str)> = events
        .iter()
        .filter_map(|event| if let PassEvent::ToolEnd { is_error, output, .. } = event { Some((*is_error, output.as_str())) } else { None })
        .collect();
    assert_eq!(ends, vec![(true, "Error: No options provided"), (false, "Asked.")]);
}

#[test]
fn a_question_with_no_preview_is_shown_when_its_call_is_whole() {
    let Some((node, script)) = runtime() else { return };
    let piece = |arguments: &str| json!({ "choices": [{ "delta": { "tool_calls": [{ "index": 0, "function": { "arguments": arguments } }] } }] });
    let server = FakeServer::start(vec![Reply::Frames(vec![
        json!({ "choices": [{ "delta": { "tool_calls": [{ "index": 0, "id": "call-1", "function": { "name": "question", "arguments": "" } }] } }] }),
        piece("{\"question\": \"Which "),
        piece("pier,\\"),
        piece("n north or "),
        piece("south?\", \"options\": [{\"label\": \"North\"}, {\"label\": \"South\"}]}"),
        json!({ "choices": [{ "delta": {}, "finish_reason": "tool_calls" }] }),
    ])]);
    let home = Home::new();
    let (result, events) = turn(&answerer(&server, &home, node, script), &home.input("Book the boat."));
    assert_eq!(result, Ok(()));
    let said: Vec<&str> =
        events.iter().filter_map(|event| if let PassEvent::Text { delta, .. } = event { Some(delta.as_str()) } else { None }).collect();
    assert_eq!(said, ["Which pier,\n north or south?\n\n1. North\n2. South"]);
    let blocks: std::collections::BTreeSet<&str> =
        events.iter().filter_map(|event| if let PassEvent::Text { block, .. } = event { Some(block.as_str()) } else { None }).collect();
    assert_eq!(blocks.len(), 1);
}

#[test]
fn a_questions_preview_is_shown_above_it_as_the_model_writes_it() {
    let Some((node, script)) = runtime() else { return };
    let piece = |arguments: &str| json!({ "choices": [{ "delta": { "tool_calls": [{ "index": 0, "function": { "arguments": arguments } }] } }] });
    let start =
        json!({ "choices": [{ "delta": { "tool_calls": [{ "index": 0, "id": "call-1", "function": { "name": "question", "arguments": "" } }] } }] });
    let end = json!({ "choices": [{ "delta": {}, "finish_reason": "tool_calls" }] });
    let said = |frames: Vec<Value>| {
        let server = FakeServer::start(vec![Reply::Frames([vec![start.clone()], frames, vec![end.clone()]].concat())]);
        let home = Home::new();
        let (result, events) = turn(&answerer(&server, &home, node.clone(), script.clone()), &home.input("Reply to Dana."));
        assert_eq!(result, Ok(()));
        events
            .iter()
            .filter_map(|event| if let PassEvent::Text { delta, .. } = event { Some(delta.clone()) } else { None })
            .collect::<Vec<String>>()
            .concat()
    };
    let whole = "Dear Dana,\n\nNoon works.\n\nSend this to Dana?1. Send it\n2. Don't send";
    assert_eq!(
        said(vec![
            piece("{\"preview\": \"Dear Dana,\\n\\nNoon "),
            piece("works.\\n\\n\\n\", \"question\": \"Send this "),
            piece("to Dana?\", \"options\": [{\"label\": \"Send it\"}, {\"label\": \"Don't send\"}]}"),
        ]),
        whole
    );
    assert_eq!(
        said(vec![
            piece("{\"question\": \"Send this to Dana?\", "),
            piece("\"preview\": \"Dear Dana,\\n\\nNoon works.\", \"options\": [{\"label\": \"Send it\"}, {\"label\": \"Don't send\"}]}"),
        ]),
        "Dear Dana,\n\nNoon works.\n\nSend this to Dana?\n\n1. Send it\n2. Don't send"
    );
    assert_eq!(written_so_far("{\"preview\": \"the \\\"question\\\": none\", \"question\": \"Which?\"", "question"), "Which?");
    assert_eq!(asked_so_far("{\"options\": [{\"label\": \"preview\"}], \"question\": \"Wh"), "");
}

#[test]
fn reads_a_question_out_of_arguments_that_stop_anywhere() {
    for (arguments, question) in [
        ("", ""),
        ("{\"quest", ""),
        ("{\"question\":", ""),
        ("{\"question\": \"Wh", "Wh"),
        ("{\"question\":\"A \\", "A "),
        ("{\"question\":\"A \\\"quoted\\\" one\\u00", "A \"quoted\" one"),
        ("{\"question\":\"Caf\\u00e9?\", \"options\": [{\"label\": \"question\"", "Café?"),
        ("{\"options\": [], \"question\": \"Later\"}", "Later"),
    ] {
        assert_eq!(question_so_far(arguments), question, "{arguments}");
    }
}

#[test]
fn the_owners_answer_to_a_question_reaches_the_model_as_that_calls_result() {
    let Some((node, script)) = runtime() else { return };
    let server = FakeServer::start(vec![Reply::Text("North it is.")]);
    let home = Home::new();
    let mut input = home.input("");
    let question = json!({ "question": "Which pier?", "options": [{ "label": "North" }, { "label": "South" }] });
    input.history = crate::turn::conversation_messages(&[
        said_by_owner("Book the boat."),
        pass(vec![
            AssistantPart::text("Which pier?"),
            AssistantPart::ToolCall {
                id: "call-1".into(),
                name: "question".into(),
                arguments: question.clone(),
                output: Some("Asked.".into()),
                failed: false,
            },
            AssistantPart::text("1. North\n2. South"),
        ]),
        said_by_owner("South"),
    ]);
    let (result, events) = turn(&answerer(&server, &home, node, script), &input);
    assert_eq!((result, text(&events).as_str()), (Ok(()), "North it is."));
    let sent = server.requests()[0]["messages"].as_array().unwrap().clone();
    assert_eq!(sent.len(), 4, "{sent:?}");
    assert_eq!(sent[1], json!({ "role": "user", "content": [{ "type": "text", "text": "Book the boat." }] }));
    assert_eq!(sent[2]["content"], Value::Null);
    assert_eq!(sent[2]["tool_calls"][0]["function"]["name"], "question");
    assert_eq!(sent[3], json!({ "role": "tool", "tool_call_id": "call-1", "content": "User selected: 2. South" }));
}

#[test]
fn completes_a_prompt_with_no_persona_conversation_or_tools() {
    let Some((node, script)) = runtime() else { return };
    let server = FakeServer::start(vec![Reply::Text(" A title. ")]);
    let home = Home::new();
    assert_eq!(answerer(&server, &home, node, script).complete("Name this.", &Abort::new()), Ok("A title.".to_string()));
    let request = &server.requests()[0];
    assert_eq!(request["messages"].as_array().unwrap().len(), 1);
    assert_eq!(request["messages"][0]["role"], "user");
    assert!(request.get("tools").is_none());
}

#[test]
fn a_missing_bridge_is_the_turns_error() {
    let server = FakeServer::start(vec![]);
    let home = Home::new();
    let answerer = answerer(&server, &home, PathBuf::from("/nowhere/node"), PathBuf::from("/nowhere/provider.mjs"));
    let (result, events) = turn(&answerer, &home.input("Hello?"));
    assert!(result.unwrap_err().contains("provider.mjs"));
    assert!(events.is_empty() && server.requests().is_empty());
}

#[test]
fn counts_a_request_the_model_refused_for_its_length() {
    let refusal = r#"400: {"code":400,"message":"request (9404 tokens) exceeds the available context size (6144 tokens), try increasing it","type":"exceed_context_size_error","n_prompt_tokens":9404,"n_ctx":6144}"#;
    assert_eq!(asked_tokens(refusal), Some(9404));
    assert!(failure(refusal).starts_with(crate::turn::NO_FIT));
    let refused = r#"400 {"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the API."},"request_id":"req_1"}"#;
    assert_eq!(failure(refused), "Your credit balance is too low to access the API.");
    assert_eq!(failure("Connection error."), "Connection error.");
    assert_eq!(failure("500 {not json"), "500 {not json");
    assert_eq!(
        retrying(&json!({ "type": "retry", "attempt": 2, "maxAttempts": 3, "delayMs": 4000, "errorMessage": "529 overloaded" })),
        "Retrying, 2 of 3: 529 overloaded"
    );
    assert_eq!(
        retrying(&json!({ "attempt": 1, "maxAttempts": 3, "errorMessage": "529 {\"type\":\"error\",\"error\":{\"message\":\"Overloaded\"}}" })),
        "Retrying, 1 of 3: Overloaded"
    );
    assert_eq!(retrying(&json!({})), "Retrying…");
    assert_eq!(with_way_out("Your credit balance is too low.".into(), true), format!("Your credit balance is too low.\n\n{WAY_OUT}"));
    assert_eq!(with_way_out("The server stopped.".into(), false), "The server stopped.");
    let long = format!("{} (9404 of 6144 tokens).", crate::turn::NO_FIT);
    assert_eq!(with_way_out(long.clone(), true), long);
    assert!(WAY_OUT.contains("`ghost model <provider>/<model>`") && WAY_OUT.contains("`ghost model login <provider>`"));
    assert_eq!(asked_tokens("529 overloaded"), None);
    assert_eq!(failure("529 overloaded"), "529 overloaded");
}

#[test]
fn strips_js_stack_from_unexplained_failure() {
    let refresh = "OAuth refresh failed for anthropic: Anthropic token refresh request failed. url=https://platform.claude.com/v1/oauth/token; details=TypeError: getaddrinfo EAI_AGAIN platform.claude.com; code=EAI_AGAIN; errno=-3001; stack=TypeError: getaddrinfo EAI_AGAIN platform.claude.com at postJson (provider.mjs:1:1)";
    assert_eq!(failure(refresh), refresh.split("; stack=").next().unwrap());
    assert_eq!(failure("Connection error."), "Connection error.");
}

#[test]
fn a_model_that_fails_ends_the_turn_in_its_error_and_is_not_asked_again() {
    let Some((node, script)) = runtime() else { return };
    let server = FakeServer::start(vec![Reply::Status(500), Reply::Text("never said")]);
    let home = Home::new();
    let (result, events) = turn(&answerer(&server, &home, node, script), &home.input("hi"));
    let error = result.unwrap_err();
    assert!(error.contains("500"), "{error}");
    assert_eq!(text(&events), "");
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn a_stopped_turn_ends_with_its_command_and_asks_the_model_nothing_more() {
    let Some((node, script)) = runtime() else { return };
    let home = Home::new();
    let (running, after) = (home.scratch.0.join("running"), home.scratch.0.join("after"));
    let server = FakeServer::start(vec![
        call(&format!("touch '{}'; echo started; sleep 30; touch '{}'", running.display(), after.display())),
        Reply::Text("never said"),
    ]);
    let answerer = answerer(&server, &home, node, script);
    let input = home.input("go");
    let started = std::time::Instant::now();
    let result = std::thread::scope(|scope| {
        scope.spawn(|| {
            while !running.exists() && started.elapsed() < std::time::Duration::from_secs(30) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            input.abort.abort();
        });
        answerer.turn(&input, &mut |_| {})
    });
    assert_eq!(result, Ok(()));
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
    assert_eq!(server.requests().len(), 1);
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(running.exists() && !after.exists());
}

#[test]
fn reports_how_much_of_the_context_a_round_took_as_the_server_counted_it() {
    let Some((node, script)) = runtime() else { return };
    let server = FakeServer::start(vec![Reply::Frames(vec![
        json!({ "choices": [{ "delta": { "content": "Nine." } }] }),
        json!({ "choices": [{ "delta": {}, "finish_reason": "stop" }] }),
        json!({ "choices": [], "usage": { "prompt_tokens": 1200, "completion_tokens": 34, "total_tokens": 1234 } }),
    ])]);
    let home = Home::new();
    let (result, events) = turn(&answerer(&server, &home, node, script), &home.input("When?"));
    assert_eq!(result, Ok(()));
    assert!(events.iter().any(|event| matches!(event, PassEvent::Context { tokens: 1234, characters } if *characters > 5)), "{events:?}");
}

// ── What answers ────────────────────────────────────────────────────────

#[test]
fn with_no_model_here_nothing_answers_until_the_owner_chooses_a_cloud_model() {
    let Some((node, script)) = runtime() else { return };
    let home = Home::new();
    let answerer = ProviderAnswerer::new(Some(node), Some(script), home.input("").env);
    assert_eq!(answerer.answering(), None);
    assert_eq!(turn(&answerer, &home.input("hi")), (Err(NO_MODEL.to_string()), vec![]));
    assert_eq!(answerer.complete("hi", &Abort::new()), Err(NO_MODEL.to_string()));

    answerer.choose_cloud(Some("anthropic/claude-sonnet-4-6".to_string()));
    let info = answerer.answering().expect("cloud answering");
    assert!(info.cloud);
    assert_eq!(info.chosen.as_deref(), Some("anthropic/claude-sonnet-4-6"));
    assert!(info.name.as_deref().is_some_and(|name| name.contains("Sonnet")));
    assert!(info.context.is_some_and(|ctx| ctx >= 200_000));

    // Back to local: none set up, so nothing answers again.
    answerer.choose_cloud(None);
    assert_eq!(answerer.answering(), None);
    assert_eq!(turn(&answerer, &home.input("hi")).0, Err(NO_MODEL.to_string()));
}

#[test]
fn a_model_omarchys_engine_has_set_up_is_started_and_held_for_the_pass() {
    use crate::omarchy_engine::tests::Scratch as EngineHome;
    let Some((node, script)) = runtime() else { return };
    let server = FakeServer::start(vec![Reply::Text("From local.")]);
    let home = Home::new();
    // Build a stopped local model pointing at `server` so `acquire` calls `start` then `hold`.
    let endpoint = server.engine().acquire(&server.engine().model().unwrap(), None, &Abort::new()).unwrap().0.url;
    let engine_home = EngineHome::new(Some(json!({
        "models": { "inkling": { "recipe": "inkling", "kind": "text", "name": "INKLING", "ctx": 65536, "endpoint": endpoint, "unit": "inactive" } },
        "last": "inkling"
    })));
    let mut answerer = ProviderAnswerer::new(Some(node), Some(script), home.input("").env);
    answerer.engine = Some(engine_home.engine(0));
    assert_eq!(answerer.answering(), Some(Answering { cloud: false, name: Some("INKLING".into()), context: Some(65536), chosen: None }));
    let (result, events) = turn(&answerer, &home.input("hi"));
    assert_eq!((result, text(&events).as_str()), (Ok(()), "From local."));
    assert_eq!(events[0], PassEvent::Thinking { block: "load".into(), delta: "Loading the local model…".into() });
    assert_eq!(engine_home.calls(), "start inkling\nhold inkling\nreleased\n");

    answerer.engine = Some(EngineHome::new(None).engine(0));
    assert_eq!(answerer.answering(), None);
}

#[test]
fn a_handoffs_pass_has_three_file_tools_with_no_description_on_the_notes_alone() {
    let Some((node, script)) = runtime() else { return };
    let home = Home::new();
    let notes = home.scratch.0.join("notes");
    std::fs::create_dir_all(notes.join("Travel")).unwrap();
    std::fs::write(notes.join("old.md"), "No longer true.\n").unwrap();
    std::fs::write(home.scratch.0.join("outside.md"), "Not a note.\n").unwrap();
    let server = FakeServer::start(vec![
        Reply::Call("write", json!({ "path": "Travel/boat.md", "content": "The Heron\n" })),
        Reply::Call("edit", json!({ "path": notes.join("Travel/boat.md"), "edits": [{ "oldText": "Heron", "newText": "Heron, north pier" }] })),
        Reply::Call("read", json!({ "path": "Travel/boat.md" })),
        // A note whose filename starts with `..` stays inside the notes directory.
        Reply::Call("write", json!({ "path": "..notes.md", "content": "ok\n" })),
        // A document written empty is deleted; nothing outside the notes is read or written.
        Reply::Call("write", json!({ "path": "old.md", "content": "" })),
        Reply::Call("read", json!({ "path": "../outside.md" })),
        Reply::Call("write", json!({ "path": "/tmp/ghost-escape.md", "content": "x" })),
        Reply::Text("The boat is the Heron."),
    ]);
    let mut input = home.input("Write the handoff.");
    input.tools = PassTools::Notes(notes.clone());
    let (result, events) = turn(&answerer(&server, &home, node, script), &input);
    assert_eq!((result, text(&events).as_str()), (Ok(()), "The boat is the Heron."));
    let requests = server.requests();
    let declared = requests[0]["tools"].as_array().unwrap();
    assert_eq!(declared.iter().map(|tool| tool["function"]["name"].as_str().unwrap()).collect::<Vec<_>>(), ["read", "edit", "write"]);
    assert!(
        !declared
            .iter()
            .any(|tool| tool.to_string().contains("\"description\":\"") && !tool["function"]["description"].as_str().unwrap_or_default().is_empty())
    );
    assert!(declared.iter().all(|tool| !tool["function"]["parameters"].to_string().contains("\"description\"")), "{declared:?}");
    assert_eq!(std::fs::read_to_string(notes.join("Travel/boat.md")).unwrap(), "The Heron, north pier\n");
    assert_eq!(std::fs::read_to_string(notes.join("..notes.md")).unwrap(), "ok\n");
    assert!(!notes.join("old.md").exists());
    assert_eq!(std::fs::read_to_string(home.scratch.0.join("outside.md")).unwrap(), "Not a note.\n");
    assert!(!Path::new("/tmp/ghost-escape.md").exists());
    let ends: Vec<(bool, String)> = events
        .iter()
        .filter_map(|event| if let PassEvent::ToolEnd { is_error, output, .. } = event { Some((*is_error, output.clone())) } else { None })
        .collect();
    assert_eq!(ends.iter().map(|(failed, _)| *failed).collect::<Vec<_>>(), [false, false, false, false, false, true, true]);
    assert_eq!(ends[2].1, "The Heron, north pier\n");
    assert_eq!(ends[4].1, "Deleted.");
    assert!(ends[5].1.contains("Only the files of") && ends[6].1.contains("Only the files of"), "{ends:?}");
}

#[test]
fn a_model_whose_context_is_nearly_full_is_told_to_hand_off() {
    let Some((node, script)) = runtime() else { return };
    let server = FakeServer::start(vec![Reply::Text("ok"), Reply::Text("ok")]);
    let home = Home::new();
    let answerer = answerer(&server, &home, node, script);
    assert_eq!(turn(&answerer, &home.input("hello")).0, Ok(()));
    let mut long = home.input("and now?");
    long.history = vec![json!({ "role": "user", "content": "boat ".repeat(14_000) }), json!({ "role": "assistant", "content": "Noted." })];
    assert_eq!(turn(&answerer, &long).0, Ok(()));
    let requests = server.requests();
    let last = |request: &Value| request["messages"].as_array().unwrap().last().unwrap()["content"].to_string();
    assert!(!last(&requests[0]).contains("Consider a handoff"), "{}", last(&requests[0]));
    assert!(
        last(&requests[1]).contains("and now?") && last(&requests[1]).contains("% full. Consider a handoff: `ghost handoff`."),
        "{}",
        last(&requests[1])
    );
}

#[test]
fn bash_output_over_limit_spills_to_temp_file_and_keeps_tail() {
    let huge: String = (1..=2_500).map(|i| format!("line-{i}\n")).collect();
    let bounded = bound_bash_output(&huge);
    assert!(bounded.starts_with("[Showing last 2000 lines "));
    assert!(bounded.contains("Full output: "));
    assert!(bounded.ends_with("line-2500"));
    assert!(!bounded.contains("line-1\n"));
    let path = bounded.split("Full output: ").nth(1).unwrap().split(']').next().unwrap();
    assert_eq!(std::fs::read_to_string(path).unwrap(), huge);
    let _ = std::fs::remove_file(path);
}

#[test]
fn notes_tools_refuse_symlinks_escaping_notes_dir() {
    let home = Home::new();
    let notes = home.scratch.0.join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    let outside = home.scratch.0.join("secret.md");
    std::fs::write(&outside, "secret\n").unwrap();
    std::os::unix::fs::symlink(&outside, notes.join("link.md")).unwrap();
    std::os::unix::fs::symlink(home.scratch.0.join("dangling.md"), notes.join("dangling.md")).unwrap();

    assert!(execute_notes_tool(&notes, "read", &json!({ "path": "link.md" })).0);
    assert!(execute_notes_tool(&notes, "write", &json!({ "path": "dangling.md", "content": "x" })).0);
    assert!(!home.scratch.0.join("dangling.md").exists());
}

// ── Decision models ─────────────────────────────────────────────────────

#[test]
fn google_gemini_decision_1_classifies_batch_with_usage_and_cost() {
    type RecordedRequest = (String, Option<String>, Value);
    let Some((node, script)) = runtime() else { return };
    let seen: Arc<Mutex<Vec<RecordedRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_req = seen.clone();
    let server = crate::http::Server::start("127.0.0.1:0".parse().unwrap(), move |mut req, responder| {
        let path = req.path.clone();
        let key = req.header("x-goog-api-key").map(str::to_string);
        let body: Value = serde_json::from_slice(&req.read_body(1024 * 1024).unwrap()).unwrap();
        let input_text = body["input"].as_str().unwrap_or_default().to_string();
        seen_req.lock().unwrap().push((path, key, body));
        let (choice, p_urgent, score) = if input_text.contains("Invoice") { ("handle", 0.88, 1.9) } else { ("archive", 0.04, 0.1) };
        responder.json(
            200,
            &json!({
                "answers": {
                    "action": { "type": "choice", "choice": choice, "probabilities": { "handle": 0.9, "archive": 0.1 }, "confidence": 0.9 },
                    "urgent": { "type": "noul", "noul": p_urgent, "confidence": 0.92 },
                    "priority": { "type": "score", "score": score, "probabilities": { "0": 0.1, "1": 0.2, "2": 0.7 }, "legend": { "0": "low", "1": "med", "2": "high" }, "confidence": 0.7 }
                },
                "usage": { "total_input_tokens": 200, "total_output_tokens": 0, "total_tokens": 200 }
            }),
        );
    })
    .unwrap();

    let home = Home::new();
    let auth_dir = home.scratch.0.join("pi-agent");
    std::fs::create_dir_all(&auth_dir).unwrap();
    std::fs::write(auth_dir.join("auth.json"), json!({ "google": { "type": "api_key", "key": "test-google-key" } }).to_string()).unwrap();

    let mut env = home.input("").env;
    env.insert("PI_CODING_AGENT_DIR".into(), auth_dir.to_string_lossy().into_owned());
    env.insert("GOOGLE_DECISIONS_BASE_URL".into(), format!("http://127.0.0.1:{}/v1beta", server.address.port()));
    env.insert("GEMINI_API_KEY".into(), String::new());
    env.insert("LLAMA_BASE_URL".into(), "http://127.0.0.1:1".into());

    let answerer = ProviderAnswerer::new(Some(node), Some(script), env);
    answerer.choose_decision(Some("google/gemini-decision-1".to_string()));
    let info = answerer.deciding().expect("google decision model");
    assert!(info.cloud);
    assert_eq!(info.name.as_deref(), Some("Gemini Decision 1"));
    assert_eq!(info.chosen.as_deref(), Some("google/gemini-decision-1"));

    let request = crate::decision::parse_request(
        json!({
            "items": [
                { "from": "billing@acme.test", "subject": "Invoice due tomorrow" },
                { "from": "news@blog.test", "subject": "Monthly digest" }
            ],
            "questions": {
                "action": { "type": "choice", "instructions": "What to do?", "criteria": { "handle": "Reply", "archive": "Skip" } },
                "urgent": { "type": "bool", "instructions": "Urgent?", "criteria": { "true": "Today", "false": "Later" } },
                "priority": { "type": "score", "instructions": "Priority", "criteria": ["low", "medium", "high"] }
            }
        })
        .as_object()
        .unwrap(),
    )
    .unwrap();
    let response = answerer.decide(&request, &Abort::new()).unwrap();
    server.close();

    assert!(response.cloud);
    assert_eq!(response.model, "google/gemini-decision-1");
    assert_eq!(response.results.len(), 2);
    assert_eq!(response.results[0]["answers"]["action"]["choice"], "handle");
    assert_eq!(response.results[0]["answers"]["urgent"]["probability"], 0.88);
    assert_eq!(response.results[1]["answers"]["action"]["choice"], "archive");
    assert_eq!(response.usage.input, 400);
    assert!((response.usage.cost - 0.00004).abs() < 1e-9, "cost={}", response.usage.cost);

    let recorded = seen.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert!(
        recorded.iter().all(|(path, key, body)| path == "/v1beta/decisions"
            && key.as_deref() == Some("test-google-key")
            && body["model"] == "gemini-decision-1")
    );
}

#[test]
fn local_llama_cpp_native_decision_model_uses_systemone_endpoint() {
    let Some((node, script)) = runtime() else { return };
    let seen_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let paths_req = seen_paths.clone();
    let server = crate::http::Server::start("127.0.0.1:0".parse().unwrap(), move |mut req, responder| {
        let path = req.path.clone();
        paths_req.lock().unwrap().push(path.clone());
        match path.as_str() {
            "/v1/models" => responder.json(
                200,
                &json!({
                    "data": [
                        { "id": "qwen-chat", "architecture": { "output_modalities": ["text"] }, "meta": { "n_ctx_train": 32768 } },
                        { "id": "julia-1", "name": "Julia-1", "architecture": { "output_modalities": ["decisions"] }, "meta": { "n_ctx_train": 8192 } }
                    ]
                }),
            ),
            "/v1/systemone" => {
                let body: Value = serde_json::from_slice(&req.read_body(1024 * 1024).unwrap()).unwrap();
                assert_eq!(body["model"], "julia-1");
                assert_eq!(body["questions"]["is_spam"]["type"], "noul");
                responder.json(
                    200,
                    &json!({
                        "answers": {
                            "action": { "type": "choice", "choice": "spam", "probabilities": { "handle": 0.02, "spam": 0.98 }, "confidence": 0.98 },
                            "is_spam": { "type": "noul", "noul": 0.97 }
                        }
                    }),
                );
            }
            _ => responder.json(404, &json!({ "error": "not found" })),
        }
    })
    .unwrap();

    let home = Home::new();
    let auth_dir = home.scratch.0.join("empty-pi");
    std::fs::create_dir_all(&auth_dir).unwrap();
    let mut env = home.input("").env;
    env.insert("PI_CODING_AGENT_DIR".into(), auth_dir.to_string_lossy().into_owned());
    env.insert("LLAMA_BASE_URL".into(), format!("http://127.0.0.1:{}", server.address.port()));
    env.insert("GEMINI_API_KEY".into(), String::new());

    // Automatic local prefers the native decision model (`julia-1`) over the chat model (`qwen-chat`).
    let answerer = ProviderAnswerer::new(Some(node.clone()), Some(script.clone()), env.clone());
    let info = answerer.deciding().expect("local llama decision model");
    assert!(!info.cloud);
    assert_eq!(info.name.as_deref(), Some("Julia-1"));
    assert_eq!(info.chosen, None);

    let request = crate::decision::parse_request(
        json!({
            "state": { "subject": "FREE CRYPTO NOW" },
            "questions": {
                "action": { "type": "choice", "instructions": "Action?", "criteria": { "handle": "Reply", "spam": "Junk" } },
                "is_spam": { "type": "bool", "instructions": "Spam?" }
            }
        })
        .as_object()
        .unwrap(),
    )
    .unwrap();
    let response = answerer.decide(&request, &Abort::new()).unwrap();
    assert!(!response.cloud);
    assert_eq!(response.model, "llama.cpp/julia-1");
    assert_eq!(response.results[0]["answers"]["action"]["choice"], "spam");
    assert_eq!(response.results[0]["answers"]["is_spam"]["probability"], 0.97);

    // `provider.mjs classifiers` lists the reachable local llama.cpp models and omits unauthenticated google.
    let listed = Command::new(&node).arg(&script).arg("classifiers").env_clear().envs(env.iter()).output().unwrap();
    assert!(listed.status.success(), "{}", String::from_utf8_lossy(&listed.stderr));
    let parsed: Value = serde_json::from_slice(&listed.stdout).unwrap();
    let models = parsed["models"].as_array().unwrap();
    assert_eq!(models[0]["provider"], "llama.cpp");
    assert_eq!(models[0]["model"], "julia-1");
    assert_eq!(models[0]["api"], "typesafe-system-one");
    assert_eq!(models[1]["model"], "qwen-chat");
    assert_eq!(models[1]["api"], "llama-cpp-classify");
    assert!(!models.iter().any(|m| m["provider"] == "google"));

    server.close();
    assert!(seen_paths.lock().unwrap().iter().any(|p| p == "/v1/systemone"));
}

#[test]
fn local_llama_cpp_chat_model_classifies_via_next_token_logprobs() {
    let Some((node, script)) = runtime() else { return };
    let server = crate::http::Server::start("127.0.0.1:0".parse().unwrap(), move |mut req, responder| {
        let path = req.path.clone();
        match path.as_str() {
            "/v1/models" => responder.json(200, &json!({ "data": [{ "id": "local-chat", "meta": { "n_ctx_train": 16384 } }] })),
            "/tokenize" => {
                let body: Value = serde_json::from_slice(&req.read_body(1024 * 1024).unwrap()).unwrap();
                let content = body["content"].as_str().unwrap_or_default();
                let tokens: Vec<u32> = match content {
                    "\n" => vec![10],
                    "\nA" => vec![10, 65],
                    "\nB" => vec![10, 66],
                    _ => vec![99],
                };
                responder.json(200, &json!({ "tokens": tokens }));
            }
            "/apply-template" => responder.json(200, &json!({ "prompt": "<|user|>classify<|assistant|>\n" })),
            "/completion" => responder.json(
                200,
                &json!({
                    "content": "B",
                    "completion_probabilities": [{
                        "id": 66,
                        "token": "B",
                        "logprob": -0.05,
                        "top_logprobs": [
                            { "id": 66, "token": "B", "logprob": -0.05 },
                            { "id": 65, "token": "A", "logprob": -3.0 }
                        ]
                    }]
                }),
            ),
            _ => responder.json(404, &json!({ "error": "not found" })),
        }
    })
    .unwrap();

    let home = Home::new();
    let mut env = home.input("").env;
    env.insert("LLAMA_BASE_URL".into(), format!("http://127.0.0.1:{}", server.address.port()));

    let answerer = ProviderAnswerer::new(Some(node), Some(script), env);
    answerer.choose_decision(Some("llama.cpp/local-chat".to_string()));
    let request = crate::decision::parse_request(
        json!({
            "state": { "subject": "Order shipped" },
            "questions": {
                "action": { "type": "choice", "instructions": "Action?", "criteria": { "handle": "Reply", "archive": "Receipt" } }
            }
        })
        .as_object()
        .unwrap(),
    )
    .unwrap();
    let response = answerer.decide(&request, &Abort::new()).unwrap();
    server.close();

    assert!(!response.cloud);
    assert_eq!(response.model, "llama.cpp/local-chat");
    assert_eq!(response.results[0]["answers"]["action"]["choice"], "archive");
    assert!(response.results[0]["answers"]["action"]["confidence"].as_f64().unwrap() > 0.85);
}
