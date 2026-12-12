//! The assistant's Markdown as GTK labels: paragraphs, headings, lists, emphasis and code.

use std::fmt::Write as _;

use omui::gtk::{self, glib, prelude::*};
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

/// The colours of a line a document gained and one it lost.
const ADDED: &str = "#3fb950";
const REMOVED: &str = "#f85149";

/// One block of the answer: its Pango markup and how it is shown.
#[derive(Debug, PartialEq)]
pub enum Block {
    Para(String),
    Heading(String),
    Item { depth: usize, marker: String, markup: String },
    Code(String),
}

/// Escape `text` for Pango markup in pure Rust for printable text, falling back to GLib for control bytes.
fn push_escaped(out: &mut String, text: &str) {
    let bytes = text.as_bytes();
    if bytes.iter().any(|&b| (b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r')) || b == 0x7f || b == 0xc2) {
        out.push_str(&glib::markup_escape_text(text));
        return;
    }
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let esc = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            b'\'' => "&apos;",
            _ => continue,
        };
        if start < i {
            out.push_str(&text[start..i]);
        }
        out.push_str(esc);
        start = i + 1;
    }
    if start < text.len() {
        out.push_str(&text[start..]);
    }
}

/// Whether a label can show this markup.
fn valid_markup(m: &str) -> bool {
    // Plain text with no `<` or `&` has no tags or entities and is always valid Pango markup.
    if !m.as_bytes().iter().any(|&b| b == b'<' || b == b'&') {
        return true;
    }
    if !m.contains("<a href=\"") {
        return gtk::pango::parse_markup(m, '\0').is_ok();
    }
    // A link is the label's own to read, not Pango's: it is checked as the span it stands for.
    let plain = m.replace("</a>", "</span>");
    let mut checked = String::with_capacity(plain.len());
    let mut rest = plain.as_str();
    while let Some(at) = rest.find("<a href=\"") {
        let Some(end) = rest[at..].find("\">") else { return false };
        checked.push_str(&rest[..at]);
        checked.push_str("<span>");
        rest = &rest[at + end + 2..];
    }
    checked.push_str(rest);
    gtk::pango::parse_markup(&checked, '\0').is_ok()
}

/// Whether a Markdown link target is safe to expose as a clickable URI in GTK.
/// Only `https://`, `http://`, `mailto:`, and (when answering locally) `file:///` without path traversal are allowed.
fn allowed_url(url: &str, allow_file: bool) -> bool {
    if url.is_empty() || url.chars().any(|c| c.is_control() || c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>')) {
        return false;
    }
    if let Some(rest) = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")) {
        return !rest.is_empty();
    }
    if let Some(rest) = url.strip_prefix("mailto:") {
        return !rest.is_empty();
    }
    if allow_file && let Some(path) = url.strip_prefix("file:///") {
        return !path.is_empty() && !path.split('/').any(|seg| seg == "..") && !path.to_ascii_lowercase().contains("%2e%2e");
    }
    false
}

