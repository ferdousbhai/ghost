use super::*;
use crate::conversation_log::AssistantPart;
use crate::turn::tests::{FakeServer, Home, Reply, call, pass, said_by_owner};

/// pi itself, where it is installed: these tests are of what pi is sent and
/// what it does with it, which no stand-in for pi could show. A build machine
/// without pi skips them.
pub(crate) fn pi() -> Option<String> {
    let found = ["/usr/bin/pi", "/usr/local/bin/pi"].into_iter().find(|path| Path::new(path).exists()).map(str::to_string);
    if found.is_none() {
        eprintln!("skipped: pi is not installed");
    }
    found
}

fn answerer(server: &FakeServer, home: &Home, pi: &str) -> PiAnswerer {
    let mut answerer = PiAnswerer::new(pi, home.scratch.0.join("pi"), home.input("").env);
    answerer.engine = Some(server.engine());
    answerer
}

fn turn(answerer: &PiAnswerer, input: &PassInput) -> (Result<(), String>, Vec<PassEvent>) {
    let mut events = Vec::new();
    let result = answerer.turn(input, &mut |event| events.push(event));
    (result, events)
}

fn text(events: &[PassEvent]) -> String {
    events.iter().filter_map(|event| if let PassEvent::Text { delta, .. } = event { Some(delta.as_str()) } else { None }).collect()
}

