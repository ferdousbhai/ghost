//! The bar: a prompt near the bottom of the screen and, above it, what the owner asked with the whole of what the
//! ghost answers, over whatever else is on screen. Nothing of it stays: the prompt goes when a question is sent,
//! the answer when the owner presses Escape or clicks off it, and summoning the bar brings the prompt back.
//!
//! It is a layer-shell surface where the compositor has them, and a plain undecorated window where it has not
//! (scripted QA's broadway display). Text is typed into it by whatever types into the focused field, so Omarchy's
//! dictation fills it as it fills any other; where the machine has dictation, the prompt footer shows a microphone
//! whose tooltip names the key that starts it.

use std::{
    cell::{Cell, RefCell},
    ffi::OsStr,
    rc::Rc,
    sync::mpsc::TryRecvError,
    time::Duration,
};

use ghostd::{
    abort::Abort,
    ghosts::{Ghost, GhostAddress, Tailnet},
};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use omui::gtk::{self, accessible::Property, gdk, gio, glib, prelude::*};
use serde_json::{Value, json};

use crate::{api, dictation, md};

const WIDTH: i32 = 760;
/// What the empty prompt says: to chat, and, under the ghost's open question, that an answer can be typed instead of
/// chosen (the last row of Claude Code's own question).
const ASK: &str = "Chat with your ghost";
const ANSWER: &str = "Type something";
/// What a machine with no model of its own is told: while its owner's other machines are asked for a ghost, over
/// the ones found, and, with none, what is missing and how to get one.
const NO_MODEL: &str = "No agent on this machine";
const HOW: &str = "Install `agy` here, or turn Tailscale Serve on where your ghost is (`ghost status` there says how).";

/// The one line over what the tailnet came to: the ghosts to choose from, or why there is none.
fn offering(found: &Result<Vec<Ghost>, Tailnet>) -> String {
    match found {
        Ok(ghosts) if ghosts.is_empty() => format!("{NO_MODEL}, and no ghost found on your tailnet. {HOW}"),
        Ok(_) => format!("{NO_MODEL}. Use the ghost on:"),
        Err(problem) => format!("{NO_MODEL}, and {}, so no ghost on another can be looked for. {HOW}", problem.clause()),
    }
}

/// `ASK`, naming the machine when the ghost is on another: its commands run there, not here.
fn asking(machine: Option<&str>) -> String {
    machine.map_or_else(|| ASK.to_string(), |machine| format!("{ASK} on {machine}"))
}
/// The model that answers (`GET /api/ghost`), as the prompt footer names it: its name without its provider, and a
/// cloud before one that is not on the machine, since what is typed then leaves it.
fn model_named(ghost: &Value) -> String {
    let name = ghost["model"]["name"].as_str().unwrap_or_default();
    let name = name.rsplit('/').next().unwrap_or_default();
    if !name.is_empty() && ghost["model"]["where"] == "cloud" { format!("{CLOUD} {name}") } else { name.to_string() }
}
/// Omarchy's glyph for a cloud, and for a ghost.
const CLOUD: &str = "\u{f0163}";
const GHOST: &str = "\u{f02a0}";
/// A failure as its sentence. A provider's reply kept whole (`400 {"error":{"message":"…"}}`), as earlier turns
/// kept it, is its message.
fn plain(error: &str) -> String {
    let reply = error.find('{').and_then(|at| serde_json::from_str::<Value>(&error[at..]).ok()).unwrap_or(Value::Null);
    reply["error"]["message"].as_str().or(reply["message"].as_str()).map_or_else(|| error.to_string(), str::to_string)
}
/// The panel's horizontal border and padding on both sides (`.bar-panel` in style.css: `padding: 18px 24px`).
const PANEL_INSET_X: i32 = 2 * (1 + 24);
/// Horizontal padding of `.bar-root` (`padding: 28px` in style.css).
const ROOT_PAD_X: i32 = 2 * 28;
/// Vertical chrome taken by `.bar-root` padding, spacing between panel and prompt, top breathing room,
/// `.bar-panel` border+padding, and spacing between its children.
const ROOT_PAD_Y: i32 = 2 * 28;
const ROOT_GAP: i32 = 10;
const TOP_GAP: i32 = 16;
const PANEL_CHROME_Y: i32 = 2 * (1 + 18);
const PANEL_GAP: i32 = 8;
/// Maximum height for the echoed prompt before it scrolls (~3–4 lines).
const ASKED_MAX: i32 = 84;
/// Minimum height reserved for the answer scroll area alongside options/cards.
const MIN_SCROLL: i32 = 96;
/// Where the prompt's lower edge is, as a share of the screen's height from its bottom. Omarchy's dictation shows
/// what it hears at 85% of the way down, so the prompt sits just above that and neither covers the other.
const RAISED: f64 = 0.16;
/// As much of the screen's height as an answer takes before it scrolls.
const TALLEST: f64 = 0.55;
/// As many of a question's answers as have a number key.
const NUMBERED: usize = 9;
/// The most messages the daemon hands over in one page of the transcript.
const PAGE: u64 = 2000;

/// Maximum heights `(sources_cap, options_cap, scroll_cap)` for the scrollable sections so `panel` + `prompt`
/// never overflow the monitor height and push the `"Type something"` prompt off the bottom of the screen.
fn panel_heights(
    screen_h: i32,
    layer: bool,
    prompt_h: i32,
    fixed_h: i32,
    sources_natural_h: i32,
    options_natural_h: i32,
    scroll_visible: bool,
) -> (i32, i32, i32) {
    let margin_bottom = if layer { (f64::from(screen_h) * RAISED) as i32 } else { 0 };
    let prompt_space = if prompt_h > 0 { prompt_h + ROOT_GAP } else { 0 };
    let panel_budget = (screen_h - margin_bottom - ROOT_PAD_Y - TOP_GAP - prompt_space).max(200);
    let tallest = ((f64::from(screen_h) * TALLEST) as i32).max(MIN_SCROLL);
    let remaining = (panel_budget - fixed_h).max(MIN_SCROLL);
    let scroll_min = if scroll_visible { MIN_SCROLL } else { 0 };
    let options_min = if options_natural_h > 0 { MIN_SCROLL.min(options_natural_h) } else { 0 };
    let sources_max = (remaining - scroll_min - options_min).max(64);
    let sources_cap = if options_natural_h > 0 { ((panel_budget * 26) / 100).max(64) } else { ((panel_budget * 40) / 100).max(140) }.min(sources_max);
    let sources_h = sources_natural_h.min(sources_cap);
    let after_sources = (remaining - sources_h).max(MIN_SCROLL);
    let options_cap = if scroll_visible {
        let half = ((panel_budget * 52) / 100).max(120);
        (after_sources - MIN_SCROLL).clamp(96, half)
    } else {
        after_sources
    };
    let options_h = options_natural_h.min(options_cap);
    let scroll_cap = (after_sources - options_h).clamp(MIN_SCROLL, tallest);
    (sources_cap, options_cap, scroll_cap)
}

/// One exchange of the conversation: what the owner asked, and all the ghost said to it.
#[derive(Clone, Debug, PartialEq)]
struct Exchange {
    asked: String,
    said: String,
    /// The turn ended in a failure, which is the last of what it said.
    failed: bool,
    /// What the ghost looked at for it: the cards under the answer, and how many more it looked at.
    sources: Vec<Card>,
    /// What else it looked at, folded under the cards.
    also: Vec<Card>,
}

/// One item the ghost looked at (`sources` in the transcript and the turn's stream), as its card shows it.
#[derive(Clone, Debug, PartialEq)]
struct Card {
    app: String,
    id: String,
    title: String,
    /// Who it is from or where it is, and when it is of, as one line.
    about: String,
    text: String,
}

/// The cards a `sources` part or event holds, and how many more items it says the ghost looked at.
fn cards_of(sources: &Value) -> (Vec<Card>, Vec<Card>) {
    let words = |source: &Value, key: &str| source[key].as_str().unwrap_or_default().to_string();
    let cards = |key: &str| -> Vec<Card> {
        sources[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|source| source["title"].is_string() && source["app"].is_string())
            .map(|source| {
                let day =
                    source["at"].as_i64().and_then(|at| glib::DateTime::from_unix_local(at / 1000).ok()).and_then(|at| at.format("%-e %b %Y").ok());
                let about: Vec<String> =
                    [source["from"].as_str().map(str::to_string), day.map(|day| day.to_string())].into_iter().flatten().collect();
                Card {
                    app: words(source, "app"),
                    id: words(source, "id"),
                    title: words(source, "title"),
                    about: about.join(" · "),
                    text: words(source, "text"),
                }
            })
            .collect()
    };
    (cards("cited"), cards("also"))
}

/// What a click on a card opens.
#[derive(Debug, PartialEq)]
enum Open {
    /// A file, in the owner's program for it.
    File(String),
    /// An app's item, by `<app> open <id>`.
    Item(String, String),
}

/// The apps whose `open` command takes one of their items and shows it in their window. `icloud`'s item is
/// `<app>:<id>`, which `icloud open` takes whole.
const OPENS: [&str; 6] = ["cloudmail", "icloud", "lastbook", "sigcli", "tgcli", "wacli"];

/// What a card opens: a file of the owner's (Recall's item is a file too), or its app's item where the app has a
/// command for that. Nothing for a ghost on another machine, whose files and windows are not here.
fn here(card: &Card) -> Option<Open> {
    match card.app.as_str() {
        "files" | "recall" if card.id.starts_with('/') => Some(Open::File(gtk::gio::File::for_path(&card.id).uri().to_string())),
        // An id is the command's one argument, never empty or a flag of it.
        app if OPENS.contains(&app) && !card.id.is_empty() && !card.id.starts_with('-') => Some(Open::Item(card.app.clone(), card.id.clone())),
        _ => None,
    }
}

/// Omarchy's glyph for the kind of thing a card's item is: its app's, or for `icloud` that of the app before the
/// colon of its id, else iCloud's own.
fn glyph(card: &Card) -> &'static str {
    if card.app == "icloud" {
        return match card.id.split(':').next().unwrap_or_default() {
            "mail" => "\u{f01f0}",
            "calendar" => "\u{f0b66}",
            "contacts" => "\u{f0013}",
            "notes" => "\u{f039b}",
            "reminders" => "\u{f009c}",
            "photos" => "\u{f0976}",
            "drive" => "\u{f09ee}",
            "findmy" => "\u{f034e}",
            _ => CLOUD,
        };
    }
    match card.app.as_str() {
        "files" => "\u{f09ee}",
        "cloudmail" => "\u{f01f0}",
        "wacli" | "tgcli" | "sigcli" => "\u{f0365}",
        "lastbook" => "\u{f14f7}",
        _ => "\u{f0349}",
    }
}