fn blocks(md: &str, allow_file: bool) -> Vec<Block> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut lists: Vec<Option<u64>> = Vec::new();
    let mut in_item = false;
    let mut item_marker = String::new();
    let mut heading = false;
    let mut link_open: Vec<bool> = Vec::new();
    // Active code block: its text and whether the fence said `diff`.
    let mut code: Option<(String, bool)> = None;
    let flush = |cur: &mut String, out: &mut Vec<Block>, heading: bool, in_item: bool, lists: &Vec<Option<u64>>, marker: &mut String| {
        let markup = cur.trim().to_owned();
        cur.clear();
        if markup.is_empty() {
            return;
        }
        out.push(if heading {
            Block::Heading(markup)
        } else if in_item {
            // Only the first paragraph of a list item carries its bullet/number; later paragraphs stay indented.
            let shown = std::mem::take(marker);
            Block::Item { depth: lists.len().saturating_sub(1), marker: shown, markup }
        } else {
            Block::Para(markup)
        });
    };
    for ev in Parser::new_ext(md, Options::ENABLE_STRIKETHROUGH) {
        match ev {
            Event::Start(Tag::Heading { .. }) => {
                flush(&mut cur, &mut out, heading, in_item, &lists, &mut item_marker);
                heading = true;
            }
            Event::End(TagEnd::Heading(_)) => {
                flush(&mut cur, &mut out, heading, in_item, &lists, &mut item_marker);
                heading = false;
            }
            Event::Start(Tag::List(start)) => {
                flush(&mut cur, &mut out, heading, in_item, &lists, &mut item_marker);
                lists.push(start);
            }
            Event::End(TagEnd::List(_)) => {
                flush(&mut cur, &mut out, heading, in_item, &lists, &mut item_marker);
                lists.pop();
                in_item = !lists.is_empty();
                item_marker.clear();
            }
            Event::Start(Tag::Item) => {
                flush(&mut cur, &mut out, heading, in_item, &lists, &mut item_marker);
                in_item = true;
                item_marker = match lists.last_mut() {
                    Some(Some(n)) => {
                        let m = format!("{n}.");
                        *n += 1;
                        m
                    }
                    _ => "•".into(),
                };
            }
            Event::End(TagEnd::Item) => {
                flush(&mut cur, &mut out, heading, in_item, &lists, &mut item_marker);
                item_marker.clear();
            }
            Event::End(TagEnd::Paragraph) => flush(&mut cur, &mut out, heading, in_item, &lists, &mut item_marker),
            Event::Start(Tag::CodeBlock(kind)) => {
                flush(&mut cur, &mut out, heading, in_item, &lists, &mut item_marker);
                let diff = matches!(&kind, pulldown_cmark::CodeBlockKind::Fenced(language) if language.as_ref() == "diff");
                code = Some((String::new(), diff));
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some((c, diff)) = code.take() {
                    let trimmed = c.trim_end();
                    let markup = if diff {
                        // An added line and a removed one are told apart at a glance, on a dark theme or a light one.
                        let mut buf = String::with_capacity(trimmed.len());
                        for (index, line) in trimmed.lines().enumerate() {
                            if index > 0 {
                                buf.push('\n');
                            }
                            match line.as_bytes().first() {
                                Some(b'+') => {
                                    let _ = write!(buf, "<span foreground=\"{ADDED}\">");
                                    push_escaped(&mut buf, line);
                                    buf.push_str("</span>");
                                }
                                Some(b'-') => {
                                    let _ = write!(buf, "<span foreground=\"{REMOVED}\">");
                                    push_escaped(&mut buf, line);
                                    buf.push_str("</span>");
                                }
                                _ => push_escaped(&mut buf, line),
                            }
                        }
                        buf
                    } else {
                        let mut buf = String::with_capacity(trimmed.len());
                        push_escaped(&mut buf, trimmed);
                        buf
                    };
                    out.push(Block::Code(markup));
                }
            }
            // A link is the label's own: a click opens it with the owner's program for it, restricted to safe schemes.
            Event::Start(Tag::Link { dest_url, .. }) => {
                if allowed_url(&dest_url, allow_file) {
                    cur.push_str("<a href=\"");
                    push_escaped(&mut cur, &dest_url);
                    cur.push_str("\">");
                    link_open.push(true);
                } else {
                    link_open.push(false);
                }
            }
            Event::End(TagEnd::Link) => {
                if link_open.pop() == Some(true) {
                    cur.push_str("</a>");
                }
            }
            Event::Start(Tag::Strong) => cur.push_str("<b>"),
            Event::End(TagEnd::Strong) => cur.push_str("</b>"),
            Event::Start(Tag::Emphasis) => cur.push_str("<i>"),
            Event::End(TagEnd::Emphasis) => cur.push_str("</i>"),
            Event::Start(Tag::Strikethrough) => cur.push_str("<s>"),
            Event::End(TagEnd::Strikethrough) => cur.push_str("</s>"),
            Event::Code(t) => {
                cur.push_str("<tt>");
                push_escaped(&mut cur, &t);
                cur.push_str("</tt>");
            }
            Event::Text(t) => match code.as_mut() {
                Some((c, _)) => c.push_str(&t),
                None => push_escaped(&mut cur, &t),
            },
            // Inline/block HTML (including angle-bracket placeholders like `<machine>`) is shown verbatim, escaped.
            Event::InlineHtml(t) | Event::Html(t) => match code.as_mut() {
                Some((c, _)) => c.push_str(&t),
                None => push_escaped(&mut cur, &t),
            },
            Event::SoftBreak => cur.push(' '),
            Event::HardBreak => cur.push('\n'),
            _ => {}
        }
    }
    flush(&mut cur, &mut out, heading, in_item, &lists, &mut item_marker);
    out
}