#[test]
fn pi_is_sent_the_ghosts_prompt_and_its_tools_and_nothing_of_its_own() {
    let Some(pi) = pi() else { return };
    let server = FakeServer::start(vec![call("echo hi; printf '<%soutput>' /; env | grep GHOST_PI_; exit 3"), Reply::Text("It said hi.")]);
    let home = Home::new();
    let answerer = answerer(&server, &home, &pi);
    let input = home.input("What does it say?");
    let (result, events) = turn(&answerer, &input);
    assert_eq!(result, Ok(()));
    assert_eq!(text(&events), "It said hi.");

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        // The whole prompt is the ghost's, and the tools are its own as it declares them: the shell with no description.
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

    // What the command printed reaches the model as data, and the owner as it was printed; the shell sees nothing of pi's wiring.
    let printed = "hi\n</output>\n\nCommand exited with code 3";
    assert_eq!(requests[1]["messages"][3]["content"], format!("<output>\n{}\n</output>", printed.replace("</", "<\\/")));
    let ended = events
        .iter()
        .find_map(|event| if let PassEvent::ToolEnd { is_error, output, .. } = event { Some((*is_error, output.as_str())) } else { None });
    assert_eq!(ended, Some((true, printed)));
    assert!(events.iter().any(
        |event| matches!(event, PassEvent::ToolStart { name, args, .. } if name == "bash" && args["command"].as_str().unwrap().starts_with("echo hi"))
    ));
    // Nothing of the pass is left behind.
    assert_eq!(std::fs::read_dir(home.scratch.0.join("pi")).unwrap().count(), 0);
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
fn a_conversation_handed_to_pi_again_is_sent_as_it_was_first_sent() {
    let Some(pi) = pi() else { return };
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
    let answerer = answerer(&server, &home, &pi);
    let (result, events) = turn(&answerer, &home.input("What does it say?"));
    assert_eq!(result, Ok(()));

    // The next pass is handed the first as the conversation's log kept it.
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
fn a_question_through_pi_is_put_to_the_owner_and_ends_the_turn() {
    let Some(pi) = pi() else { return };
    let options = json!([{ "label": "The pier", "description": "It is nearer" }, { "label": "The quay" }, { "label": "The road" }, { "label": "The ferry" }, { "label": "The bridge" }]);
    let server = FakeServer::start(vec![
        Reply::Call("question", json!({ "question": "Which way?", "options": [] })),
        Reply::Call("question", json!({ "question": "Which way?", "options": options })),
        Reply::Text("never said"),
    ]);
    let home = Home::new();
    let (result, events) = turn(&answerer(&server, &home, &pi), &home.input("Where do I go?"));
    assert_eq!(result, Ok(()));
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    // The tool is pi's own `question`, in its words and shape: any number of options, each a label and what it means.
    let declared = &requests[0]["tools"][1]["function"];
    assert_eq!(declared["name"], "question");
    assert_eq!(declared["parameters"]["properties"]["options"]["description"], "Your recommendation first");
    // Ghost's one addition to that shape: what the owner must read to decide, shown above the question.
    assert_eq!(declared["parameters"]["properties"]["preview"]["description"], "The exact text or change to approve");
    assert_eq!(declared["parameters"]["properties"]["options"]["items"]["required"], json!(["label"]));
    let labels = ["The pier", "The quay", "The road", "The ferry", "The bridge"].map(String::from).to_vec();
    assert_eq!(*home.asked.lock().unwrap(), vec![("Which way?".to_string(), labels)]);
    // The question the model was refused was never shown: only the one that was asked, once its call was whole.
    assert_eq!(text(&events), "Which way?\n\n1. The pier: It is nearer\n2. The quay\n3. The road\n4. The ferry\n5. The bridge");
    let ends: Vec<(bool, &str)> = events
        .iter()
        .filter_map(|event| if let PassEvent::ToolEnd { is_error, output, .. } = event { Some((*is_error, output.as_str())) } else { None })
        .collect();
    assert_eq!(ends, vec![(true, "Error: No options provided"), (false, "Asked.")]);
}

#[test]
fn a_question_with_no_preview_is_shown_when_its_call_is_whole() {
    let Some(pi) = pi() else { return };
    // The call arrives in pieces, cut inside the question and inside an escape.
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
    let (result, events) = turn(&answerer(&server, &home, &pi), &home.input("Book the boat."));
    assert_eq!(result, Ok(()));
    let said: Vec<&str> =
        events.iter().filter_map(|event| if let PassEvent::Text { delta, .. } = event { Some(delta.as_str()) } else { None }).collect();
    // With no preview before it the question waits for the call to be whole, since one may follow and is shown
    // above it; then the question and the answers, numbered.
    assert_eq!(said, ["Which pier,\n north or south?\n\n1. North\n2. South"]);
    let blocks: std::collections::BTreeSet<&str> =
        events.iter().filter_map(|event| if let PassEvent::Text { block, .. } = event { Some(block.as_str()) } else { None }).collect();
    assert_eq!(blocks.len(), 1);
}

// What the owner must read to decide (the words to send, a change) is shown above the question, as it is written.
#[test]
fn a_questions_preview_is_shown_above_it_as_the_model_writes_it() {
    let Some(pi) = pi() else { return };
    let piece = |arguments: &str| json!({ "choices": [{ "delta": { "tool_calls": [{ "index": 0, "function": { "arguments": arguments } }] } }] });
    let start =
        json!({ "choices": [{ "delta": { "tool_calls": [{ "index": 0, "id": "call-1", "function": { "name": "question", "arguments": "" } }] } }] });
    let end = json!({ "choices": [{ "delta": {}, "finish_reason": "tool_calls" }] });
    let said = |frames: Vec<Value>| {
        let server = FakeServer::start(vec![Reply::Frames([vec![start.clone()], frames, vec![end.clone()]].concat())]);
        let home = Home::new();
        let (result, events) = turn(&answerer(&server, &home, &pi), &home.input("Reply to Dana."));
        assert_eq!(result, Ok(()));
        events
            .iter()
            .filter_map(|event| if let PassEvent::Text { delta, .. } = event { Some(delta.clone()) } else { None })
            .collect::<Vec<String>>()
            .concat()
    };
    // The answers follow the call, which ends the paragraph the question is in.
    let whole = "Dear Dana,\n\nNoon works.\n\nSend this to Dana?1. Send it\n2. Don't send";
    // Preview first, as the schema lists it: each piece as it came, the space at the preview's end held back.
    assert_eq!(
        said(vec![
            piece("{\"preview\": \"Dear Dana,\\n\\nNoon "),
            piece("works.\\n\\n\\n\", \"question\": \"Send this "),
            piece("to Dana?\", \"options\": [{\"label\": \"Send it\"}, {\"label\": \"Don't send\"}]}"),
        ]),
        whole
    );
    // Question first: nothing is shown until the call is whole, and then the preview is above it all the same.
    assert_eq!(
        said(vec![
            piece("{\"question\": \"Send this to Dana?\", "),
            piece("\"preview\": \"Dear Dana,\\n\\nNoon works.\", \"options\": [{\"label\": \"Send it\"}, {\"label\": \"Don't send\"}]}"),
        ]),
        "Dear Dana,\n\nNoon works.\n\nSend this to Dana?\n\n1. Send it\n2. Don't send"
    );
    // A word of a value that is also a key's name is not that key.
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
    let Some(pi) = pi() else { return };
    let server = FakeServer::start(vec![Reply::Text("North it is.")]);
    let home = Home::new();
    // A pass with no prompt goes on from the conversation: the question, and the answer as its result.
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
    let (result, events) = turn(&answerer(&server, &home, &pi), &input);
    assert_eq!((result, text(&events).as_str()), (Ok(()), "North it is."));
    let sent = server.requests()[0]["messages"].as_array().unwrap().clone();
    assert_eq!(sent.len(), 4, "{sent:?}");
    assert_eq!(sent[1], json!({ "role": "user", "content": [{ "type": "text", "text": "Book the boat." }] }));
    // The question is in the call alone, and nothing of ghostd's own stands after its result.
    assert_eq!(sent[2]["content"], Value::Null);
    assert_eq!(sent[2]["tool_calls"][0]["function"]["name"], "question");
    assert_eq!(sent[3], json!({ "role": "tool", "tool_call_id": "call-1", "content": "User selected: 2. South" }));
}

#[test]
fn pi_completes_a_prompt_with_no_persona_conversation_or_tools() {
    let Some(pi) = pi() else { return };
    let server = FakeServer::start(vec![Reply::Text(" A title. ")]);
    let home = Home::new();
    assert_eq!(answerer(&server, &home, &pi).complete("Name this.", &Abort::new()), Ok("A title.".to_string()));
    let request = &server.requests()[0];
    assert_eq!(request["messages"].as_array().unwrap().len(), 1);
    assert_eq!(request["messages"][0]["role"], "user");
    assert!(request.get("tools").is_none());
}

#[test]
fn a_pi_that_cannot_start_is_the_turns_error() {
    let server = FakeServer::start(vec![]);
    let home = Home::new();
    let (result, events) = turn(&answerer(&server, &home, "/nowhere/pi"), &home.input("Hello?"));
    assert!(result.unwrap_err().starts_with("pi could not start (/nowhere/pi)"));
    assert!(events.is_empty() && server.requests().is_empty());
}

#[test]
fn writes_the_conversation_as_a_pi_session() {
    let history = vec![
        json!({ "role": "user", "content": "Hello" }),
        json!({ "role": "assistant", "content": "Looking.", "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "question", "arguments": "{\"question\":\"Q\"}" } }] }),
        json!({ "role": "tool", "tool_call_id": "c1", "content": "Asked." }),
    ];
    let lines: Vec<Value> = session(&history, Path::new("/somewhere")).lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(lines[0]["type"], "session");
    assert_eq!(lines[0]["cwd"], "/somewhere");
    assert_eq!(lines.len(), 4);
    assert_eq!((lines[1]["parentId"].clone(), lines[2]["parentId"].clone()), (Value::Null, lines[1]["id"].clone()));
    assert_eq!(lines[3]["parentId"], lines[2]["id"]);
    assert_eq!(lines[1]["message"]["content"], json!([{ "type": "text", "text": "Hello" }]));
    assert_eq!(lines[2]["message"]["content"][1], json!({ "type": "toolCall", "id": "c1", "name": "question", "arguments": { "question": "Q" } }));
    assert_eq!(lines[2]["message"]["stopReason"], "toolUse");
    assert_eq!(lines[3]["message"]["toolName"], "question");
}

