//! The widget for Omarchy's bar (`packages/plugin`) is QML, which no build here compiles: these hold what a
//! typo would break without a word. Its manifest and strings are JSON, every string it asks for is one it
//! ships, and no text it draws can be read as markup.
use serde_json::Value;
use std::path::PathBuf;

fn plugin() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../plugin")
}

fn read(name: &str) -> String {
    std::fs::read_to_string(plugin().join(name)).unwrap_or_else(|error| panic!("{name}: {error}"))
}

/// Every translation key a QML file asks for across `.t(...)` and `.tn(...)` (including ternary branches).
fn asked(source: &str, call: &str) -> Vec<String> {
    let mut keys = Vec::new();
    for rest in source.split(call).skip(1) {
        let expr = rest.split(')').next().unwrap_or("");
        // For `cond ? "a" : "b"`, inspect only the branches after `?` so comparisons like `=== "cloud"` are skipped.
        let expr = expr.split_once('?').map_or(expr, |(_, branches)| branches);
        let mut parts = expr.split('"');
        parts.next();
        while let Some(key) = parts.next() {
            keys.push(key.to_string());
            parts.next();
        }
    }
    keys
}

#[test]
fn the_manifest_names_the_widget_and_every_string_it_asks_for_is_shipped() {
    let manifest: Value = serde_json::from_str(&read("manifest.json")).unwrap();
    assert_eq!(manifest["id"], "ferdousbhai.ghost");
    assert_eq!(manifest["license"], "Apache-2.0");
    assert_eq!(manifest["kinds"], serde_json::json!(["service", "bar-widget"]));
    // The service is the ring of light that says the ghost is ready; it draws no words.
    assert!(read(manifest["entryPoints"]["service"].as_str().unwrap()).contains("ghost-ready"));
    let widget = manifest["entryPoints"]["barWidget"].as_str().unwrap();
    let (widget, card) = (read(widget), read("Card.qml"));
    let strings: Value = serde_json::from_str(&read("i18n/en.json")).unwrap();
    let strings = strings.as_object().unwrap();
    let mut singular: Vec<String> = asked(&widget, ".t(").into_iter().chain(asked(&card, ".t(")).collect();
    let plural: Vec<String> = asked(&widget, ".tn(").into_iter().chain(asked(&card, ".tn(")).collect();
    // Keys made from how the ghost stands, as Widget.qml's `state_` names it.
    singular.retain(|key| key != "state.");
    singular.extend(["away", "idle", "working", "asking", "unread", "failed"].map(|state| format!("state.{state}")));
    assert!(singular.len() > 25 && !plural.is_empty(), "{singular:?} / {plural:?}");
    for key in &singular {
        assert!(strings.get(key).is_some_and(Value::is_string), "i18n/en.json has no string {key:?}");
    }
    for key in &plural {
        let entry = strings.get(key).and_then(Value::as_object);
        assert!(
            entry.is_some_and(|map| map.get("one").is_some_and(Value::is_string) && map.get("other").is_some_and(Value::is_string)),
            "i18n/en.json has no plural {key:?}"
        );
    }
    // And nothing is shipped that nothing asks for.
    for key in strings.keys() {
        assert!(singular.contains(key) || plural.contains(key), "nothing asks for {key:?}");
    }
}