/// The last document the answer links to: a local `file:///` Markdown document, as a change to a document is
/// shown (the daemon's `changes.rs`). It is what Enter on an empty prompt opens.
pub fn last_document(md: &str) -> Option<String> {
    Parser::new(md)
        .filter_map(|event| match event {
            Event::Start(Tag::Link { dest_url, .. })
                if dest_url.starts_with("file:///") && allowed_url(&dest_url, true) && dest_url.to_ascii_lowercase().ends_with(".md") =>
            {
                Some(dest_url.to_string())
            }
            _ => None,
        })
        .last()
}

fn apply_markup(label: &gtk::Label, markup: &str) {
    if valid_markup(markup) {
        label.set_markup(markup);
    } else {
        label.set_text(markup); // half-written markup mid-stream: shown as text until it closes
    }
}

fn widget_for(block: &Block) -> gtk::Widget {
    let (markup, class, indent, marker) = match block {
        Block::Para(m) => (m.as_str(), "md-p", 0, None),
        Block::Heading(m) => (m.as_str(), "md-h", 0, None),
        Block::Item { depth, marker, markup } => (markup.as_str(), "md-li", *depth, Some(marker.as_str())),
        Block::Code(m) => (m.as_str(), "md-code", 0, None),
    };
    let label = omui::label("", class);
    apply_markup(&label, markup);
    label.set_wrap(true);
    label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    label.set_selectable(true);
    label.set_hexpand(true);
    if let Some(marker) = marker {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row.set_margin_start(4 + 18 * indent as i32);
        let m = gtk::Label::new(Some(marker));
        m.add_css_class("md-marker");
        m.set_valign(gtk::Align::Start);
        m.set_width_chars(if marker.chars().count() > 2 { 3 } else { 2 });
        m.set_xalign(1.0);
        row.append(&m);
        row.append(&label);
        row.upcast()
    } else {
        label.upcast()
    }
}

/// Whether two blocks share the exact same widget structure and only differ in their label's markup.
fn same_shell<'a>(a: &Block, b: &'a Block) -> Option<&'a str> {
    match (a, b) {
        (Block::Para(_), Block::Para(m)) | (Block::Heading(_), Block::Heading(m)) | (Block::Code(_), Block::Code(m)) => Some(m.as_str()),
        (Block::Item { depth: da, marker: ma, .. }, Block::Item { depth: db, marker: mb, markup }) if da == db && ma == mb => Some(markup.as_str()),
        _ => None,
    }
}

