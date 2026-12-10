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

/// The string keys a file asks its translations for: the first argument of each `.t("…")`.
fn asked(source: &str) -> Vec<String> {
    source.split(".t(\"").skip(1).filter_map(|rest| rest.split('"').next()).map(str::to_string).collect()
}

#[test]
fn the_manifest_names_the_widget_and_every_string_it_asks_for_is_shipped() {
    let manifest: Value = serde_json::from_str(&read("manifest.json")).unwrap();
    assert_eq!(manifest["id"], "ferdousbhai.ghost");
    assert_eq!(manifest["kinds"], serde_json::json!(["service", "bar-widget"]));
    // The service is the ring of light that says the ghost is ready; it draws no words.
    assert!(read(manifest["entryPoints"]["service"].as_str().unwrap()).contains("ghost-ready"));
    let widget = manifest["entryPoints"]["barWidget"].as_str().unwrap();
    let (widget, card) = (read(widget), read("Card.qml"));
    let strings: Value = serde_json::from_str(&read("i18n/en.json")).unwrap();
    let strings = strings.as_object().unwrap();
    let mut wanted: Vec<String> = asked(&widget).into_iter().chain(asked(&card)).collect();
    // Keys made from how the ghost stands, as Widget.qml's `state_` names it.
    wanted.retain(|key| key != "state.");
    wanted.extend(["away", "idle", "working", "asking", "unread"].map(|state| format!("state.{state}")));
    assert!(wanted.len() > 15, "{wanted:?}");
    for key in &wanted {
        assert!(strings.get(key).is_some_and(Value::is_string), "i18n/en.json has no {key:?}");
    }
    // And nothing is shipped that nothing asks for.
    for key in strings.keys() {
        let named = format!("\"{key}\"");
        assert!(wanted.contains(key) || widget.contains(&named) || card.contains(&named), "nothing asks for {key:?}");
    }
}

#[test]
fn no_text_the_widget_draws_is_read_as_markup() {
    // The ghost's question is the model's words, and its name the owner's: every text is the card's own Plain,
    // which is plain by definition, and nothing binds a bare Text.
    let card = read("Card.qml");
    assert!(card.contains("component Plain: Text {\n    textFormat: Text.PlainText"));
    assert_eq!(card.matches(" Text {").count(), 1, "a Text beside the Plain component");
    assert!(!read("Widget.qml").contains(" Text {"));
    // No word the model or a file wrote is part of a shell's line: each is its own argument.
    let widget = read("Widget.qml");
    assert!(widget.contains(r#"saying.command = ["ghost", "say", "-q", String(label)]"#));
    assert!(!widget.contains("sh\", \"-c"));
    // What arrived is read with one fixed command, and no word of an item is ever part of one.
    assert!(widget.contains(r#"command: ["ghost", "inbox", "--json"]"#));
    assert!(!widget.contains("item.line]") && !widget.contains("item.from]") && !widget.contains("arrived["));
    // What the ghost is doing reaches the bar's own tooltip, which the widget cannot make plain: no angle bracket
    // of it does, so nothing in it is a tag.
    assert!(widget.contains(r#"return String(text).replace(/</g, "\u2039").replace(/>/g, "\u203a")"#));
    assert!(widget.contains("root.unmarked(root.doing)"));
    assert_eq!(widget.matches("tooltipText:").count(), 1);
    // A model's name is pi's, read from a command's output: only letters, digits and a few signs are kept, and the
    // one chosen is one argument of `ghost model`.
    assert!(widget.contains(r#"choosing.command = ["ghost", "model", "-q", String(provider) + "/" + String(model)]"#));
    assert!(widget.contains(r#"choosing.command = ["ghost", "model", "-q", "local"]"#));
    assert!(widget.contains(r#"/^[A-Za-z0-9._:@-]{1,64}$/.test(provider)"#));
    // Provider sign-in and sign-out validate the provider name strictly before launching the floating terminal or CLI.
    assert!(widget.contains(r#"command: ["ghost", "model", "providers", "--json"]"#));
    assert!(widget.contains(r#"if (!/^[A-Za-z0-9._-]{1,64}$/.test(clean)) return"#));
    assert!(widget.contains(r#"loggingIn.command = ["omarchy-launch-floating-terminal-with-presentation", "ghost", "model", "login", clean]"#));
    assert!(widget.contains(r#"loggingOut.command = ["ghost", "model", "logout", "-q", clean]"#));
    // The Model section is always shown while ghostd runs (including Local, + Add provider, and sign-out).
    assert!(!card.contains("card.widget.providers.length > 0"));
    assert!(card.contains(r#"card.words.t("card.model.local")"#));
    assert!(card.contains(r#"card.words.t("card.provider.add")"#));
    assert!(card.contains(r#"card.words.t("card.signout")"#));
    // Restart uses systemd's own fixed command, with no shell or dynamic arguments.
    assert!(widget.contains(r#"command: ["systemctl", "--user", "restart", "ghostd.service"]"#));
    assert!(card.contains("visible: card.widget.restartNeeded") && card.contains("visible: !card.widget.running"));
}