pub struct Bar {
    window: gtk::ApplicationWindow,
    layout: fixed_width::FixedWidthLayout,
    panel: gtk::Box,
    asked_scroll: gtk::ScrolledWindow,
    asked: gtk::Label,
    scroll: gtk::ScrolledWindow,
    said: gtk::Box,
    /// Rendered Markdown blocks currently in `said`, for incremental updates during streaming.
    blocks: RefCell<Vec<md::Block>>,
    status: gtk::Label,
    /// The cards under the answer: what the ghost looked at for it.
    sources_scroll: gtk::ScrolledWindow,
    sources: gtk::Box,
    options_scroll: gtk::ScrolledWindow,
    options: gtk::Box,
    /// Quiet bottom row of the answer panel: turn counter on the left, copy button on the right.
    panel_footer: gtk::CenterBox,
    turn_counter: gtk::Label,
    copy_button: gtk::Button,
    copied_gen: Cell<u64>,
    prompt: gtk::Box,
    prompt_meta: gtk::CenterBox,
    entry: gtk::Entry,
    /// The dictation button in the prompt footer, when dictation is installed (its tooltip holds the Hyprland key).
    microphone: Option<gtk::Button>,
    /// The one contextual key cue in the prompt footer, when something non-obvious applies.
    hints: gtk::Label,
    /// The rows under what is on screen, and the one the arrow keys are on, which Enter gives: the answers the
    /// ghost's open question offers, or the machines whose ghost this one can use.
    offered: RefCell<Vec<String>>,
    choice: Cell<usize>,
    /// Where each row's ghost is, while the rows are machines; empty while they are a question's answers.
    machines: RefCell<Vec<GhostAddress>>,
    /// The machine the configured ghost lives on (`None` for this machine), cached off the GTK main thread.
    machine: RefCell<Option<String>>,
    /// The conversation so far, as the log has it.
    exchanges: RefCell<Vec<Exchange>>,
    /// The exchange on screen while the owner is looking back; none at the conversation's end.
    at: Cell<Option<usize>>,
    /// What the ghost has said in the turn on screen, as Markdown.
    text: RefCell<String>,
    /// Said since the answer was last drawn.
    dirty: Cell<bool>,
    /// The turn this bar is reading, and what ends the reading.
    live: RefCell<Option<Abort>>,
    /// Whether the window is currently hidden (drives the arrival fade even when omui's activate handler runs first).
    hidden: Cell<bool>,
    /// The answer on screen ended while the owner could see it: putting the bar away puts it away for good.
    seen: Cell<bool>,
    /// Counts each time the bar is shown or sent away, so a fade that was overtaken leaves the bar alone.
    shown: Cell<u64>,
    /// Counts each `settle()` request so an older response cannot overwrite a newer state.
    settle_gen: Cell<u64>,
    /// In-flight guards against rapid double-click / double-Enter on async actions.
    busy_use: Cell<bool>,
    busy_follow_up: Cell<bool>,
    /// The ghost at the prompt's head, which takes the colour of what it is doing.
    ghost: gtk::Label,
    /// The model that answers, in the prompt footer.
    model: gtk::Label,
    /// What the bar shrinks to when put away mid-turn: the ghost, in the colour of what it is doing, the
    /// words for that, and a button that sends it off the screen.
    capsule: gtk::Box,
    capsule_ghost: gtk::Label,
    doing: gtk::Label,
    /// The bar is its capsule: it has no keyboard, and only the capsule takes the pointer.
    away: Cell<bool>,
    /// The exchange on screen ended in a failure.
    failed: Cell<bool>,
    /// What the answer on screen is, as Markdown: what Copy and Ctrl+Shift+C copy.
    copyable: RefCell<String>,
}

/// How long a capsule that says the ghost stopped stays on the screen.
const DONE_FOR: Duration = Duration::from_secs(4);
/// How long the Copy button shows a check mark after copying an answer.
const COPIED_FOR: Duration = Duration::from_millis(1500);

/// The one contextual key cue in the prompt footer: only what is non-obvious and applies right now.
fn prompt_hint(live: bool, options_visible: bool, turns: usize, at: Option<usize>) -> &'static str {
    if live {
        "Ctrl+C stop"
    } else if !options_visible && at.is_none() && turns > 0 {
        "↑ earlier"
    } else {
        ""
    }
}

/// The turn counter shown in the answer panel footer while stepping through earlier turns (`1 / 3`).
fn turn_counter(at: Option<usize>, turns: usize) -> String {
    match at {
        Some(at) if turns > 0 => format!("{} / {turns}", at + 1),
        _ => String::new(),
    }
}

/// Tooltip for the dictation button: names the Hyprland shortcut when known, plain `"Dictate"` otherwise.
fn dictate_tooltip(keys: Option<&[String]>) -> String {
    match keys.filter(|keys| !keys.is_empty()) {
        Some(keys) => format!("Dictate ({})", keys.join("+")),
        None => "Dictate".to_string(),
    }
}

/// How long the bar takes to come onto the screen.
const ARRIVE: Duration = Duration::from_millis(140);

/// The transcript (`GET /api/conversation/transcript`) as exchanges: all the ghost said, under what it answered.
/// Its reasoning, its commands and what they printed are `ghost show`'s to list.
fn exchanges_of(transcript: &Value) -> Vec<Exchange> {
    let mut exchanges: Vec<Exchange> = Vec::new();
    for message in transcript["messages"].as_array().into_iter().flatten() {
        let parts = message["content"].as_array().into_iter().flatten();
        match message["role"].as_str() {
            Some("user") => {
                let asked = parts.filter_map(|part| part["text"].as_str()).collect::<Vec<_>>().join(" ").trim().to_string();
                exchanges.push(Exchange { asked, said: String::new(), failed: false, sources: Vec::new(), also: Vec::new() });
            }
            // A handoff is the ghost's own housekeeping, said to no one.
            Some("assistant") if message["content"].as_array().is_some_and(|parts| parts.iter().any(|part| part["type"] == "handoff")) => {}
            Some("assistant") => {
                let mut said: Vec<&str> =
                    parts.filter(|part| part["type"] == "text").filter_map(|part| part["text"].as_str()).map(str::trim).collect();
                let failure = message["errorMessage"].as_str().map(plain);
                said.extend(failure.as_deref());
                said.retain(|text| !text.is_empty());
                let joined = said.join("\n\n");
                if !joined.is_empty() {
                    match exchanges.last_mut() {
                        Some(exchange) if exchange.said.is_empty() => exchange.said = joined,
                        Some(exchange) => exchange.said = format!("{}\n\n{joined}", exchange.said),
                        None => exchanges.push(Exchange { asked: String::new(), said: joined, failed: false, sources: Vec::new(), also: Vec::new() }),
                    }
                }
                if let Some(exchange) = exchanges.last_mut() {
                    exchange.failed = failure.is_some();
                    // The last pass's own: what the answer on screen came from.
                    if let Some(sources) = message["content"].as_array().and_then(|parts| parts.iter().rfind(|part| part["type"] == "sources")) {
                        (exchange.sources, exchange.also) = cards_of(sources);
                    }
                }
            }
            _ => {}
        }
    }
    exchanges.retain(|exchange| !exchange.said.is_empty());
    exchanges
}

/// What the ghost said in asking, without the answers it offers: the daemon writes them under the question, numbered,
/// for the clients that have nothing else to show them with, and the bar shows them as buttons.
fn without_answers<'a>(said: &'a str, offered: &[Offered]) -> &'a str {
    let numbered: Vec<String> = offered
        .iter()
        .enumerate()
        .map(|(index, (label, description))| match description {
            Some(description) => format!("{}. {label}: {description}", index + 1),
            None => format!("{}. {label}", index + 1),
        })
        .collect();
    said.trim_end().strip_suffix(&numbered.join("\n")).map_or(said, str::trim_end)
}

/// An answer the ghost's question offers (`question.options` of `GET /api/conversation`): its label, which is what
/// choosing it says, and what choosing it means.
type Offered = (String, Option<String>);

/// A running call as the bar shows it: its description (what the model says
/// it does, in plain words), or else `$` and its command's first line.
fn call_shown(event: &Value) -> String {
    let line =
        |key: &str| event["arguments"][key].as_str().and_then(|text| text.trim().lines().next()).map(str::trim).filter(|line| !line.is_empty());
    match (line("description"), line("command")) {
        (Some(description), _) => description.to_string(),
        (None, Some(command)) => format!("$ {command}"),
        (None, None) if event["toolName"] == "question" => "Asking you".to_string(),
        (None, None) => "Running…".to_string(),
    }
}

fn offered_by(conversation: &Value) -> Vec<Offered> {
    let text = |value: &Value| value.as_str().map(str::trim).filter(|text| !text.is_empty()).map(String::from);
    conversation["question"]["options"]
        .as_array()
        .map(|options| options.iter().filter_map(|option| Some((text(&option["label"])?, text(&option["description"])))).collect())
        .unwrap_or_default()
}

fn line(class: &str) -> gtk::Label {
    let label = gtk::Label::builder().css_classes([class]).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).xalign(0.0).build();
    label.set_visible(false);
    label
}

fn scrolled(child: &impl IsA<gtk::Widget>, bind_visible: bool) -> gtk::ScrolledWindow {
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .focusable(false)
        .child(child)
        .visible(false)
        .build();
    if bind_visible {
        child.bind_property("visible", &scroller, "visible").sync_create().build();
    }
    scroller
}

/// The size of the screen the bar is on: its surface's monitor once it has one, and the first monitor before.
fn screen(window: &gtk::ApplicationWindow) -> (i32, i32) {
    let display = gdk::Display::default();
    let own = window.surface().and_then(|surface| display.as_ref().and_then(|display| display.monitor_at_surface(&surface)));
    let monitor = own.or_else(|| display.and_then(|display| display.monitors().item(0)).and_downcast::<gdk::Monitor>());
    monitor.map(|monitor| (monitor.geometry().width(), monitor.geometry().height())).unwrap_or((1920, 1080))
}

/// The bar's width: `WIDTH`, or what a narrower screen has room for.
fn width(window: &gtk::ApplicationWindow) -> i32 {
    WIDTH.min((screen(window).0 - 2 * 16).max(200))
}

