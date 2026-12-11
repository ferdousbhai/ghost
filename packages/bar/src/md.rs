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

/// Whether a label can show this markup.
fn valid_markup(m: &str) -> bool {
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

fn blocks(md: &str) -> Vec<Block> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut lists: Vec<Option<u64>> = Vec::new();
    let mut in_item = false;
    let mut item_marker = String::new();
    let mut heading = false;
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
                            let esc = glib::markup_escape_text(line);
                            match line.as_bytes().first() {
                                Some(b'+') => {
                                    let _ = write!(buf, "<span foreground=\"{ADDED}\">{esc}</span>");
                                }
                                Some(b'-') => {
                                    let _ = write!(buf, "<span foreground=\"{REMOVED}\">{esc}</span>");
                                }
                                _ => buf.push_str(&esc),
                            }
                        }
                        buf
                    } else {
                        glib::markup_escape_text(trimmed).to_string()
                    };
                    out.push(Block::Code(markup));
                }
            }
            // A link is the label's own: a click opens it with the owner's program for it.
            Event::Start(Tag::Link { dest_url, .. }) => {
                let _ = write!(cur, "<a href=\"{}\">", glib::markup_escape_text(&dest_url));
            }
            Event::End(TagEnd::Link) => cur.push_str("</a>"),
            Event::Start(Tag::Strong) => cur.push_str("<b>"),
            Event::End(TagEnd::Strong) => cur.push_str("</b>"),
            Event::Start(Tag::Emphasis) => cur.push_str("<i>"),
            Event::End(TagEnd::Emphasis) => cur.push_str("</i>"),
            Event::Start(Tag::Strikethrough) => cur.push_str("<s>"),
            Event::End(TagEnd::Strikethrough) => cur.push_str("</s>"),
            Event::Code(t) => {
                let _ = write!(cur, "<tt>{}</tt>", glib::markup_escape_text(&t));
            }
            Event::Text(t) => match code.as_mut() {
                Some((c, _)) => c.push_str(&t),
                None => cur.push_str(&glib::markup_escape_text(&t)),
            },
            // Inline/block HTML (including angle-bracket placeholders like `<machine>`) is shown verbatim, escaped.
            Event::InlineHtml(t) | Event::Html(t) => match code.as_mut() {
                Some((c, _)) => c.push_str(&t),
                None => cur.push_str(&glib::markup_escape_text(&t)),
            },
            Event::SoftBreak => cur.push(' '),
            Event::HardBreak => cur.push('\n'),
            _ => {}
        }
    }
    flush(&mut cur, &mut out, heading, in_item, &lists, &mut item_marker);
    out
}

/// The last document the answer links to: a `file://` address, as a change to a document is shown (the daemon's
/// `changes.rs`). It is what Enter on an empty prompt opens.
pub fn last_document(md: &str) -> Option<String> {
    Parser::new(md)
        .filter_map(|event| match event {
            Event::Start(Tag::Link { dest_url, .. }) if dest_url.starts_with("file://") => Some(dest_url.to_string()),
            _ => None,
        })
        .last()
}

fn widget_for(block: &Block) -> gtk::Widget {
    let (markup, class, indent, marker) = match block {
        Block::Para(m) => (m.as_str(), "md-p", 0, None),
        Block::Heading(m) => (m.as_str(), "md-h", 0, None),
        Block::Item { depth, marker, markup } => (markup.as_str(), "md-li", *depth, Some(marker.as_str())),
        Block::Code(m) => (m.as_str(), "md-code", 0, None),
    };
    let label = omui::label("", class);
    if valid_markup(markup) {
        label.set_markup(markup);
    } else {
        label.set_text(markup); // half-written markup mid-stream: shown as text until it closes
    }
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

/// Sync widgets in `into` to `md`, keeping unchanged leading blocks intact so streaming ticks only rebuild the tail.
pub fn render(into: &gtk::Box, prev: &mut Vec<Block>, md: &str) {
    let next = blocks(md);
    let keep = prev.iter().zip(&next).take_while(|(a, b)| a == b).count();
    if keep == prev.len() && keep == next.len() {
        return;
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changed_document_is_a_link_over_its_lines_in_two_colours() {
        let shown = "[Notes/Ferry trip.md](file:///home/o/Documents/Notes/Ferry%20trip.md) +1 −1\n```diff\n-Leaves at <nine>.\n+Leaves at ten.\n⋯\n```\n\nMoved, see [the site](https://example.com).";
        let b = blocks(shown);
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
        assert_eq!(blocks("```\n+not a diff\n```")[0], Block::Code("+not a diff".into()));
    }

    #[test]
    fn emphasis_and_unclosed_markup() {
        let b = blocks("Boil it **one minute**.");
        let Block::Para(m) = &b[0] else { panic!("{b:?}") };
        assert_eq!(m, "Boil it <b>one minute</b>.");
        assert!(valid_markup(m));
        assert!(!valid_markup("<b>half"), "unclosed markup is refused");
    }

    #[test]
    fn lists_headings_and_escaping() {
        let b = blocks("### Steps\n1. Fill <1 L> & stir\n\n   Continue carefully with <machine>.\n2. Wait\n\n- note");
        assert_eq!(b[0], Block::Heading("Steps".into()));
        assert_eq!(b[1], Block::Item { depth: 0, marker: "1.".into(), markup: "Fill &lt;1 L&gt; &amp; stir".into() });
        assert_eq!(b[2], Block::Item { depth: 0, marker: "".into(), markup: "Continue carefully with &lt;machine&gt;.".into() });
        assert!(matches!(&b[3], Block::Item { marker, .. } if marker == "2."));
        assert!(matches!(&b[4], Block::Item { marker, .. } if marker == "•"));
    }
}