#[test]
fn counts_a_request_the_model_refused_for_its_length() {
    let refusal = r#"400: {"code":400,"message":"request (9404 tokens) exceeds the available context size (6144 tokens), try increasing it","type":"exceed_context_size_error","n_prompt_tokens":9404,"n_ctx":6144}"#;
    assert_eq!(asked_tokens(refusal), Some(9404));
    assert!(failure(refusal).starts_with(crate::turn::NO_FIT));
    // A provider's refusal is said in its own words, without the status and the JSON round them.
    let refused = r#"400 {"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the API."},"request_id":"req_1"}"#;
    assert_eq!(failure(refused), "Your credit balance is too low to access the API.");
    assert_eq!(failure("Connection error."), "Connection error.");
    assert_eq!(failure("500 {not json"), "500 {not json");
    // pi asking again by itself is said as it stands, the provider's words made plain the same way.
    assert_eq!(
        retrying(&json!({ "type": "auto_retry_start", "attempt": 2, "maxAttempts": 3, "delayMs": 4000, "errorMessage": "529 overloaded" })),
        "Retrying, 2 of 3: 529 overloaded"
    );
    assert_eq!(
        retrying(&json!({ "attempt": 1, "maxAttempts": 3, "errorMessage": "529 {\"type\":\"error\",\"error\":{\"message\":\"Overloaded\"}}" })),
        "Retrying, 1 of 3: Overloaded"
    );
    assert_eq!(retrying(&json!({})), "Retrying…");
    // A cloud model's failure says the way out, which is pi's: another model, or a sign in. Nothing else does.
    assert_eq!(with_way_out("Your credit balance is too low.".into(), true), format!("Your credit balance is too low.\n\n{WAY_OUT}"));
    assert_eq!(with_way_out("The server stopped.".into(), false), "The server stopped.");
    let long = format!("{} (9404 of 6144 tokens).", crate::turn::NO_FIT);
    assert_eq!(with_way_out(long.clone(), true), long);
    assert!(WAY_OUT.contains("`ghost model <provider>/<model>`") && WAY_OUT.contains("`ghost model login <provider>`"));
    assert_eq!(asked_tokens("529 overloaded"), None);
    assert_eq!(failure("529 overloaded"), "529 overloaded");
}