/// Horizontal lock width and vertical wrap width for `FixedWidthLayout`: holds the bar strictly to `cap`
/// (even inside a full-screen 1920px+ layer-shell window) while never allocating less than `child_min`.
fn clamped_widths(cap: i32, child_min: i32, for_size: i32) -> (i32, i32) {
    let w = cap.max(child_min);
    let avail = if for_size > 0 { for_size.min(w).max(child_min) } else { w };
    (w, avail)
}

/// Layout manager that holds a single child at an exact horizontal width (`WIDTH`, or monitor-clamped) so a
/// centered box inside a full-screen layer-shell overlay never jumps wider as wrapped text, code blocks, or
/// prompt hints grow and shrink.
mod fixed_width {
    use super::clamped_widths;
    use omui::gtk::{self, glib, prelude::*, subclass::prelude::*};
    use std::cell::Cell;

    mod imp {
        use super::*;

        #[derive(Default)]
        pub struct FixedWidthLayout {
            pub width: Cell<i32>,
        }

        #[glib::object_subclass]
        impl ObjectSubclass for FixedWidthLayout {
            const NAME: &'static str = "GhostBarFixedWidthLayout";
            type Type = super::FixedWidthLayout;
            type ParentType = gtk::LayoutManager;
        }

        impl ObjectImpl for FixedWidthLayout {}

        impl LayoutManagerImpl for FixedWidthLayout {
            fn request_mode(&self, _widget: &gtk::Widget) -> gtk::SizeRequestMode {
                gtk::SizeRequestMode::HeightForWidth
            }

            fn measure(&self, widget: &gtk::Widget, orientation: gtk::Orientation, for_size: i32) -> (i32, i32, i32, i32) {
                let Some(inner) = widget.first_child() else { return (0, 0, -1, -1) };
                let (min_w, _, _, _) = inner.measure(gtk::Orientation::Horizontal, -1);
                let (w, avail) = clamped_widths(self.width.get(), min_w, for_size);
                match orientation {
                    gtk::Orientation::Horizontal => (w, w, -1, -1),
                    gtk::Orientation::Vertical => inner.measure(gtk::Orientation::Vertical, avail),
                    _ => (0, 0, -1, -1),
                }
            }

            fn allocate(&self, widget: &gtk::Widget, width: i32, height: i32, baseline: i32) {
                if let Some(inner) = widget.first_child() {
                    inner.allocate(width, height, baseline, None);
                }
            }
        }
    }

    glib::wrapper! {
        pub struct FixedWidthLayout(ObjectSubclass<imp::FixedWidthLayout>)
            @extends gtk::LayoutManager;
    }

    impl FixedWidthLayout {
        pub fn new(width: i32) -> Self {
            let layout: Self = glib::Object::new();
            layout.set_width(width);
            layout
        }

        pub fn set_width(&self, width: i32) {
            if self.imp().width.replace(width) != width {
                self.layout_changed();
            }
        }
    }
}

fn fixed_width_frame(child: &impl IsA<gtk::Widget>, layout: &fixed_width::FixedWidthLayout) -> gtk::Box {
    let frame = gtk::Box::new(gtk::Orientation::Vertical, 0);
    frame.set_halign(gtk::Align::Center);
    frame.set_valign(gtk::Align::End);
    frame.set_focusable(true);
    frame.set_layout_manager(Some(layout.clone()));
    frame.append(child);
    frame
}

/// The surface: nothing of a window, above everything else. On a layer shell it is the whole screen, clear but for
/// the bar near its bottom edge, so a click anywhere off the bar reaches it and puts the bar away; and it has the
/// keyboard for as long as it is on screen, whatever else appears there (dictation's indicator does).
fn surface(app: &gtk::Application) -> gtk::ApplicationWindow {
    let window = gtk::ApplicationWindow::builder().application(app).title("Ghost").decorated(false).default_width(WIDTH).build();
    window.add_css_class("bar-window");
    // Asked of a Wayland display alone: the library logs a critical on any other.
    let wayland = gdk::Display::default().is_some_and(|display| display.type_().name() == "GdkWaylandDisplay");
    if wayland && gtk4_layer_shell::is_supported() {
        window.init_layer_shell();
        window.set_namespace(Some("ghost"));
        window.set_layer(Layer::Overlay);
        for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            window.set_anchor(edge, true);
        }
        window.set_keyboard_mode(KeyboardMode::Exclusive);
    }
    window
}

impl Bar {
    pub fn build(app: &gtk::Application) {
        let window = surface(app);
        let layout = fixed_width::FixedWidthLayout::new(WIDTH);
        let root = gtk::Box::new(gtk::Orientation::Vertical, 10);
        root.add_css_class("bar-root");
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 8);
        panel.add_css_class("bar-panel");
        panel.set_visible(false);
        let (asked, status) = (line("bar-asked"), line("bar-status"));
        let asked_scroll = scrolled(&asked, true);
        asked_scroll.set_max_content_height(ASKED_MAX);
        let said = gtk::Box::new(gtk::Orientation::Vertical, 6);
        said.add_css_class("bar-said");
        let scroll = scrolled(&said, false);
        let options = gtk::Box::new(gtk::Orientation::Vertical, 4);
        options.add_css_class("bar-options");
        options.set_visible(false);
        let options_scroll = scrolled(&options, true);
        panel.append(&asked_scroll);
        panel.append(&scroll);
        let sources = gtk::Box::new(gtk::Orientation::Vertical, 4);
        sources.add_css_class("bar-sources");
        sources.set_visible(false);
        let sources_scroll = scrolled(&sources, true);
        panel.append(&sources_scroll);
        panel.append(&status);
        panel.append(&options_scroll);
        // Quiet panel footer: turn counter on the left while stepping through history, copy button on the right.
        let panel_footer = gtk::CenterBox::builder().css_classes(["bar-panel-footer"]).visible(false).build();
        let turn_counter = gtk::Label::builder()
            .css_classes(["bar-panel-meta"])
            .single_line_mode(true)
            .xalign(0.0)
            .valign(gtk::Align::Center)
            .tooltip_text("↑↓ Previous or next turn")
            .visible(false)
            .build();
        let copy_button = gtk::Button::from_icon_name(omui::icons::name::COPY);
        copy_button.add_css_class("bar-panel-action");
        copy_button.set_focus_on_click(false);
        copy_button.set_valign(gtk::Align::Center);
        copy_button.set_tooltip_text(Some("Copy (Ctrl+Shift+C)"));
        copy_button.update_property(&[Property::Label("Copy")]);
        copy_button.set_visible(false);
        panel_footer.set_start_widget(Some(&turn_counter));
        panel_footer.set_end_widget(Some(&copy_button));
        panel.append(&panel_footer);
        // The prompt: two-row composer card so the text entry always has the full width, over a quiet metadata row.
        let initial_machine = api::machine();
        let entry = gtk::Entry::builder().placeholder_text(asking(initial_machine.as_deref())).width_chars(12).hexpand(true).build();
        let prompt = gtk::Box::new(gtk::Orientation::Vertical, 8);
        prompt.add_css_class("bar-entry");
        let input = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        input.add_css_class("bar-input");
        // The ghost at the prompt's head: Omarchy's own glyph for it, as the desktop's widget draws it.
        let ghost = gtk::Label::builder().label(GHOST).css_classes(["bar-ghost"]).build();
        ghost.set_accessible_role(gtk::AccessibleRole::Presentation);
        input.append(&ghost);
        input.append(&entry);
        prompt.append(&input);
        let prompt_meta = gtk::CenterBox::builder().css_classes(["bar-meta"]).visible(false).build();
        let model = gtk::Label::builder()
            .css_classes(["bar-model"])
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .single_line_mode(true)
            .xalign(0.0)
            .valign(gtk::Align::Center)
            .visible(false)
            .build();
        let meta_end = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        meta_end.set_valign(gtk::Align::Center);
        let hints = gtk::Label::builder()
            .css_classes(["bar-hints"])
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .single_line_mode(true)
            .valign(gtk::Align::Center)
            .visible(false)
            .build();
        meta_end.append(&hints);
        let microphone = if dictation::installed() {
            let microphone = gtk::Button::from_icon_name(omui::icons::name::MICROPHONE);
            microphone.add_css_class("bar-microphone");
            microphone.set_focus_on_click(false);
            microphone.set_valign(gtk::Align::Center);
            microphone.set_tooltip_text(Some("Dictate"));
            microphone.update_property(&[Property::Label("Dictate")]);
            microphone.connect_clicked(|_| dictation::toggle());
            meta_end.append(&microphone);
            Some(microphone)
        } else {
            None
        };
        prompt_meta.set_start_widget(Some(&model));
        prompt_meta.set_end_widget(Some(&meta_end));
        prompt.append(&prompt_meta);
        entry.bind_property("visible", &prompt, "visible").sync_create().build();
        root.append(&panel);
        root.append(&prompt);
        let capsule = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        capsule.add_css_class("bar-capsule");
        capsule.set_halign(gtk::Align::Center);
        capsule.set_visible(false);
        let capsule_ghost = gtk::Label::builder().label(GHOST).css_classes(["bar-ghost"]).build();
        capsule_ghost.set_accessible_role(gtk::AccessibleRole::Presentation);
        let doing = gtk::Label::builder().css_classes(["bar-doing"]).ellipsize(gtk::pango::EllipsizeMode::End).max_width_chars(48).build();
        let dismiss = gtk::Button::builder().label("\u{d7}").css_classes(["bar-dismiss"]).focus_on_click(false).build();
        dismiss.update_property(&[Property::Label("Dismiss")]);
        capsule.append(&capsule_ghost);
        capsule.append(&doing);
        capsule.append(&dismiss);
        root.append(&capsule);
        let frame = fixed_width_frame(&root, &layout);
        window.set_child(Some(&frame));

        let bar = Rc::new(Self {
            window,
            layout,
            panel,
            asked_scroll,
            asked,
            scroll,
            said,
            blocks: RefCell::new(Vec::new()),
            status,
            sources_scroll,
            sources,
            options_scroll,
            options,
            panel_footer,
            turn_counter,
            copy_button,
            copied_gen: Cell::new(0),
            prompt,
            prompt_meta,
            entry,
            microphone,
            hints,
            offered: RefCell::new(Vec::new()),
            choice: Cell::new(0),
            machines: RefCell::new(Vec::new()),
            machine: RefCell::new(initial_machine),
            exchanges: RefCell::new(Vec::new()),
            at: Cell::new(None),
            text: RefCell::new(String::new()),
            dirty: Cell::new(false),
            live: RefCell::new(None),
            hidden: Cell::new(true),
            seen: Cell::new(false),
            shown: Cell::new(0),
            settle_gen: Cell::new(0),
            busy_use: Cell::new(false),
            busy_follow_up: Cell::new(false),
            ghost,
            model,
            capsule,
            capsule_ghost,
            doing,
            away: Cell::new(false),
            failed: Cell::new(false),
            copyable: RefCell::new(String::new()),
        });