/// Sync widgets in `into` to `md`, keeping unchanged leading blocks intact and updating a growing tail block in place.
/// Returns `true` when any widget was created, updated, or removed.
pub fn render(into: &gtk::Box, prev: &mut Vec<Block>, md: &str, allow_file: bool) -> bool {
    let next = blocks(md, allow_file);
    let keep = prev.iter().zip(&next).take_while(|(a, b)| a == b).count();
    if keep == prev.len() && keep == next.len() {
        return false;
    }
    // Streaming fast path: only the previous last block's text grew (plus any new blocks appended after it).
    if prev.len() <= next.len()
        && keep + 1 == prev.len()
        && let Some(new_markup) = same_shell(&prev[keep], &next[keep])
        && let Some(last) = into.last_child()
    {
        let label = match &next[keep] {
            Block::Item { .. } => last.last_child().and_downcast::<gtk::Label>(),
            _ => last.downcast::<gtk::Label>().ok(),
        };
        if let Some(label) = label {
            apply_markup(&label, new_markup);
            for block in &next[prev.len()..] {
                into.append(&widget_for(block));
            }
            *prev = next;
            return true;
        }
    }
    // Remove only the trailing widgets past the unchanged prefix.
    let mut to_remove = prev.len() - keep;
    while to_remove > 0 {
        if let Some(last) = into.last_child() {
            into.remove(&last);
        }
        to_remove -= 1;
    }
    for block in &next[keep..] {
        into.append(&widget_for(block));
    }
    *prev = next;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changed_document_is_a_link_over_its_lines_in_two_colours() {
        let shown = "[Notes/Ferry trip.md](file:///home/o/Documents/Notes/Ferry%20trip.md) +1 −1\n```diff\n-Leaves at <nine>.\n+Leaves at ten.\n⋯\n```\n\nMoved, see [the site](https://example.com).";
        let b = blocks(shown, true);
        assert_eq!(b[0], Block::Para("<a href=\"file:///home/o/Documents/Notes/Ferry%20trip.md\">Notes/Ferry trip.md</a> +1 −1".into()));
        assert_eq!(
            b[1],
            Block::Code(
                "<span foreground=\"#f85149\">-Leaves at &lt;nine&gt;.</span>\n<span foreground=\"#3fb950\">+Leaves at ten.</span>\n⋯".into()
            )
        );
        for block in &b {
            let (Block::Para(m) | Block::Code(m) | Block::Heading(m)) = block else { panic!("{block:?}") };
            assert!(valid_markup(m), "{m}");
        }
        // Enter opens the document, not a web page the answer names.
        assert_eq!(last_document(shown).as_deref(), Some("file:///home/o/Documents/Notes/Ferry%20trip.md"));
        assert_eq!(last_document("Nothing changed, see [the site](https://example.com)."), None);
        // Any other code block is as it was written.
        assert_eq!(blocks("```\n+not a diff\n```", true)[0], Block::Code("+not a diff".into()));
    }

    #[test]
    fn unsafe_schemes_remote_file_links_and_non_markdown_documents_are_rejected() {
        assert_eq!(blocks("[click](javascript:alert(1))", true)[0], Block::Para("click".into()));
        assert_eq!(blocks("[click](data:text/html,hi)", true)[0], Block::Para("click".into()));
        assert_eq!(blocks("[file](file:///home/o/Documents/a.md)", false)[0], Block::Para("file".into()));
        assert_eq!(blocks("[unc](file://evil.example/share/a.md)", true)[0], Block::Para("unc".into()));
        assert_eq!(blocks("[up](file:///home/o/Documents/../etc/passwd)", true)[0], Block::Para("up".into()));
        assert_eq!(blocks("[mail](mailto:hi@example.com)", false)[0], Block::Para("<a href=\"mailto:hi@example.com\">mail</a>".into()));
        assert_eq!(last_document("[run](file:///tmp/evil.desktop)"), None);
        assert_eq!(last_document("[up](file:///home/o/../etc/passwd.md)"), None);
    }

    #[test]
    fn emphasis_and_unclosed_markup() {
        let b = blocks("Boil it **one minute**.", true);
        let Block::Para(m) = &b[0] else { panic!("{b:?}") };
        assert_eq!(m, "Boil it <b>one minute</b>.");
        assert!(valid_markup(m));
        assert!(!valid_markup("<b>half"), "unclosed markup is refused");
    }

    #[test]
    fn lists_headings_and_escaping() {
        let b = blocks("### Steps\n1. Fill <1 L> & stir\n\n   Continue carefully with <machine>.\n2. Wait\n\n- note", true);
        assert_eq!(b[0], Block::Heading("Steps".into()));
        assert_eq!(b[1], Block::Item { depth: 0, marker: "1.".into(), markup: "Fill &lt;1 L&gt; &amp; stir".into() });
        assert_eq!(b[2], Block::Item { depth: 0, marker: "".into(), markup: "Continue carefully with &lt;machine&gt;.".into() });
        assert!(matches!(&b[3], Block::Item { marker, .. } if marker == "2."));
        assert!(matches!(&b[4], Block::Item { marker, .. } if marker == "•"));
    }

    #[test]
    fn push_escaped_matches_glib_and_same_shell_detects_matching_blocks() {
        for sample in ["plain ascii", "a < b & c > \"d\" 'e'", "café — … ·", "ctrl\x07\x7f\u{0085}ok"] {
            let mut out = String::new();
            push_escaped(&mut out, sample);
            assert_eq!(out, glib::markup_escape_text(sample).as_str(), "sample={sample:?}");
        }
        assert_eq!(same_shell(&Block::Para("a".into()), &Block::Para("ab".into())), Some("ab"));
        assert_eq!(
            same_shell(
                &Block::Item { depth: 0, marker: "1.".into(), markup: "a".into() },
                &Block::Item { depth: 0, marker: "1.".into(), markup: "ab".into() },
            ),
            Some("ab")
        );
        assert_eq!(
            same_shell(
                &Block::Item { depth: 0, marker: "1.".into(), markup: "a".into() },
                &Block::Item { depth: 1, marker: "1.".into(), markup: "ab".into() },
            ),
            None
        );
        assert_eq!(same_shell(&Block::Para("a".into()), &Block::Heading("a".into())), None);
    }
}