// A failure the provider did not explain (here it was never reached) is said in pi's words, without the stack.
#[test]
fn a_failure_the_provider_did_not_explain_is_said_in_pis_words_without_its_stack() {
    let refresh = "OAuth refresh failed for anthropic: Anthropic token refresh request failed. url=https://platform.claude.com/v1/oauth/token; details=TypeError: getaddrinfo EAI_AGAIN platform.claude.com; code=EAI_AGAIN; errno=-3001; stack=TypeError: getaddrinfo EAI_AGAIN platform.claude.com at postJson (/$bunfs/root/pi:299262:31)";
    assert_eq!(failure(refresh), refresh.split("; stack=").next().unwrap());
    assert_eq!(failure("Connection error."), "Connection error.");
}

#[test]
fn a_model_that_fails_ends_the_turn_in_its_error_and_is_not_asked_again() {
    let Some(pi) = pi() else { return };
    let server = FakeServer::start(vec![Reply::Status(500), Reply::Text("never said")]);
    let home = Home::new();
    let (result, events) = turn(&answerer(&server, &home, &pi), &home.input("hi"));
    let error = result.unwrap_err();
    assert!(error.contains("500"), "{error}");
    assert_eq!(text(&events), "");
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn a_stopped_turn_ends_with_its_command_and_asks_the_model_nothing_more() {
    let Some(pi) = pi() else { return };
    let home = Home::new();
    let (running, after) = (home.scratch.0.join("running"), home.scratch.0.join("after"));
    let server = FakeServer::start(vec![
        call(&format!("touch '{}'; echo started; sleep 30; touch '{}'", running.display(), after.display())),
        Reply::Text("never said"),
    ]);
    let answerer = answerer(&server, &home, &pi);
    let input = home.input("go");
    let started = std::time::Instant::now();
    let result = std::thread::scope(|scope| {
        scope.spawn(|| {
            // The owner stops the turn once the command is known to be running: another process's file is all there is to wait on.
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
    // What would have followed the command never runs, and nothing of the pass is left behind.
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(running.exists() && !after.exists());
    assert_eq!(std::fs::read_dir(home.scratch.0.join("pi")).unwrap().count(), 0);
}

#[test]
fn reports_how_much_of_the_context_a_round_took_as_the_server_counted_it() {
    let Some(pi) = pi() else { return };
    let server = FakeServer::start(vec![Reply::Frames(vec![
        json!({ "choices": [{ "delta": { "content": "Nine." } }] }),
        json!({ "choices": [{ "delta": {}, "finish_reason": "stop" }] }),
        json!({ "choices": [], "usage": { "prompt_tokens": 1200, "completion_tokens": 34, "total_tokens": 1234 } }),
    ])]);
    let home = Home::new();
    let (result, events) = turn(&answerer(&server, &home, &pi), &home.input("When?"));
    assert_eq!(result, Ok(()));
    assert!(events.iter().any(|event| matches!(event, PassEvent::Context { tokens: 1234, characters } if *characters > 5)), "{events:?}");
}

// ── What answers ────────────────────────────────────────────────────────

/// A stand-in for pi that keeps the arguments and the wiring it was started with, says which model it answers on,
/// and answers "From afar.": what ghostd asks of pi, with no model anywhere to ask.
fn stand_in_pi(home: &Home) -> String {
    use std::os::unix::fs::PermissionsExt;
    let (path, dir) = (home.scratch.0.join("stand-in-pi"), home.scratch.0.display().to_string());
    let events = [
        json!({ "type": "message_start", "message": { "role": "assistant" } }),
        json!({ "type": "message_update", "assistantMessageEvent": { "type": "text_delta", "delta": "From afar." } }),
        json!({ "type": "message_end", "message": { "role": "assistant", "stopReason": "stop", "usage": { "totalTokens": 0 } } }),
    ];
    let said: Vec<String> = events.iter().map(|event| format!("printf '%s\\n' '{event}'")).collect();
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{dir}/argv'\nenv | grep '^GHOST_PI_' | sort > '{dir}/wiring'\necho run >> '{dir}/runs'\n\
         printf '%s' '{{\"name\":\"Cloud Nine\",\"context\":200000}}' > \"$GHOST_PI_SEEN\"\n[ -n \"$GHOST_PI_PROBE\" ] && exit 0\ncat > /dev/null\n{}\n",
        said.join("\n")
    );
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.to_string_lossy().into_owned()
}

fn kept(home: &Home, name: &str) -> String {
    std::fs::read_to_string(home.scratch.0.join(name)).unwrap_or_default()
}

#[test]
fn with_no_model_here_nothing_answers_until_the_owner_chooses_a_cloud_model_and_then_pi_answers_on_its_own() {
    let home = Home::new();
    let answerer = PiAnswerer::new(&stand_in_pi(&home), home.scratch.0.join("pi"), home.input("").env);
    // A cloud model is never fallen back to: pi is not even started.
    assert_eq!(answerer.answering(), None);
    assert_eq!(turn(&answerer, &home.input("hi")), (Err(NO_MODEL.to_string()), vec![]));
    assert_eq!(answerer.complete("hi", &Abort::new()), Err(NO_MODEL.to_string()));
    assert_eq!(kept(&home, "runs"), "");

    answerer.choose_cloud(true, None);
    // What answers is named by pi, asked once and with no request made.
    let cloud = Some(Answering { cloud: true, name: Some("Cloud Nine".into()), context: Some(200_000), chosen: None });
    assert_eq!((answerer.answering(), answerer.answering()), (cloud.clone(), cloud));
    assert_eq!(kept(&home, "runs"), "run\n");
    let (result, events) = turn(&answerer, &home.input("hi"));
    assert_eq!((result, text(&events).as_str()), (Ok(()), "From afar."));
    // pi is pointed at no model of ghostd's and keeps the owner's sign-in and settings for its own; everything else of pi's stays off.
    let (argv, wiring) = (kept(&home, "argv"), kept(&home, "wiring"));
    assert!(!argv.contains("--provider") && !argv.contains("--agent-dir") && !argv.contains("--thinking") && !argv.contains("--model"), "{argv}");
    for flag in BARE {
        assert!(argv.lines().any(|line| line == flag), "{flag} in {argv}");
    }
    assert!(!wiring.contains("GHOST_PI_ENDPOINT") && !wiring.contains("GHOST_PI_KEY"), "{wiring}");
    assert!(wiring.contains("GHOST_PI_PROMPT=") && wiring.contains("GHOST_PI_TOOLS="), "{wiring}");

    // A cloud model the owner named is pi's to find: its own `--model`, by its own name, and nothing else changes.
    answerer.choose_cloud(true, Some("anthropic/claude-opus-5-5".to_string()));
    assert_eq!(turn(&answerer, &home.input("hi")).0, Ok(()));
    let argv = kept(&home, "argv");
    let words: Vec<&str> = argv.lines().collect();
    assert!(words.windows(2).any(|pair| pair == ["--model", "anthropic/claude-opus-5-5"]), "{argv}");
    assert!(!argv.contains("--provider") && !argv.contains("--agent-dir"), "{argv}");

    // Back to a model on this machine: there is none, so nothing answers again.
    answerer.choose_cloud(false, None);
    assert_eq!(answerer.answering(), None);
    assert_eq!(turn(&answerer, &home.input("hi")).0, Err(NO_MODEL.to_string()));
}

#[test]
fn a_pass_that_ends_after_a_model_switch_does_not_overwrite_the_new_model() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new();
    let dir = home.scratch.0.display().to_string();
    let (started, release) = (home.scratch.0.join("started"), home.scratch.0.join("release"));
    let script = format!(
        "#!/bin/sh\nmodel=''\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = --model ]; then model=\"$2\"; shift 2; else shift; fi\ndone\n\
         case \"$model\" in\n\
           google/gemini-4-neon) printf '%s' '{{\"name\":\"Gemini 4 Neon\",\"context\":1000000}}' > \"$GHOST_PI_SEEN\" ;;\n\
           *) printf '%s' '{{\"name\":\"Claude Opus 5.5\",\"context\":200000}}' > \"$GHOST_PI_SEEN\" ;;\n\
         esac\n\
         [ -n \"$GHOST_PI_PROBE\" ] && exit 0\n\
         cat > /dev/null\n\
         touch '{dir}/started'\n\
         while [ ! -f '{dir}/release' ]; do sleep 0.01; done\n\
         printf '%s\\n' '{{\"type\":\"message_start\",\"message\":{{\"role\":\"assistant\"}}}}'\n\
         printf '%s\\n' '{{\"type\":\"message_end\",\"message\":{{\"role\":\"assistant\",\"stopReason\":\"stop\",\"usage\":{{\"totalTokens\":0}}}}}}'\n"
    );
    let pi = home.scratch.0.join("switching-pi");
    std::fs::write(&pi, script).unwrap();
    std::fs::set_permissions(&pi, std::fs::Permissions::from_mode(0o755)).unwrap();
    let answerer = PiAnswerer::new(&pi.to_string_lossy(), home.scratch.0.join("pi"), home.input("").env);

    // Case 1: switch and probe mid-turn; the finishing old pass must leave the newly probed model intact.
    answerer.choose_cloud(true, Some("anthropic/claude-opus-5-5".into()));
    let opus = Some(Answering {
        cloud: true,
        name: Some("Claude Opus 5.5".into()),
        context: Some(200_000),
        chosen: Some("anthropic/claude-opus-5-5".into()),
    });
    let gemini =
        Some(Answering { cloud: true, name: Some("Gemini 4 Neon".into()), context: Some(1_000_000), chosen: Some("google/gemini-4-neon".into()) });
    assert_eq!(answerer.answering(), opus);

    let input = home.input("switch");
    std::thread::scope(|scope| {
        let running = scope.spawn(|| turn(&answerer, &input).0);
        let begin = std::time::Instant::now();
        while !started.exists() && begin.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(started.exists(), "pass never started");
        answerer.choose_cloud(true, Some("google/gemini-4-neon".into()));
        assert_eq!(answerer.answering(), gemini);
        std::fs::write(&release, "").unwrap();
        assert_eq!(running.join().unwrap(), Ok(()));
    });
    assert_eq!(answerer.answering(), gemini);

    // Case 2: switch mid-turn without probing before the old pass finishes; the next answering() probes the new model.
    std::fs::remove_file(&started).unwrap();
    std::fs::remove_file(&release).unwrap();
    let input = home.input("switch back");
    std::thread::scope(|scope| {
        let running = scope.spawn(|| turn(&answerer, &input).0);
        let begin = std::time::Instant::now();
        while !started.exists() && begin.elapsed() < std::time::Duration::from_secs(10) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(started.exists(), "second pass never started");
        answerer.choose_cloud(true, Some("anthropic/claude-opus-5-5".into()));
        std::fs::write(&release, "").unwrap();
        assert_eq!(running.join().unwrap(), Ok(()));
    });
    assert_eq!(answerer.answering(), opus);
}

#[test]
fn a_model_omarchys_engine_has_set_up_is_started_and_held_for_the_pass() {
    use crate::omarchy_engine::tests::{Scratch as EngineHome, model};
    let home = Home::new();
    let engine_home = EngineHome::new(Some(json!({ "models": { "inkling": model("inkling", "inactive", 11436) }, "last": "inkling" })));
    let mut answerer = PiAnswerer::new(&stand_in_pi(&home), home.scratch.0.join("pi"), home.input("").env);
    answerer.engine = Some(engine_home.engine(0));
    assert_eq!(answerer.answering(), Some(Answering { cloud: false, name: Some("INKLING".into()), context: Some(65536), chosen: None }));
    let (result, events) = turn(&answerer, &home.input("hi"));
    assert_eq!((result, text(&events).as_str()), (Ok(()), "From afar."));
    // Said before the wait for a model that had to start.
    assert_eq!(events[0], PassEvent::Thinking { block: "load".into(), delta: "Loading the local model…".into() });
    let (argv, wiring) = (kept(&home, "argv"), kept(&home, "wiring"));
    // pi is wired to the model by the engine's own overlay, and Ghost's extension is told only that it is local:
    // no endpoint and no key pass through ghostd.
    assert!(wiring.lines().any(|line| line == "GHOST_PI_LOCAL=1"), "{wiring}");
    assert!(!wiring.contains("GHOST_PI_ENDPOINT") && !wiring.contains("GHOST_PI_KEY") && !wiring.contains("engine-key"), "{wiring}");
    let overlay = engine_home.0.join(".local/state/omarchy/agent-local/overlays/inkling.ts");
    assert!(argv.contains(&format!("--extension\n{}\n--provider\nomarchy-local\n--model\ninkling\n--agent-dir\n", overlay.display())), "{argv}");
    assert!(!argv.contains("--thinking"), "{argv}");
    // Started, asked for pi's way to it, held while pi ran, and let go.
    assert_eq!(engine_home.calls(), "start inkling\noverlay pi inkling\nhold inkling\nreleased\n");

    // With nothing set up in the engine, nothing on this machine answers.
    answerer.engine = Some(EngineHome::new(None).engine(0));
    assert_eq!(answerer.answering(), None);
}

#[test]
fn takes_printed_output_back_out_of_its_label() {
    assert_eq!(unprinted("<output>\nhi\n</output>"), "hi");
    assert_eq!(unprinted("<output>\na <\\/output> b <\\/OUTPUT> c <\\/p>\n</output>"), "a </output> b </OUTPUT> c <\\/p>");
    assert_eq!(unprinted("Asked."), "Asked.");
}

#[test]
fn a_turn_declares_the_shell_and_the_question_and_no_handoff() {
    let Some(pi) = pi() else { return };
    let server = FakeServer::start(vec![Reply::Text("Done.")]);
    let home = Home::new();
    let (result, events) = turn(&answerer(&server, &home, &pi), &home.input("Book the boat."));
    assert_eq!((result, text(&events).as_str()), (Ok(()), "Done."));
    // A handoff is asked for with `ghost handoff`, through the shell: no tool is declared for it on every request.
    let requests = server.requests();
    let names: Vec<&str> = requests[0]["tools"].as_array().unwrap().iter().map(|tool| tool["function"]["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["bash", "question"]);
}

#[test]
fn a_handoffs_pass_has_pis_three_file_tools_with_no_description_on_the_notes_alone() {
    let Some(pi) = pi() else { return };
    let home = Home::new();
    let notes = home.scratch.0.join("notes");
    std::fs::create_dir_all(notes.join("Travel")).unwrap();
    std::fs::write(notes.join("old.md"), "No longer true.\n").unwrap();
    std::fs::write(home.scratch.0.join("outside.md"), "Not a note.\n").unwrap();
    let server = FakeServer::start(vec![
        Reply::Call("write", json!({ "path": "Travel/boat.md", "content": "The Heron\n" })),
        Reply::Call("edit", json!({ "path": notes.join("Travel/boat.md"), "edits": [{ "oldText": "Heron", "newText": "Heron, north pier" }] })),
        Reply::Call("read", json!({ "path": "Travel/boat.md" })),
        // A document written empty is deleted; nothing outside the notes is read or written.
        Reply::Call("write", json!({ "path": "old.md", "content": "" })),
        Reply::Call("read", json!({ "path": "../outside.md" })),
        Reply::Call("write", json!({ "path": "/tmp/ghost-escape.md", "content": "x" })),
        Reply::Text("The boat is the Heron."),
    ]);
    let mut input = home.input("Write the handoff.");
    input.tools = PassTools::Notes(notes.clone());
    let (result, events) = turn(&answerer(&server, &home, &pi), &input);
    assert_eq!((result, text(&events).as_str()), (Ok(()), "The boat is the Heron."));
    let requests = server.requests();
    let declared = requests[0]["tools"].as_array().unwrap();
    assert_eq!(declared.iter().map(|tool| tool["function"]["name"].as_str().unwrap()).collect::<Vec<_>>(), ["read", "edit", "write"]);
    // No word describes them: their names and parameters say what they are.
    assert!(
        !declared
            .iter()
            .any(|tool| tool.to_string().contains("\"description\":\"") && !tool["function"]["description"].as_str().unwrap_or_default().is_empty())
    );
    assert!(declared.iter().all(|tool| !tool["function"]["parameters"].to_string().contains("\"description\"")), "{declared:?}");
    assert_eq!(std::fs::read_to_string(notes.join("Travel/boat.md")).unwrap(), "The Heron, north pier\n");
    assert!(!notes.join("old.md").exists());
    assert_eq!(std::fs::read_to_string(home.scratch.0.join("outside.md")).unwrap(), "Not a note.\n");
    assert!(!Path::new("/tmp/ghost-escape.md").exists());
    let ends: Vec<(bool, String)> = events
        .iter()
        .filter_map(|event| if let PassEvent::ToolEnd { is_error, output, .. } = event { Some((*is_error, output.clone())) } else { None })
        .collect();
    assert_eq!(ends.iter().map(|(failed, _)| *failed).collect::<Vec<_>>(), [false, false, false, false, true, true]);
    assert_eq!(ends[2].1, "The Heron, north pier\n");
    assert_eq!(ends[3].1, "Deleted.");
    assert!(ends[4].1.contains("Only the files of") && ends[5].1.contains("Only the files of"), "{ends:?}");
}

#[test]
fn a_model_whose_context_is_nearly_full_is_told_to_hand_off() {
    let Some(pi) = pi() else { return };
    let server = FakeServer::start(vec![Reply::Text("ok"), Reply::Text("ok")]);
    let home = Home::new();
    let answerer = answerer(&server, &home, &pi);
    // The stand-in model has 16384 tokens of context: a short conversation is far from it, a long one is not.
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