        let this = bar.clone();
        bar.copy_button.connect_clicked(move |_| this.copy());

        // Clicking the prompt card moves off any highlighted option chip so typing (including digits) enters the prompt.
        let focus_prompt = gtk::GestureClick::new();
        let this = bar.clone();
        focus_prompt.connect_pressed(move |_, _, _, _| {
            if this.choosing() {
                this.choose(isize::MAX);
            }
            this.entry.grab_focus();
        });
        bar.prompt.add_controller(focus_prompt);

        let this = bar.clone();
        bar.entry.connect_activate(move |_| this.ask());
        // What is typed is the answer: the arrows leave the ghost's own, for the prompt under them.
        let this = bar.clone();
        bar.entry.connect_changed(move |entry| {
            if !entry.text().is_empty() && this.options.get_visible() && this.choice.get() < this.offered.borrow().len() {
                this.choose(isize::MAX);
            }
        });
        // Escape puts the bar away and stops nothing. Ctrl+C is a terminal's: it stops the turn that is running; with
        // none it empties the prompt; with nothing to empty it puts the bar away. Up and Down go through the
        // conversation an exchange at a time. Ctrl+Q ends the bar itself, which the next `ghost-bar` starts anew.
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let this = bar.clone();
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            let control = modifiers.contains(gdk::ModifierType::CONTROL_MASK);
            let shift = modifiers.contains(gdk::ModifierType::SHIFT_MASK);
            let other = modifiers.intersects(gdk::ModifierType::ALT_MASK | gdk::ModifierType::SUPER_MASK | gdk::ModifierType::META_MASK);
            // A question's answers are numbered: while an option row is active and nothing is typed, its number picks it.
            // Once moved onto the prompt row (Down past the last option, or clicking the prompt), digits type normally.
            let numbered = key.to_unicode().and_then(|key| key.to_digit(10)).and_then(|digit| (digit as usize).checked_sub(1));
            let on_option = this.choosing() && this.machines.borrow().is_empty() && this.choice.get() < this.offered.borrow().len();
            if let Some(index) = numbered.filter(|index| !control && !other && on_option && *index < this.offered.borrow().len().min(NUMBERED)) {
                this.pick(index);
                return glib::Propagation::Stop;
            }
            match key {
                gdk::Key::Escape => this.put_away(),
                // Ctrl+Shift+C, as a terminal has it: the answer on screen, as the ghost wrote it.
                gdk::Key::c | gdk::Key::C if control && shift && !other => this.copy(),
                gdk::Key::c | gdk::Key::C if control && !shift && !other && this.live.borrow().is_some() => this.stop(),
                gdk::Key::c | gdk::Key::C if control && !shift && !other && !this.entry.text().is_empty() && this.entry.get_visible() => {
                    this.entry.set_text("")
                }
                gdk::Key::c | gdk::Key::C if control && !shift && !other => this.put_away(),
                gdk::Key::q | gdk::Key::Q if control && !other => this.window.application().iter().for_each(|app| app.quit()),
                // The ghost's question is open and nothing is typed: the arrows are on its answers, and Enter gives
                // the one they are on. Page Up and Page Down still go through the conversation.
                gdk::Key::Up | gdk::Key::Left if !control && !other && this.choosing() => this.choose(-1),
                gdk::Key::Down | gdk::Key::Right if !control && !other && this.choosing() => this.choose(1),
                gdk::Key::Return | gdk::Key::KP_Enter if !control && !other && this.choosing() => this.ask(),
                gdk::Key::Up | gdk::Key::Page_Up if !control && !other => this.step(-1),
                gdk::Key::Down | gdk::Key::Page_Down if !control && !other => this.step(1),
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        bar.window.add_controller(keys);
        // A click off the bar puts it away, as Escape does: the clear screen around it is the bar's own surface.
        let off = gtk::GestureClick::new();
        let this = bar.clone();
        off.connect_pressed(move |_, _, x, y| {
            let on_bar = this.window.pick(x, y, gtk::PickFlags::DEFAULT).is_some_and(|picked| picked != *this.window.upcast_ref::<gtk::Widget>());
            if !on_bar {
                this.put_away();
            }
        });
        bar.window.add_controller(off);
        // A click on the capsule is a summons; its button sends it off the screen, and the turn runs on.
        let open = gtk::GestureClick::new();
        let this = bar.clone();
        open.connect_released(move |_, _, _, _| {
            if this.away.get() {
                this.summon();
            }
        });
        bar.capsule.add_controller(open);
        let this = bar.clone();
        dismiss.connect_clicked(move |_| this.dismiss());
        // Summoned again (a second `ghost-bar`): the prompt, with the keyboard. omui's own handler shows the window.
        let this = bar.clone();
        app.connect_activate(move |_| this.summon());
        // Summoning by name too: what the scripted run does, where a second launch is not to be had.
        let summon = gtk::gio::SimpleAction::new("summon", None);
        let this = bar.clone();
        summon.connect_activate(move |_, _| this.summon());
        app.add_action(&summon);

        // Its screen is known once it is on one.
        let this = bar.clone();
        bar.window.connect_map(move |window| this.fit(window));
        bar.fit(&bar.window);
        bar.summon();
    }

    /// The bar's width, how far it is raised from the screen's bottom edge and the height an answer scrolls at,
    /// for its screen.
    fn fit(&self, window: &gtk::ApplicationWindow) {
        let (_, high) = screen(window);
        self.layout.set_width(width(window));
        if let Some(frame) = window.child() {
            // A plain window (no layer shell) is the bar alone, with nothing under it to be raised from.
            frame.set_margin_bottom(if window.is_layer_window() { (f64::from(high) * RAISED) as i32 } else { 0 });
        }
        self.fit_panel();
    }

    /// Size the panel's scrollable areas (`asked`, `said`, `sources`, `options`) together within the monitor's usable
    /// height so neither the top of the panel nor the prompt card beneath it can be pushed off screen.
    fn fit_panel(&self) {
        let (_, high) = screen(&self.window);
        let outer_w = (width(&self.window) - ROOT_PAD_X).max(200);
        let inner_w = (outer_w - PANEL_INSET_X).max(160);
        let prompt_h = if self.entry.get_visible() { self.prompt.measure(gtk::Orientation::Vertical, outer_w).1.max(56) } else { 0 };
        let asked_natural = if self.asked.get_visible() { self.asked.measure(gtk::Orientation::Vertical, inner_w).1 } else { 0 };
        let asked_h = asked_natural.min(ASKED_MAX);
        self.asked_scroll.set_min_content_height(asked_h);
        let sources_natural = if self.sources.get_visible() { self.sources.measure(gtk::Orientation::Vertical, inner_w).1 } else { 0 };
        let status_h = if self.status.get_visible() { self.status.measure(gtk::Orientation::Vertical, inner_w).1 } else { 0 };
        let options_natural = if self.options.get_visible() { self.options.measure(gtk::Orientation::Vertical, inner_w).1 } else { 0 };
        let footer_h = if self.panel_footer.get_visible() { self.panel_footer.measure(gtk::Orientation::Vertical, inner_w).1 } else { 0 };
        let scroll_visible = self.scroll.get_visible();
        let visible_sections = [
            self.asked.get_visible(),
            scroll_visible,
            self.sources.get_visible(),
            self.status.get_visible(),
            self.options.get_visible(),
            self.panel_footer.get_visible(),
        ]
        .into_iter()
        .filter(|visible| *visible)
        .count() as i32;
        let fixed_h = PANEL_CHROME_Y + PANEL_GAP * (visible_sections - 1).max(0) + asked_h + status_h + footer_h;
        let (sources_cap, options_cap, scroll_cap) =
            panel_heights(high, self.window.is_layer_window(), prompt_h, fixed_h, sources_natural, options_natural, scroll_visible);
        self.sources_scroll.set_max_content_height(sources_cap);
        self.sources_scroll.set_min_content_height(sources_natural.min(sources_cap));
        self.options_scroll.set_max_content_height(options_cap);
        self.options_scroll.set_min_content_height(options_natural.min(options_cap));
        let said_natural = if scroll_visible { self.said.measure(gtk::Orientation::Vertical, inner_w).1 } else { 0 };
        self.scroll.set_max_content_height(scroll_cap);
        self.scroll.set_min_content_height(said_natural.min(scroll_cap));
    }

    /// The prompt back with the keyboard, and the conversation as it now is (the `ghost` command and the phone's
    /// page write to the same one).
    fn summon(self: &Rc<Self>) {
        self.whole();
        if self.dirty.replace(false) {
            self.say(&self.text.borrow());
        }
        // It comes as it goes: a short fade, unless it is on screen already.
        let arriving = self.shown.get() + 1;
        self.shown.set(arriving);
        let was_hidden = self.hidden.replace(false);
        if let Some(root) = self.window.child() {
            if !was_hidden {
                root.set_opacity(1.0);
            } else {
                root.set_opacity(0.0);
                let (this, started) = (self.clone(), std::time::Instant::now());
                glib::timeout_add_local(Duration::from_millis(16), move || {
                    let shown = (started.elapsed().as_secs_f64() / ARRIVE.as_secs_f64()).min(1.0);
                    // Put away or sent off meanwhile: that stands, and the next arrival starts clear.
                    if this.shown.get() != arriving {
                        return glib::ControlFlow::Break;
                    }
                    // An ease out: most of the way at once, the rest settling.
                    root.set_opacity(1.0 - (1.0 - shown).powi(3));
                    if shown >= 1.0 { glib::ControlFlow::Break } else { glib::ControlFlow::Continue }
                });
            }
        }
        self.entry.set_visible(true);
        self.shape();
        // Presented, not only shown: a bar that was sent off the screen is given the keyboard again.
        self.window.present();
        self.entry.grab_focus();
        if self.microphone.is_some() {
            let this = self.clone();
            glib::spawn_future_local(async move { this.hint().await });
        }
        let this = self.clone();
        glib::spawn_future_local(async move { this.settle().await });
    }