#[test]
fn no_text_the_widget_draws_is_read_as_markup() {
    // The ghost's question is the model's words, and its name the owner's: every text is the card's own Plain,
    // which is plain by definition, and nothing binds a bare Text across any plugin QML file.
    let card = read("Card.qml");
    let widget = read("Widget.qml");
    let glow = read("Glow.qml");
    assert!(card.contains("component Plain: Text {\n    textFormat: Text.PlainText"));
    assert_eq!(card.matches(" Text {").count(), 1, "a Text beside the Plain component");
    assert!(!widget.contains(" Text {") && !glow.contains(" Text {"));
    // No dynamic word is ever passed to a shell or interpreted as a CLI flag: `--` separates positional arguments.
    for src in [&widget, &card, &glow] {
        assert!(!src.contains("sh\", \"-c") && !src.contains("bash\", \"-c"));
    }
    assert!(widget.contains(r#"["mkdir", "-p", "-m", "700", "--", root.folder]"#));
    assert!(glow.contains(r#"["mkdir", "-p", "-m", "700", "--", root.folder]"#));
    assert!(glow.contains("lastQuestionId"));
    assert!(widget.contains(r#"["wl-copy", "--", reach.link]"#));
    assert!(widget.contains(r#"["ghost", "answer", "-q", "--id", cleanId, "--", cleanVal]"#));
    assert!(widget.contains(r#"["ghost", "answer", "-q", "--", cleanVal]"#));
    assert!(widget.contains(r#"cmd.push("--pick=" + cleanVal)"#));
    assert!(widget.contains(r#"choosing.command = ["ghost", "model", "-q", "--", cleanId]"#));
    assert!(widget.contains(r#"choosing.command = ["ghost", "model", "-q", "default"]"#));
    assert!(widget.contains(r#"choosing.command = ["ghost", "model", "-q", "local"]"#));
    assert!(widget.contains(r#"choosing.command = ["ghost", "model", "-q", "agy"]"#));
    assert!(widget.contains(r#"choosing.command = ["ghost", "model", "-q", "claude"]"#));
    assert!(widget.contains(r#"choosing.command = ["ghost", "model", "-q", "codex"]"#));
    assert!(widget.contains(r#"ordering.command = ["ghost", "model", "order", "-q"].concat(order)"#));
    assert!(widget.contains(r#"ordering.command = ["ghost", "model", "order", "-q", "default"]"#));
    assert!(widget.contains(r#"choosingDecision.command = ["ghost", "decide", "model", "-q", "--", cleanProvider + "/" + cleanModel]"#));
    assert!(widget.contains(r#"choosingDecision.command = ["ghost", "decide", "model", "-q", "local"]"#));
    assert!(widget.contains(r#"signingIn.command = ["omarchy-launch-floating-terminal-with-presentation", "ghost setup"]"#));
    assert!(widget.contains(r#"signingIn.command = ["omarchy-launch-floating-terminal-with-presentation", "ghost setup --local"]"#));
    assert!(widget.contains(r#"signingIn.command = ["omarchy-launch-floating-terminal-with-presentation", "ghost setup --decision local"]"#));
    assert!(widget.contains(r#"signingIn.command = ["omarchy-launch-floating-terminal-with-presentation", "ghost account add --api"]"#));
    assert!(card.contains("card.widget.accounts") && card.contains("card.widget.addApiAccount()"));
    assert!(card.contains("card.needsLocalSetup") && card.contains("card.widget.setupLocal()"));
    assert!(card.contains("card.widget.setupDecisionLocal()") && card.contains("card.widget.runSetup()"));
    assert!(widget.contains(r#"launchingBar.command = ["ghost-bar", "--lane", clean]"#));
    assert!(widget.contains(r#"launchingBar.command = ["ghost-bar", "--new"]"#));
    assert!(widget.contains("function openQuestionLane()") && card.contains("card.widget.openQuestionLane()"));
    assert!(widget.contains("pendingCloses") && widget.contains("root.refreshConversation(true)"));
    assert!(widget.contains("lanesRev") && widget.contains("questionLane") && widget.contains("questionTitle"));
    assert!(!widget.contains("for-you") && !widget.contains("forYouDot") && !widget.contains("ghost\", \"inbox\""));
    assert!(!card.contains("Qt.LeftButton | Qt.RightButton"));
    assert!(widget.contains("conversationUrgent"));
    assert!(!widget.contains("Commons.Color.accent"));
    assert!(card.contains("card.widget.workingLanes") && card.contains("card.widget.stopLane"));
    assert!(card.contains("card.widget.openLanes") && card.contains("card.widget.openLane"));
    // Right-click settings card (`!card.compact`) excludes conversation activity already shown on left-click/hover.
    assert!(card.contains("visible: card.compact && card.widget.questionText !== \"\""));
    assert!(card.contains("visible: card.compact && card.showWorkingSection"));
    assert!(card.contains("visible: card.compact && card.widget.openLanes.length > 0"));
    assert!(card.contains("card.widget.closeLane") && !card.contains("card.widget.handoffLane") && !card.contains("card.handoff"));
    assert!(widget.contains(r#"stopping.command = ["ghost", "stop", "-q", "--lane", clean]"#));
    assert!(widget.contains(r#"laneAction.command = ["ghost", "lane", "close", "-q", "--", clean]"#));
    assert!(!widget.contains("handoffLane") && !widget.contains("ghost\", \"lane\", \"handoff"));
    assert!(card.contains("card.widget.questionDrafts") && card.contains("card.widget.openDraft(draftRow.modelData.app, draftRow.modelData.id)"));
    assert!(widget.contains("formatQuestionContext(typeof a.questionSaid === \"string\" ? a.questionSaid : (a.said || \"\"))"));
    assert!(card.contains("id: optionCol") && card.contains("maximumLineCount: 4"));
    assert!(widget.contains(r#"/^[A-Za-z0-9@~][A-Za-z0-9._:@\/~-]{0,159}$/.test(id)"#));
    assert!(widget.contains(r#"/^[A-Za-z0-9][A-Za-z0-9._:@-]{0,63}$/.test(provider)"#));
    // No silent cutoffs on ask_question options, unread replies, drafts, or model pickers.
    assert!(!widget.contains("optionsShown"));
    assert!(!widget.contains("rows.length < 6"));
    assert!(!widget.contains("draftsForQuestion.length < 8"));
    assert!(!widget.contains("kept.length < 200") && !widget.contains("kept.length < 400"));
    // Untrusted runtime state.json and CLI JSON stdout are byte-capped and prototype-safe before parsing.
    assert!(widget.contains("readonly property int maxStateBytes:") && widget.contains("readonly property int maxJsonBytes:"));
    assert!(widget.contains("raw.length > root.maxStateBytes") && widget.contains("raw.length > root.maxJsonBytes"));
    assert!(widget.contains("Object.create(null)") && widget.contains("!Array.isArray(value)"));
    assert!(glow.contains("readonly property int maxStateBytes:") && glow.contains("raw.length <= root.maxStateBytes"));
    assert!(glow.contains("Array.isArray(said)") && glow.contains("!Array.isArray(said.question)"));
    // What the ghost is doing reaches the bar's own tooltip, which the widget cannot make plain: angle brackets are neutralized.
    assert!(widget.contains(r#"["ghost", "status", "--conversation", "--json"]"#));
    assert!(widget.contains("root.unmarked(root.doing)"));
    assert!(widget.contains(r#".replace(/</g, "\u2039").replace(/>/g, "\u203a")"#));
    assert_eq!(widget.matches("tooltipText:").count(), 1);
}