    /// Put Hyprland's dictation shortcut in the microphone button's tooltip (`Dictate (Alt+Space)`), or plain
    /// `"Dictate"` where it cannot be read.
    async fn hint(&self) {
        let Some(microphone) = &self.microphone else { return };
        let keys = dictation::keys().await;
        microphone.set_tooltip_text(Some(&dictate_tooltip(keys.as_deref())));
    }

    /// Off the screen. While a turn is running, shrinks to the capsule so the screen is the owner's while the ghost
    /// works; an answer that had ended is hidden, though Up brings it back.
    fn put_away(self: &Rc<Self>) {
        // A turn this bar is reading keeps its capsule.
        if self.live.borrow().is_some() {
            return self.shrink();
        }
        self.settle_gen.set(self.settle_gen.get().wrapping_add(1));
        self.shown.set(self.shown.get() + 1);
        self.hidden.set(true);
        self.window.set_visible(false);
        if self.seen.get() {
            self.clear();
        }
    }

    /// Put away while the ghost works: the bar shrinks to its capsule and leaves the screen to the owner.
    /// The capsule takes no keyboard, and the pointer only on itself. It says what the ghost is doing, and when the
    /// ghost has answered or asks; summoned (a click on it, or the key), the bar is whole again and shows the turn.
    fn shrink(&self) {
        self.shown.set(self.shown.get() + 1);
        self.away.set(true);
        self.entry.set_visible(false);
        self.capsule.set_visible(true);
        if self.window.is_layer_window() {
            self.window.set_keyboard_mode(KeyboardMode::None);
        }
        if let Some(root) = self.window.child() {
            root.set_opacity(1.0);
        }
        self.tell();
        self.shape();
    }

    /// The capsule off the screen too: the turn runs on, and the desktop's widget says the rest.
    fn dismiss(self: &Rc<Self>) {
        self.whole();
        self.shown.set(self.shown.get() + 1);
        self.hidden.set(true);
        self.window.set_visible(false);
        if self.live.borrow().is_none() {
            self.clear();
        }
    }

    /// The bar is no capsule: the surface has the keyboard and the pointer everywhere again.
    fn whole(&self) {
        self.away.set(false);
        self.capsule.set_visible(false);
        if self.window.is_layer_window() {
            self.window.set_keyboard_mode(KeyboardMode::Exclusive);
        }
        self.reach();
    }

    /// Where the pointer reaches the surface: the capsule alone while the bar is one, so that everything else on
    /// screen is the owner's to click; all of it otherwise. Asked again once the capsule has been laid out.
    fn reach(&self) {
        let (window, capsule, away) = (self.window.clone(), self.capsule.clone(), self.away.get());
        let set = move || {
            let Some(surface) = window.surface() else { return };
            // No region is the whole surface.
            let place = capsule.compute_bounds(&window).filter(|_| away && capsule.is_visible()).map(|at| {
                let x = at.x().floor() as i32;
                let y = at.y().floor() as i32;
                let w = (at.x() + at.width()).ceil() as i32 - x;
                let h = (at.y() + at.height()).ceil() as i32 - y;
                let place = gtk::cairo::RectangleInt::new(x, y, w.max(0), h.max(0));
                gtk::cairo::Region::create_rectangle(&place)
            });
            surface.set_input_region(place.as_ref());
        };
        set();
        if away {
            glib::timeout_add_local_once(Duration::from_millis(80), set);
        }
    }

    fn is_failed(&self) -> bool {
        self.failed.get() || self.status.has_css_class("error")
    }

    /// What the capsule says: what the ghost is doing while the turn runs, in the widget's yellow, and how the turn
    /// ended, in its red.
    fn tell(&self) {
        if !self.away.get() {
            return;
        }
        let working = self.live.borrow().is_some();
        let said = self.status.text();
        let words = if working {
            if said.is_empty() { "Writing…".to_string() } else { said.to_string() }
        } else if self.is_failed() {
            "Stuck".to_string()
        } else if self.options.get_visible() {
            "Asking you".to_string()
        } else {
            "Stopped".to_string()
        };
        self.doing.set_text(&words);
        omui::set_class(&self.capsule_ghost, "working", working);
        omui::set_class(&self.capsule_ghost, "asking", !working);
        self.reach();
    }

    fn clear(self: &Rc<Self>) {
        self.at.set(None);
        self.failed.set(false);
        self.set_cards(&[], &[]);
        self.text.borrow_mut().clear();
        self.set_label(&self.asked, "");
        self.set_said("");
        self.set_note("", false);
        self.options.set_visible(false);
        self.offered.borrow_mut().clear();
        self.machines.borrow_mut().clear();
        self.entry.set_placeholder_text(Some(&asking(self.machine.borrow().as_deref())));
        self.shape();
    }

    /// An exchange of the conversation on screen: what was asked and what the ghost said, a failure marked as one.
    fn present(self: &Rc<Self>, exchange: &Exchange, said: &str) {
        self.failed.set(exchange.failed);
        self.set_label(&self.asked, &exchange.asked);
        self.set_said(said);
        self.set_cards(&exchange.sources, &exchange.also);
        self.shape();
    }

    /// The cards under the answer: a row for each item the ghost looked at for it, with its kind, its title, who
    /// it is from or where and when, and its first words; then how many more it looked at. A file's card opens it.
    fn set_cards(self: &Rc<Self>, cards: &[Card], also: &[Card]) {
        omui::clear(&self.sources);
        if cards.is_empty() {
            self.sources.set_visible(false);
            return;
        }
        let line = |text: &str, class: &str| {
            gtk::Label::builder().label(text).xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).css_classes([class]).build()
        };
        let local = self.machine.borrow().is_none();
        // A card: what kind of thing, its title and what it is about, and its first words where it is shown whole.
        let card_of = |card: &Card, whole: bool| -> gtk::Widget {
            let words = gtk::Box::new(gtk::Orientation::Vertical, 1);
            words.set_hexpand(true);
            let title = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            title.append(&line(&card.title, "bar-source-title"));
            if !card.about.is_empty() {
                title.append(&line(&card.about, "bar-source-about"));
            }
            words.append(&title);
            if whole && !card.text.is_empty() {
                words.append(&line(&card.text, "bar-source-text"));
            }
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            let kind = gtk::Label::builder().label(glyph(card)).valign(gtk::Align::Start).css_classes(["bar-source-kind"]).build();
            kind.set_accessible_role(gtk::AccessibleRole::Presentation);
            row.append(&kind);
            row.append(&words);
            match local.then(|| here(card)).flatten() {
                Some(open) => {
                    let button = gtk::Button::builder().child(&row).css_classes(["bar-source"]).focus_on_click(false).build();
                    button.update_property(&[Property::Label(&card.title)]);
                    button.connect_clicked(move |_| match &open {
                        Open::File(uri) => {
                            let _ = gtk::gio::AppInfo::launch_default_for_uri(uri, gtk::gio::AppLaunchContext::NONE);
                        }
                        // The app's own command, given the item and nothing else: no shell reads either.
                        Open::Item(app, id) => {
                            let _ = gio::Subprocess::newv(
                                &[OsStr::new(app), OsStr::new("open"), OsStr::new(id)],
                                gio::SubprocessFlags::STDOUT_SILENCE | gio::SubprocessFlags::STDERR_SILENCE,
                            );
                        }
                    });
                    button.upcast()
                }
                None => {
                    row.add_css_class("bar-source");
                    row.upcast()
                }
            }
        };
        for card in cards {
            self.sources.append(&card_of(card, true));
        }
        // The rest is folded: a line that opens to each, a row an item.
        if !also.is_empty() {
            let rest = gtk::Box::new(gtk::Orientation::Vertical, 4);
            rest.add_css_class("bar-source-rest");
            for card in also {
                rest.append(&card_of(card, false));
            }
            let label = format!("and {} more looked at", also.len());
            let fold = gtk::Expander::builder().label(&label).child(&rest).css_classes(["bar-source-also"]).build();
            let this = Rc::downgrade(self);
            fold.connect_expanded_notify(move |_| {
                if let Some(this) = this.upgrade() {
                    this.fit_panel();
                }
            });
            self.sources.append(&fold);
        }
        self.sources.set_visible(true);
    }

    fn cards(self: &Rc<Self>, cards: &[Card], also: &[Card]) {
        self.set_cards(cards, also);
        self.shape();
    }

    fn reset_copy_button(&self) {
        self.copied_gen.set(self.copied_gen.get().wrapping_add(1));
        self.copy_button.set_icon_name(omui::icons::name::COPY);
        self.copy_button.remove_css_class("copied");
        self.copy_button.update_property(&[Property::Label("Copy")]);
    }

    fn copy(self: &Rc<Self>) {
        let answer = self.copyable.borrow().trim().to_string();
        if answer.is_empty() {
            return;
        }
        self.window.clipboard().set_text(&answer);
        let ticket = self.copied_gen.get().wrapping_add(1);
        self.copied_gen.set(ticket);
        self.copy_button.set_icon_name(omui::icons::name::CHECK);
        self.copy_button.add_css_class("copied");
        self.copy_button.update_property(&[Property::Label("Copied")]);
        let this = Rc::downgrade(self);
        glib::timeout_add_local_once(COPIED_FOR, move || {
            let Some(this) = this.upgrade() else { return };
            if this.copied_gen.get() == ticket {
                this.reset_copy_button();
            }
        });
    }

    fn set_label(&self, label: &gtk::Label, text: &str) {
        label.set_text(text);
        label.set_visible(!text.is_empty());
    }

    /// The panel is there while anything is in it; both footers reflect the current state.
    fn shape(&self) {
        let live = self.live.borrow().is_some();
        let options_visible = self.options.get_visible();
        let turns = self.exchanges.borrow().len();
        let at = self.at.get();

        // Prompt footer: active model on the left, one non-obvious cue + dictation mic on the right.
        let hint = prompt_hint(live, options_visible, turns, at);
        self.set_label(&self.hints, hint);
        self.model.set_visible(!self.model.text().is_empty());
        self.prompt_meta.set_visible(self.model.get_visible() || self.hints.get_visible() || self.microphone.is_some());

        // Answer panel footer: turn counter on the left while stepping, Copy button on the right on settled answers.
        let counter = turn_counter(at, turns);
        self.set_label(&self.turn_counter, &counter);
        let can_copy = !live && !options_visible && !self.copyable.borrow().trim().is_empty();
        self.copy_button.set_visible(can_copy);
        self.panel_footer.set_visible(self.turn_counter.get_visible() || can_copy);

        // The ghost is the widget's colours: yellow and breathing while it works, red while its question waits.
        let asking = options_visible && self.machines.borrow().is_empty();
        omui::set_class(&self.ghost, "working", live);
        omui::set_class(&self.ghost, "asking", asking && !live);
        // A failure looks like one: what went wrong, on screen now or as the turn left it.
        omui::set_class(&self.panel, "failed", self.is_failed());
        let any = [
            self.asked.upcast_ref::<gtk::Widget>(),
            self.scroll.upcast_ref(),
            self.status.upcast_ref(),
            self.sources.upcast_ref(),
            self.options.upcast_ref(),
        ]
        .iter()
        .any(|widget| widget.get_visible());
        // The capsule stands for all of it.
        self.panel.set_visible(any && !self.away.get());
        if any && !self.away.get() {
            self.fit_panel();
        }
    }

    fn set_said(&self, markdown: &str) {
        md::render(&self.said, &mut self.blocks.borrow_mut(), markdown);
        *self.copyable.borrow_mut() = markdown.to_string();
        self.reset_copy_button();
        self.scroll.set_visible(!markdown.trim().is_empty());
        let scroll = self.scroll.clone();
        glib::idle_add_local_once(move || {
            let adjustment = scroll.vadjustment();
            adjustment.set_value(adjustment.upper());
        });
    }

    /// All the ghost has said, drawn, with its end in view.
    fn say(&self, markdown: &str) {
        self.set_said(markdown);
        self.shape();
    }

    fn set_note(&self, text: &str, failed: bool) -> bool {
        if self.status.text() == text && self.status.has_css_class("error") == failed {
            return false;
        }
        omui::set_class(&self.status, "error", failed);
        self.set_label(&self.status, text);
        true
    }

    fn note(&self, text: &str, failed: bool) {
        if !self.set_note(text, failed) {
            return;
        }
        self.shape();
        self.tell();
    }

    /// Back (`-1`) or on (`1`) one exchange. Past the last is the conversation's end again: nothing but the prompt.
    fn step(self: &Rc<Self>, by: isize) {
        if self.live.borrow().is_some() {
            return;
        }
        let count = self.exchanges.borrow().len();
        // From the conversation's end, back is its last exchange.
        let to = match self.at.get() {
            Some(at) => at.checked_add_signed(by),
            None if by < 0 => count.checked_sub(1),
            None => None,
        };
        match to.filter(|to| *to < count) {
            Some(to) => {
                let exchange = self.exchanges.borrow()[to].clone();
                self.at.set(Some(to));
                self.seen.set(true);
                self.options.set_visible(false);
                self.entry.set_placeholder_text(Some(&asking(self.machine.borrow().as_deref())));
                self.set_note("", false);
                self.present(&exchange, &exchange.said);
            }
            None if by > 0 && self.at.get().is_some() => self.clear(),
            None => {}
        }
    }

    /// The conversation as the log has it, and the ghost's open question: the last thing it said, with the
    /// answers it offers under it, the one it recommends first and marked. Any other answer is typed into the
    /// prompt, once the bar is summoned.
    async fn settle(self: &Rc<Self>) {
        if self.live.borrow().is_some() {
            return;
        }
        let ticket = self.settle_gen.get().wrapping_add(1);
        self.settle_gen.set(ticket);
        // Nothing on this machine could answer: the owner's other machines are asked for a ghost instead.
        if api::wanting().await {
            if self.settle_gen.get() != ticket || self.live.borrow().is_some() {
                return;
            }
            self.note(&format!("{NO_MODEL}. Looking for your ghost on another…"), false);
            let found = api::others().await;
            if self.settle_gen.get() == ticket && self.live.borrow().is_none() {
                self.offer(found);
            }
            return;
        }
        if self.settle_gen.get() != ticket || self.live.borrow().is_some() {
            return;
        }
        let settled = api::settle(PAGE).await;
        if self.settle_gen.get() != ticket || self.live.borrow().is_some() {
            return;
        }
        *self.machine.borrow_mut() = settled.machine.clone();
        let model = model_named(&settled.ghost);
        self.model.set_text(&model);
        let transcript = match settled.transcript {
            Ok(transcript) => transcript,
            Err(error) => {
                // Why the daemon cannot be asked, until the bar is put away: summoned again, it asks again.
                self.seen.set(true);
                return self.note(&error, true);
            }
        };
        let read_through = transcript["readThrough"].as_str().map(str::to_string);
        *self.exchanges.borrow_mut() = exchanges_of(&transcript);
        let offered = settled.conversation.as_ref().map(offered_by).unwrap_or_default();
        if settled.conversation.is_some() {
            self.rows(&offered, Vec::new());
        }
        let unread = self.window.is_visible() && !self.away.get() && settled.conversation.as_ref().is_some_and(|c| c["unread"] == true);
        let mut shown_latest = !self.text.borrow().trim().is_empty() || self.status.has_css_class("error");
        // Summoned to an answer not read yet, with nothing of it on screen (this bar did not carry the turn): it is shown.
        if unread
            && offered.is_empty()
            && self.at.get().is_none()
            && !shown_latest
            && let Some(exchange) = self.exchanges.borrow().last()
        {
            // It says what went wrong itself: the line a failed turn left under it would say it twice.
            self.set_note("", false);
            self.present(exchange, &exchange.said);
            self.seen.set(true);
            shown_latest = true;
        }
        // A question waits on screen for its answer: what the ghost said, without the answers it numbered there (they
        // are the buttons), and the prompt, for an answer of the owner's own.
        if !offered.is_empty() && self.at.get().is_none() {
            if let Some(exchange) = self.exchanges.borrow().last() {
                self.present(exchange, without_answers(&exchange.said, &offered));
                shown_latest = true;
            }
            if !self.away.get() {
                self.entry.set_visible(true);
                self.entry.grab_focus();
            }
        }
        let ask = asking(settled.machine.as_deref());
        self.entry.set_placeholder_text(Some(if offered.is_empty() { &ask } else { ANSWER }));
        self.shape();
        self.tell();
        // What is on screen has been looked at: acknowledge through the displayed transcript's readThrough so a newer
        // turn completing concurrently is never swallowed as read.
        if unread && shown_latest {
            let body = read_through.map_or_else(|| json!({}), |at| json!({ "readThrough": at }));
            let _ = api::call("PUT", "/api/conversation/read".to_string(), Some(body)).await;
            if self.settle_gen.get() != ticket || self.live.borrow().is_some() {
                return;
            }
        }
        // The answer area's name tells a screen reader, and the scripted QA, that what it shows is all there is.
        self.scroll.update_property(&[Property::Label("Answer")]);
        self.fade_when_done();
    }

    /// A capsule that says the ghost stopped goes off the screen by itself after a moment: the widget keeps the
    /// news lit until it is read. One that asks or failed stays, since it waits on the owner. A turn sent since, or
    /// the bar summoned or sent away since, overtakes it.
    fn fade_when_done(self: &Rc<Self>) {
        if !self.away.get() || self.live.borrow().is_some() || self.is_failed() || self.options.get_visible() {
            return;
        }
        let (this, shown) = (Rc::downgrade(self), self.shown.get());
        glib::timeout_add_local_once(DONE_FOR, move || {
            let Some(this) = this.upgrade() else { return };
            if this.shown.get() == shown && this.away.get() && this.live.borrow().is_none() {
                this.dismiss();
            }
        });
    }

    /// The rows under what is on screen, each a button: a question's answers, or, with `machines`, the machines
    /// whose ghost can be used. The first is where the arrows start (the ghost's recommendation is its first).
    fn rows(self: &Rc<Self>, offered: &[Offered], machines: Vec<GhostAddress>) {
        omui::clear(&self.options);
        let labels: Vec<String> = offered.iter().map(|(label, _)| label.clone()).collect();
        for (index, (text, description)) in offered.iter().enumerate() {
            let line = |text: &str| gtk::Label::builder().label(text).xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).build();
            let words = gtk::Box::new(gtk::Orientation::Vertical, 2);
            words.append(&line(text));
            // What choosing it means, under its label and quieter.
            if let Some(description) = description {
                let meaning = line(description);
                meaning.add_css_class("bar-option-meaning");
                words.append(&meaning);
            }
            // The key that gives it, before it: a question's answers only, and as many as there are number keys.
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            if machines.is_empty() && index < NUMBERED {
                let number = gtk::Label::builder().label((index + 1).to_string()).valign(gtk::Align::Start).css_classes(["bar-option-key"]).build();
                number.set_accessible_role(gtk::AccessibleRole::Presentation);
                row.append(&number);
            }
            row.append(&words);
            let button = gtk::Button::builder().child(&row).css_classes(["chip"]).focus_on_click(false).build();
            button.update_property(&[Property::Label(text)]);
            let this = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(this) = this.upgrade() {
                    this.pick(index);
                }
            });
            self.options.append(&button);
        }
        self.options.set_visible(!labels.is_empty());
        *self.offered.borrow_mut() = labels;
        *self.machines.borrow_mut() = machines;
        self.choice.set(0);
        self.choose(0);
    }

    /// The row at `index` is chosen: that machine's ghost is the one to use, or that answer is given. The prompt's
    /// own row, under the last, is neither.
    fn pick(self: &Rc<Self>, index: usize) {
        let machine = self.machines.borrow().get(index).cloned();
        let answer = self.offered.borrow().get(index).cloned();
        match (machine, answer) {
            (Some(address), _) => self.use_ghost(address),
            (None, Some(answer)) if self.machines.borrow().is_empty() => self.send(answer),
            _ => {}
        }
    }

    /// What a machine with no model is shown in place of its conversation: one line, and under it a row for each
    /// of the owner's other machines whose ghost answers. With none, the line says what is missing and nothing is
    /// offered. It stays until the bar is put away, and is looked for again when it is summoned.
    fn offer(self: &Rc<Self>, found: Result<Vec<Ghost>, Tailnet>) {
        self.seen.set(true);
        self.set_note(&offering(&found), false);
        let (labels, addresses): (Vec<Offered>, Vec<GhostAddress>) =
            found.unwrap_or_default().into_iter().filter_map(|ghost| Some(((ghost.machine, None), ghost.address?))).unzip();
        self.rows(&labels, addresses);
        self.shape();
    }

    /// The owner chose a machine: its ghost is asked and saved, as `ghost use` does it, and the prompt is that
    /// ghost's at once, with its conversation. What stopped it is the error line, over the rows as they were.
    fn use_ghost(self: &Rc<Self>, address: GhostAddress) {
        if self.busy_use.replace(true) {
            return;
        }
        let this = self.clone();
        glib::spawn_future_local(async move {
            let result = api::use_ghost(address).await;
            this.busy_use.set(false);
            match result {
                Ok(()) => {
                    this.clear();
                    this.seen.set(false);
                    this.settle().await;
                }
                Err(error) => this.note(&error, true),
            }
        });
    }

    /// Whether the arrows and Enter are for the open question's answers: they are on screen and nothing is typed.
    fn choosing(&self) -> bool {
        self.options.get_visible() && self.live.borrow().is_none() && self.entry.text().is_empty()
    }

    /// Move `by` from the answer the arrows are on, and mark where they land. Under the last answer is the prompt,
    /// the row for an answer of the owner's own: no answer is marked there, and Enter gives only what is typed.
    fn choose(&self, by: isize) {
        let prompt = self.offered.borrow().len();
        let on = self.choice.get().saturating_add_signed(by).min(prompt);
        self.choice.set(on);
        let mut button = self.options.first_child();
        let mut index = 0;
        let mut active = None;
        while let Some(widget) = button {
            omui::set_class(&widget, "active", index == on);
            if index == on {
                active = Some(widget.clone());
            }
            button = widget.next_sibling();
            index += 1;
        }
        if let Some(widget) = active
            && let Some(bounds) = widget.compute_bounds(&self.options)
        {
            let adj = self.options_scroll.vadjustment();
            let top = f64::from(bounds.y());
            let bottom = top + f64::from(bounds.height());
            if top < adj.value() {
                adj.set_value(top);
            } else if bottom > adj.value() + adj.page_size() {
                adj.set_value(bottom - adj.page_size());
            }
        }
    }

    fn ask(self: &Rc<Self>) {
        let mut prompt = self.entry.text().trim().to_string();
        // Enter on the open question with nothing typed gives the answer the arrows are on.
        if prompt.is_empty() && self.choosing() {
            if !self.machines.borrow().is_empty() {
                return self.pick(self.choice.get());
            }
            prompt = self.offered.borrow().get(self.choice.get()).cloned().unwrap_or_default();
        }
        if prompt.is_empty() {
            // Nothing to send: Enter opens the document the answer on screen changed, in the owner's program for it,
            // as a click on its name does. A ghost on another machine changed a file that is not here, and while a
            // question is open an empty prompt waits for the owner's answer.
            if !self.options.get_visible()
                && self.machine.borrow().is_none()
                && let Some(document) = md::last_document(&self.copyable.borrow())
            {
                let _ = gtk::gio::AppInfo::launch_default_for_uri(&document, gtk::gio::AppLaunchContext::NONE);
            }
            return;
        }
        self.send(prompt);
    }

    fn send(self: &Rc<Self>, prompt: String) {
        if self.live.borrow().is_some() {
            return self.follow_up(prompt);
        }
        self.at.set(None);
        self.failed.set(false);
        self.set_cards(&[], &[]);
        self.text.borrow_mut().clear();
        self.set_said("");
        self.options.set_visible(false);
        self.offered.borrow_mut().clear();
        self.machines.borrow_mut().clear();
        self.seen.set(false);
        self.set_label(&self.asked, &prompt);
        self.set_note("Thinking…", false);
        self.sent();
        self.scroll.update_property(&[Property::Label("Answering")]);

        let abort = Abort::new();
        let events = api::stream("/api/messages", json!({ "prompt": prompt }), abort.clone());
        *self.live.borrow_mut() = Some(abort);
        self.shape();

        // Tokens arrive faster than a redraw is worth: what has come is read, and the answer drawn, every 60 ms.
        let this = self.clone();
        // Whether the daemon took the turn, and whether it said how the turn ended.
        let (mut taken, mut closed) = (false, false);
        glib::timeout_add_local(Duration::from_millis(60), move || {
            loop {
                match events.try_recv() {
                    Ok(Ok(event)) => {
                        taken = true;
                        closed |= matches!(event["type"].as_str(), Some("done" | "error"));
                        this.on_event(&event);
                    }
                    Ok(Err(error)) => {
                        closed = true;
                        this.note(&error, true);
                        // What was not sent is the owner's to send again: another turn was running, or no daemon.
                        if !taken {
                            this.entry.set_text(&prompt);
                            this.entry.set_position(-1);
                            if !this.away.get() {
                                this.entry.set_visible(true);
                                this.entry.grab_focus();
                            }
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        if !closed && !this.status.has_css_class("error") {
                            this.note("The answer was cut off; ghostd stopped sending it.", true);
                        }
                        this.ended();
                        return glib::ControlFlow::Break;
                    }
                }
            }
            if !this.away.get() && this.dirty.replace(false) {
                this.say(&this.text.borrow());
            }
            glib::ControlFlow::Continue
        });
    }

    /// The prompt has done its work; the answer keeps the keyboard, for the bar's keys.
    fn sent(&self) {
        self.entry.set_text("");
        self.entry.set_visible(false);
        if let Some(root) = self.window.child() {
            root.grab_focus();
        }
    }

    /// Sent while a turn is running (the bar was summoned during it): the turn's next pass, which `owner_message`
    /// announces. A turn that ended meanwhile leaves the text in the prompt, for Enter to send as a turn of its own.
    fn follow_up(self: &Rc<Self>, text: String) {
        if self.busy_follow_up.replace(true) {
            return;
        }
        let this = self.clone();
        glib::spawn_future_local(async move {
            let result = api::call("POST", "/api/conversation/queue".to_string(), Some(json!({ "text": text }))).await;
            this.busy_follow_up.set(false);
            match result {
                Ok(_) => this.sent(),
                Err(error) => this.note(&error, true),
            }
        });
    }

    /// The turn's stream has ended: all it said is drawn, and the conversation read again.
    fn ended(self: &Rc<Self>) {
        *self.live.borrow_mut() = None;
        self.dirty.set(false);
        self.say(&self.text.borrow());
        if !self.status.has_css_class("error") {
            self.note("", false);
        }
        // An answer that ended off screen is still to be seen.
        self.seen.set(self.window.is_visible() && !self.away.get());
        let this = self.clone();
        glib::spawn_future_local(async move { this.settle().await });
    }

    fn on_event(self: &Rc<Self>, event: &Value) {
        match event["type"].as_str().unwrap_or_default() {
            "pass" => self.note("Thinking…", false),
            // A follow-up is an exchange of its own, as it is in the transcript.
            "owner_message" => {
                self.set_cards(&[], &[]);
                self.set_label(&self.asked, event["text"].as_str().unwrap_or_default());
                self.text.borrow_mut().clear();
                self.dirty.set(true);
                self.shape();
            }
            // "Loading the local model…" / "Retrying" / "Handing off" are status notices, not reasoning.
            "thinking" => {
                let notice =
                    |text: &&str| ["Loading the local model", "Retrying", "Handing off"].iter().any(|start| text.trim_start().starts_with(start));
                if let Some(text) = event["delta"].as_str().filter(notice) {
                    self.note(text.trim(), false);
                }
            }
            "tool_execution_start" => self.note(&call_shown(event), false),
            // Each thing the ghost says is a paragraph of its own under the one before.
            "text_start" => {
                let mut text = self.text.borrow_mut();
                if !text.trim().is_empty() {
                    text.push_str("\n\n");
                }
            }
            "text_delta" => {
                self.text.borrow_mut().push_str(event["delta"].as_str().unwrap_or_default());
                self.dirty.set(true);
                self.note("", false);
            }
            // What the ghost looked at, once the pass has ended: the cards under what it said.
            "sources" => {
                let (cards, also) = cards_of(event);
                self.cards(&cards, &also);
            }
            "error" => self.note(&event["errorMessage"].as_str().map_or_else(|| "The turn failed.".to_string(), plain), true),
            _ => {}
        }
    }

    fn stop(self: &Rc<Self>) {
        let Some(target) = self.live.borrow().clone() else { return };
        let this = self.clone();
        glib::spawn_future_local(async move {
            if let Err(error) = api::call("POST", "/api/conversation/stop".to_string(), Some(json!({}))).await {
                // Only abort the turn we tried to stop, never a newer one.
                target.abort();
                this.note(&error, true);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_model_is_named_without_its_provider_and_a_cloud_one_is_marked() {
        assert_eq!(model_named(&json!({ "model": { "where": "cloud", "name": "anthropic/claude-opus-5-5" } })), format!("{CLOUD} claude-opus-5-5"));
        assert_eq!(model_named(&json!({ "model": { "where": "local", "name": "qwen3" } })), "qwen3");
        assert_eq!(model_named(&json!({ "model": false })), "");
    }

    #[test]
    fn a_failure_kept_as_a_providers_reply_is_shown_as_its_message() {
        assert_eq!(
            plain(r#"400 {"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low."}}"#),
            "Your credit balance is too low."
        );
        assert_eq!(plain("The model stopped."), "The model stopped.");
        assert_eq!(plain("Use {braces} freely."), "Use {braces} freely.");
    }

    #[test]
    fn a_machine_with_no_model_is_told_which_ghosts_it_can_use_or_what_is_missing() {
        let alarm = Ghost { machine: "alarm".into(), address: GhostAddress::parse("alarm.tailnet.ts.net"), in_use: false };
        assert_eq!(offering(&Ok(vec![alarm])), "No agent on this machine. Use the ghost on:");
        assert_eq!(
            offering(&Ok(Vec::new())),
            "No agent on this machine, and no ghost found on your tailnet. Install `agy` here, or turn Tailscale Serve on where your ghost is (`ghost status` there says how)."
        );
        assert_eq!(
            offering(&Err(Tailnet::Missing)),
            "No agent on this machine, and Tailscale is not installed here, so no ghost on another can be looked for. Install `agy` here, or turn Tailscale Serve on where your ghost is (`ghost status` there says how)."
        );
    }

    #[test]
    fn a_question_is_shown_without_the_answers_numbered_under_it() {
        let conversation = json!({ "question": { "options": [{ "label": "The north pier", "description": "Ten minutes' walk" }, { "label": "The south pier" }, { "description": "no label" }] } });
        let offered = offered_by(&conversation);
        assert_eq!(offered, [("The north pier".to_string(), Some("Ten minutes' walk".to_string())), ("The south pier".to_string(), None)]);
        // The answers are listed as the daemon lists them, each with what it means.
        let said = "I found two.\n\nWhich pier?\n\n1. The north pier: Ten minutes' walk\n2. The south pier";
        assert_eq!(without_answers(said, &offered), "I found two.\n\nWhich pier?");
        // Anything else the ghost said is left as it is.
        assert_eq!(without_answers("Which pier?", &offered), "Which pier?");
        assert_eq!(without_answers("1. The north pier\n2. The south pier\n\nWhich?", &offered), "1. The north pier\n2. The south pier\n\nWhich?");
        assert_eq!(offered_by(&json!({ "question": null })), []);
    }

    #[test]
    fn a_running_call_is_shown_by_its_description() {
        let start = |arguments: Value| json!({ "type": "tool_execution_start", "toolName": "bash", "arguments": arguments });
        assert_eq!(call_shown(&start(json!({ "command": "gcalcli agenda", "description": "Reading your calendar" }))), "Reading your calendar");
        assert_eq!(call_shown(&start(json!({ "command": "gcalcli agenda\n--tsv" }))), "$ gcalcli agenda");
        assert_eq!(call_shown(&json!({ "toolName": "question", "arguments": { "question": "Which?" } })), "Asking you");
        assert_eq!(call_shown(&json!({ "toolName": "bash" })), "Running…");
    }

    #[test]
    fn a_transcript_is_all_that_was_said_under_what_it_answered() {
        let transcript = json!({ "messages": [
            { "role": "user", "content": [{ "type": "text", "text": "When?" }] },
            { "role": "assistant", "content": [
                { "type": "thinking", "text": "The note says." },
                { "type": "text", "text": "I will look." },
                { "type": "toolCall", "name": "bash", "arguments": { "command": "cat note" }, "output": "nine" },
                { "type": "text", "text": "At **nine**." },
            ] },
            // A tool-only pass with no text must not append trailing blank lines.
            { "role": "assistant", "content": [{ "type": "toolCall", "name": "bash", "arguments": { "command": "true" } }] },
            { "role": "assistant", "content": [{ "type": "text", "text": "Writing it down." }, { "type": "handoff", "text": "Note." }] },
            { "role": "user", "content": [{ "type": "text", "text": "And then?" }] },
            { "role": "assistant", "content": [], "errorMessage": "The model stopped." },
            { "role": "user", "content": [{ "type": "text", "text": "Unanswered" }] },
        ] });
        let exchange = |asked: &str, said: &str, failed: bool| Exchange {
            asked: asked.into(),
            said: said.into(),
            failed,
            sources: Vec::new(),
            also: Vec::new(),
        };
        assert_eq!(
            exchanges_of(&transcript),
            [exchange("When?", "I will look.\n\nAt **nine**.", false), exchange("And then?", "The model stopped.", true)]
        );
    }

    #[test]
    fn what_the_ghost_looked_at_is_the_exchanges_cards() {
        let sources = json!({ "type": "sources", "cited": [
            { "app": "cloudmail", "id": "m1", "read": true, "title": "Ferry tickets", "from": "Sara", "text": "Two for the 9:10." },
            { "app": "files", "id": "/home/owner/Documents/Notes/Ferry trip.md", "read": true, "title": "Ferry trip" },
            { "id": "no app or title" },
        ], "also": [{ "app": "cloudmail", "id": "m3", "title": "Newsletter" }] });
        let transcript = json!({ "messages": [
            { "role": "user", "content": [{ "type": "text", "text": "When?" }] },
            { "role": "assistant", "content": [{ "type": "text", "text": "At nine." }, sources] },
        ] });
        let exchanges = exchanges_of(&transcript);
        assert_eq!((exchanges[0].said.as_str(), exchanges[0].also.len(), exchanges[0].also[0].title.as_str()), ("At nine.", 1, "Newsletter"));
        let card = |app: &str, id: &str, title: &str, about: &str, text: &str| Card {
            app: app.into(),
            id: id.into(),
            title: title.into(),
            about: about.into(),
            text: text.into(),
        };
        assert_eq!(
            exchanges[0].sources,
            [
                card("cloudmail", "m1", "Ferry tickets", "Sara", "Two for the 9:10."),
                card("files", "/home/owner/Documents/Notes/Ferry trip.md", "Ferry trip", "", "")
            ]
        );
        assert_eq!((glyph(&card("cloudmail", "m1", "", "", "")), glyph(&card("an app not known", "", "", "", ""))), ("\u{f01f0}", "\u{f0349}"));
        // An item of `icloud` has the glyph of the app before the colon of its id, else iCloud's own.
        let icloud = |id: &str| glyph(&card("icloud", id, "", "", ""));
        assert_eq!(
            [icloud("notes:Groceries.md"), icloud("mail:t1"), icloud("findmy:d1"), icloud("files:x"), icloud("")],
            ["\u{f039b}", "\u{f01f0}", "\u{f034e}", "\u{f0163}", "\u{f0163}"]
        );
        // A file opens in its program, Recall's item being one; an item opens by its app's command, where the
        // app has one, and its id is never read as a flag.
        assert_eq!(here(&card("files", "/home/owner/Ferry trip.md", "", "", "")), Some(Open::File("file:///home/owner/Ferry%20trip.md".into())));
        assert!(matches!(here(&card("recall", "/home/owner/scan.pdf", "", "", "")), Some(Open::File(_))));
        assert_eq!(here(&card("lastbook", "read:burns:3", "", "", "")), Some(Open::Item("lastbook".into(), "read:burns:3".into())));
        assert_eq!(here(&card("lastbook", "--dry-run", "", "", "")), None);
        assert_eq!(here(&card("lastbook", "", "", "", "")), None);
        // `icloud open` takes the whole `<app>:<id>` as its one argument.
        assert_eq!(here(&card("icloud", "notes:Groceries.md", "", "", "")), Some(Open::Item("icloud".into(), "notes:Groceries.md".into())));
        assert_eq!(here(&card("icloud-notes", "Groceries.md", "", "", "")), None);
        assert_eq!(here(&card("an-app-not-known", "m1", "", "", "")), None);
        assert_eq!(here(&card("recall", "not a path", "", "", "")), None);
    }

    #[test]
    fn prompt_and_panel_footers_surface_only_contextual_cues() {
        // Fresh empty prompt: no inline key noise.
        assert_eq!(prompt_hint(false, false, 0, None), "");
        // Idle prompt with prior turns: only the non-obvious history cue.
        assert_eq!(prompt_hint(false, false, 3, None), "↑ earlier");
        // While stepping through turns, the panel owns the counter so the prompt stays quiet.
        assert_eq!(prompt_hint(false, false, 3, Some(1)), "");
        // Open question / machine picker: option chips carry their own keycaps, even after typing begins.
        assert_eq!(prompt_hint(false, true, 3, None), "");
        // Mid-turn prompt (follow-up): only Ctrl+C stop.
        assert_eq!(prompt_hint(true, false, 3, None), "Ctrl+C stop");
        assert_eq!(prompt_hint(true, true, 3, Some(0)), "Ctrl+C stop");

        // Panel turn counter appears only while stepping through history.
        assert_eq!(turn_counter(None, 3), "");
        assert_eq!(turn_counter(Some(0), 0), "");
        assert_eq!(turn_counter(Some(0), 1), "1 / 1");
        assert_eq!(turn_counter(Some(2), 5), "3 / 5");

        // Dictation shortcut belongs in the microphone tooltip, never inline text.
        assert_eq!(dictate_tooltip(None), "Dictate");
        assert_eq!(dictate_tooltip(Some(&[])), "Dictate");
        assert_eq!(dictate_tooltip(Some(&["Alt".into(), "Space".into()])), "Dictate (Alt+Space)");
    }

    #[test]
    fn panel_and_prompt_fit_within_the_monitor_height_on_tall_questions() {
        // On a 720px–1440px layer-shell display with tall sources, 4 tall multi-line options, and a visible two-row
        // prompt card, the budgeted heights of sources + options + scroll + fixed chrome + prompt + bottom margin stay
        // within screen_h.
        for screen_h in [720, 864, 900, 1080, 1440] {
            for sources_natural in [0, 260] {
                let prompt_h = 84;
                let gaps = if sources_natural > 0 { 3 } else { 2 };
                let fixed_h = PANEL_CHROME_Y + gaps * PANEL_GAP + ASKED_MAX;
                let options_natural = 310;
                let (sources_cap, options_cap, scroll_cap) = panel_heights(screen_h, true, prompt_h, fixed_h, sources_natural, options_natural, true);
                let used = (f64::from(screen_h) * RAISED) as i32
                    + ROOT_PAD_Y
                    + TOP_GAP
                    + prompt_h
                    + ROOT_GAP
                    + fixed_h
                    + sources_natural.min(sources_cap)
                    + options_natural.min(options_cap)
                    + scroll_cap;
                assert!(
                    used <= screen_h,
                    "screen_h={screen_h} sources={sources_natural}: used={used} (sources_cap={sources_cap}, options_cap={options_cap}, scroll_cap={scroll_cap})"
                );
                assert!(scroll_cap >= MIN_SCROLL);
            }
        }
        // Without options, sources, or a visible prompt, an answer still gets the full TALLEST share on 1080p.
        let (_, _, scroll_cap) = panel_heights(1080, true, 0, PANEL_CHROME_Y + PANEL_GAP + 24, 0, 0, true);
        assert_eq!(scroll_cap, (1080.0 * TALLEST) as i32);
        // Zero/short monitor geometry before compositor settles must never panic on clamp.
        for short in [0, 100, 174] {
            let (_, _, cap) = panel_heights(short, true, 84, PANEL_CHROME_Y, 0, 0, true);
            assert!(cap >= MIN_SCROLL);
        }
    }

    #[test]
    fn fixed_width_clamp_holds_bar_constant_on_wide_screens_without_underallocating() {
        // Inside a 1920px full-screen layer-shell overlay, both bar width and vertical wrap width stay at WIDTH (760).
        assert_eq!(clamped_widths(WIDTH, 280, -1), (WIDTH, WIDTH));
        assert_eq!(clamped_widths(WIDTH, 280, 1920), (WIDTH, WIDTH));
        assert_eq!(clamped_widths(WIDTH, 280, WIDTH), (WIDTH, WIDTH));
        // A narrower allocation than WIDTH is respected down to child_min, never below child_min.
        assert_eq!(clamped_widths(WIDTH, 280, 500), (WIDTH, 500));
        assert_eq!(clamped_widths(WIDTH, 280, 200), (WIDTH, 280));
        // If child_min exceeds a narrow monitor cap, never return less than child_min.
        assert_eq!(clamped_widths(240, 320, 240), (320, 320));
    }
}
