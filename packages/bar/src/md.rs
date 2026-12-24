//! The assistant's Markdown as GTK labels and tables: paragraphs, headings, lists, tables, emphasis and code.

use std::fmt::Write as _;

use omui::gtk::{self, glib, prelude::*};

/// The colours of a line a document gained and one it lost.
const ADDED: &str = "#3fb950";
const REMOVED: &str = "#f85149";
const MAX_INLINE_DEPTH: usize = 16;

/// Column alignment in a GitHub-Flavored Markdown table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableAlign {
    Left,
    Center,
    Right,
}

/// One block of the answer: its Pango markup (or structured table) and how it is shown.
#[derive(Debug, PartialEq)]
pub enum Block {
    Para(String),
    Heading(String),
    Item { depth: usize, marker: String, markup: String },
    Code(String),
    Table { headers: Vec<String>, alignments: Vec<TableAlign>, rows: Vec<Vec<String>> },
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

/// Count leading columns (4-column tabs), stopping once `max_cols` would be exceeded.
fn strip_indent(line: &str, max_cols: usize) -> (usize, &str) {
    let (mut col, mut i, bytes) = (0, 0, line.as_bytes());
    while i < bytes.len() && col < max_cols {
        let step = match bytes[i] {
            b' ' => 1,
            b'\t' => 4 - (col % 4),
            _ => break,
        };
        if col + step > max_cols {
            break;
        }
        col += step;
        i += 1;
    }
    (col, &line[i..])
}

/// Strip leading blockquote `>` prefixes so quoted prose renders as normal blocks.
fn strip_blockquote(mut line: &str) -> &str {
    while let (indent, rest) = strip_indent(line, usize::MAX)
        && indent <= 3
        && let Some(after) = rest.strip_prefix('>')
    {
        line = after.strip_prefix([' ', '\t']).unwrap_or(after);
    }
    line
}

/// Parse a fenced code opening line (` ``` ` / ` ~~~ `, 3+ chars); returns `(fence_char, fence_len, is_diff)`.
fn parse_fence_open(rest: &str) -> Option<(u8, usize, bool)> {
    let ch = *rest.as_bytes().first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let len = rest.bytes().take_while(|&b| b == ch).count();
    let info = &rest[len..];
    if len < 3 || (ch == b'`' && info.as_bytes().contains(&b'`')) {
        return None;
    }
    Some((ch, len, info.split_whitespace().next() == Some("diff")))
}

fn is_fence_close(rest: &str, ch: u8, min_len: usize) -> bool {
    let run = rest.bytes().take_while(|&b| b == ch).count();
    run >= min_len && rest[run..].bytes().all(|b| b == b' ' || b == b'\t')
}

/// Parse an ATX heading (`#`..`######` followed by whitespace or EOL) and return its inner text.
fn parse_atx_heading(rest: &str) -> Option<&str> {
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    let after = rest.get(hashes..)?;
    if !(1..=6).contains(&hashes) || (!after.is_empty() && !matches!(after.as_bytes()[0], b' ' | b'\t')) {
        return None;
    }
    let trimmed = after.trim_matches([' ', '\t']);
    let body = trimmed.trim_end_matches('#');
    Some(if body.len() < trimmed.len() && (body.is_empty() || body.ends_with([' ', '\t'])) { body.trim_end_matches([' ', '\t']) } else { trimmed })
}

fn is_thematic_break(rest: &str) -> bool {
    let mut non_ws = rest.bytes().filter(|&b| b != b' ' && b != b'\t');
    let Some(ch) = non_ws.next().filter(|&b| matches!(b, b'-' | b'*' | b'_')) else { return false };
    let mut count = 1usize;
    for b in non_ws {
        if b != ch {
            return false;
        }
        count += 1;
    }
    count >= 3
}

/// Split a GFM table row into trimmed cell strings, respecting `\|` escapes and inline `` `...` `` spans.
fn split_table_cells(line: &str) -> Vec<String> {
    let trimmed = line.trim_matches([' ', '\t']);
    let trimmed = trimmed.strip_prefix('|').unwrap_or(trimmed);
    // Strip a single unescaped trailing `|`.
    let trimmed = if let Some(before) = trimmed.strip_suffix('|') {
        let backslashes = before.bytes().rev().take_while(|&b| b == b'\\').count();
        if backslashes % 2 == 0 { before } else { trimmed }
    } else {
        trimmed
    };
    let bytes = trimmed.as_bytes();
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if bytes.get(i + 1) == Some(&b'|') => {
                cur.push('|');
                i += 2;
            }
            b'`' => {
                let end = skip_code_span(bytes, i);
                cur.push_str(&trimmed[i..end]);
                i = end;
            }
            b'|' => {
                cells.push(cur.trim_matches([' ', '\t']).to_owned());
                cur.clear();
                i += 1;
            }
            _ => {
                let ch = trimmed[i..].chars().next().unwrap();
                cur.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    cells.push(cur.trim_matches([' ', '\t']).to_owned());
    cells
}

/// Parse a GFM table delimiter row (e.g. `|---|:---:|---:|`) into column alignments.
fn parse_table_delimiter(line: &str) -> Option<Vec<TableAlign>> {
    if !line.as_bytes().contains(&b'|') {
        return None;
    }
    let raw = split_table_cells(line);
    if raw.is_empty() {
        return None;
    }
    let mut aligns = Vec::with_capacity(raw.len());
    for cell in raw {
        if cell.is_empty() {
            return None;
        }
        let left = cell.starts_with(':');
        let right = cell.ends_with(':');
        let inner = cell.strip_prefix(':').unwrap_or(&cell);
        let inner = inner.strip_suffix(':').unwrap_or(inner);
        if inner.is_empty() || !inner.bytes().all(|b| b == b'-') {
            return None;
        }
        aligns.push(match (left, right) {
            (true, true) => TableAlign::Center,
            (false, true) => TableAlign::Right,
            _ => TableAlign::Left,
        });
    }
    Some(aligns)
}

/// Count visible characters in Pango markup (stripping tags and decoding standard entities) for column sizing.
fn plain_markup_len(markup: &str) -> usize {
    let mut count = 0usize;
    let mut chars = markup.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '<' {
            for c in chars.by_ref() {
                if c == '>' {
                    break;
                }
            }
        } else if ch == '&' {
            count += 1;
            for c in chars.by_ref() {
                if c == ';' {
                    break;
                }
            }
        } else {
            count += 1;
        }
    }
    count
}

struct ParsedItem<'a> {
    ordered: Option<u64>,
    delim: u8,
    marker_width: usize,
    content: &'a str,
}

/// Parse an ordered (`1. `) or unordered (`- `, `* `, `+ `) list marker.
fn parse_list_item(rest: &str) -> Option<ParsedItem<'_>> {
    let bytes = rest.as_bytes();
    let (ordered, delim, marker_len) = match *bytes.first()? {
        b @ (b'-' | b'*' | b'+') => (None, b, 1),
        b if b.is_ascii_digit() => {
            let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
            let delim = *bytes.get(digits)?;
            if digits > 9 || (delim != b'.' && delim != b')') {
                return None;
            }
            (Some(rest[..digits].parse().ok()?), delim, digits + 1)
        }
        _ => return None,
    };
    let after = &rest[marker_len..];
    if !after.is_empty() && !matches!(after.as_bytes()[0], b' ' | b'\t') {
        return None;
    }
    let (spaces, content) = strip_indent(after, usize::MAX);
    let pad = if content.is_empty() { 1 } else { spaces.min(4) };
    Some(ParsedItem { ordered, delim, marker_width: marker_len + pad, content })
}

fn format_code_block(body: &str, diff: bool) -> String {
    let trimmed = body.trim_end();
    let mut buf = String::with_capacity(trimmed.len());
    if !diff {
        push_escaped(&mut buf, trimmed);
        return buf;
    }
    // An added line and a removed one are told apart at a glance, on a dark theme or a light one.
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
}

/// Find the closing run of exactly `run_len` backticks starting from `from`.
fn find_code_span_close(bytes: &[u8], from: usize, run_len: usize) -> Option<usize> {
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            if i - start == run_len {
                return Some(start);
            }
        } else {
            i += 1;
        }
    }
    None
}

/// Advance past an inline code span starting at `i` (or past the unmatched backtick run).
fn skip_code_span(bytes: &[u8], i: usize) -> usize {
    let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
    find_code_span_close(bytes, i + run, run).map_or(i + run, |close| close + run)
}

fn unescape_dest(raw: &str) -> String {
    if !raw.as_bytes().contains(&b'\\') {
        return raw.to_owned();
    }
    let (bytes, mut out, mut i) = (raw.as_bytes(), String::with_capacity(raw.len()), 0);
    while i < bytes.len() {
        if bytes[i] == b'\\' && bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) {
            out.push(bytes[i + 1] as char);
            i += 2;
        } else {
            let ch = raw[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Scan `[label](dest)` starting at `start` (`bytes[start] == b'['`) in linear time.
/// Returns `(label, dest, end_index)`.
fn scan_link(s: &str, start: usize) -> Option<(&str, String, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&b'[') {
        return None;
    }
    let (mut i, mut depth) = (start + 1, 0usize);
    let close_bracket = loop {
        match *bytes.get(i)? {
            b'\\' if bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) => i += 2,
            b'`' => i = skip_code_span(bytes, i),
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' if depth == 0 => break i,
            b']' => {
                depth -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    };
    if bytes.get(close_bracket + 1) != Some(&b'(') {
        return None;
    }
    let mut j = close_bracket + 2;
    while bytes.get(j).is_some_and(|b| matches!(b, b' ' | b'\t' | b'\n')) {
        j += 1;
    }
    let dest = if bytes.get(j) == Some(&b'<') {
        j += 1;
        let dest_start = j;
        while let Some(&b) = bytes.get(j) {
            match b {
                b'\\' if bytes.get(j + 1).is_some_and(u8::is_ascii_punctuation) => j += 2,
                b'>' => break,
                b'\n' | b'<' => return None,
                _ => j += 1,
            }
        }
        if bytes.get(j) != Some(&b'>') {
            return None;
        }
        let d = unescape_dest(&s[dest_start..j]);
        j += 1;
        d
    } else {
        let (dest_start, mut parens) = (j, 0usize);
        while let Some(&b) = bytes.get(j) {
            match b {
                b'\\' if bytes.get(j + 1).is_some_and(u8::is_ascii_punctuation) => j += 2,
                b'(' if parens < 8 => {
                    parens += 1;
                    j += 1;
                }
                b'(' => return None,
                b')' if parens == 0 => break,
                b')' => {
                    parens -= 1;
                    j += 1;
                }
                b if b <= b' ' || b == 0x7f => break,
                _ => j += 1,
            }
        }
        if parens != 0 {
            return None;
        }
        unescape_dest(&s[dest_start..j])
    };
    // Optional whitespace and optional quoted/parenthesized title before `)`.
    let ws = j;
    while bytes.get(j).is_some_and(|b| matches!(b, b' ' | b'\t' | b'\n')) {
        j += 1;
    }
    if j > ws
        && let Some(&q) = bytes.get(j).filter(|b| matches!(b, b'"' | b'\'' | b'('))
    {
        let close = if q == b'(' { b')' } else { q };
        j += 1;
        while let Some(&b) = bytes.get(j) {
            if b == b'\\' && bytes.get(j + 1).is_some_and(u8::is_ascii_punctuation) {
                j += 2;
            } else if b == close {
                j += 1;
                break;
            } else {
                j += 1;
            }
        }
        while bytes.get(j).is_some_and(|b| matches!(b, b' ' | b'\t' | b'\n')) {
            j += 1;
        }
    }
    (bytes.get(j) == Some(&b')')).then(|| (&s[start + 1..close_bracket], dest, j + 1))
}

/// Scan `<https://...>`, `<http://...>`, `<mailto:...>`, or `<file:///...>` autolinks.
fn scan_autolink(s: &str, start: usize, allow_file: bool) -> Option<(&str, usize)> {
    let bytes = s.as_bytes();
    let mut i = start + 1;
    while let Some(&b) = bytes.get(i) {
        match b {
            b'>' => {
                let inner = &s[start + 1..i];
                return allowed_url(inner, allow_file).then_some((inner, i + 1));
            }
            b'<' | b'\n' | b' ' | b'\t' => return None,
            _ => i += 1,
        }
    }
    None
}

/// Find the closing run for `*`, `_`, or `~` emphasis/strong/strikethrough, skipping code spans and link URLs.
fn find_emph_close(s: &str, from: usize, ch: u8, width: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) => i += 2,
            b'`' => i = skip_code_span(bytes, i),
            b'[' => i = scan_link(s, i).map_or(i + 1, |(_, _, end)| end),
            b if b == ch => {
                let start = i;
                while i < bytes.len() && bytes[i] == ch {
                    i += 1;
                }
                let run = i - start;
                if start == from || s[..start].chars().next_back().is_none_or(char::is_whitespace) {
                    continue;
                }
                if ch == b'_' && s[start + width.min(run)..].chars().next().is_some_and(char::is_alphanumeric) {
                    continue;
                }
                let ok = match (ch, width) {
                    (b'~', w) => run == w,
                    (_, 1) => run == 1 || run == 3,
                    (_, 2) => run == 2 || run == 3,
                    (_, 3) => run >= 3,
                    _ => false,
                };
                if ok {
                    return Some(start);
                }
            }
            _ => i += 1,
        }
    }
    None
}

/// Render Markdown inline text into Pango markup, optionally recording every link destination visited.
fn push_inline(out: &mut String, s: &str, allow_file: bool, in_link: bool, depth: usize, on_link: &mut impl FnMut(&str)) {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                let spaces = s[..i].bytes().rev().take_while(|&b| b == b' ').count();
                if spaces >= 2 {
                    let trim = spaces.min(out.bytes().rev().take_while(|&b| b == b' ').count());
                    out.truncate(out.len() - trim);
                    out.push('\n');
                } else {
                    if spaces == 1 && out.ends_with(' ') {
                        out.pop();
                    }
                    out.push(' ');
                }
                i += 1;
            }
            b'\\' if bytes.get(i + 1) == Some(&b'\n') => {
                out.push('\n');
                i += 2;
            }
            b'\\' if bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) => {
                push_escaped(out, &s[i + 1..i + 2]);
                i += 2;
            }
            b'`' => {
                let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                if let Some(close) = find_code_span_close(bytes, i + run, run) {
                    let raw = &s[i + run..close];
                    let norm = if raw.as_bytes().contains(&b'\n') { raw.replace('\n', " ") } else { raw.to_owned() };
                    let trimmed = if norm.len() >= 2 && norm.starts_with(' ') && norm.ends_with(' ') && norm.bytes().any(|b| b != b' ') {
                        &norm[1..norm.len() - 1]
                    } else {
                        norm.as_str()
                    };
                    out.push_str("<tt>");
                    push_escaped(out, trimmed);
                    out.push_str("</tt>");
                    i = close + run;
                } else {
                    out.push_str(&s[i..i + run]);
                    i += run;
                }
            }
            b'!' if bytes.get(i + 1) == Some(&b'[') => {
                if let Some((alt, _, end)) = scan_link(s, i + 1) {
                    if depth < MAX_INLINE_DEPTH {
                        push_inline(out, alt, allow_file, in_link, depth + 1, on_link);
                    } else {
                        push_escaped(out, alt);
                    }
                    i = end;
                } else {
                    out.push('!');
                    i += 1;
                }
            }
            b'[' => {
                if let Some((label, dest, end)) = scan_link(s, i) {
                    on_link(&dest);
                    let open = !in_link && allowed_url(&dest, allow_file);
                    if open {
                        out.push_str("<a href=\"");
                        push_escaped(out, &dest);
                        out.push_str("\">");
                    }
                    if depth < MAX_INLINE_DEPTH {
                        push_inline(out, label, allow_file, in_link || open, depth + 1, on_link);
                    } else {
                        push_escaped(out, label);
                    }
                    if open {
                        out.push_str("</a>");
                    }
                    i = end;
                } else {
                    out.push('[');
                    i += 1;
                }
            }
            b'<' => {
                if let Some((url, end)) = scan_autolink(s, i, allow_file) {
                    on_link(url);
                    if !in_link {
                        out.push_str("<a href=\"");
                        push_escaped(out, url);
                        out.push_str("\">");
                        push_escaped(out, url);
                        out.push_str("</a>");
                    } else {
                        push_escaped(out, url);
                    }
                    i = end;
                } else {
                    out.push_str("&lt;");
                    i += 1;
                }
            }
            b'~' if depth < MAX_INLINE_DEPTH => {
                let run = bytes[i..].iter().take_while(|&&b| b == b'~').count();
                if run == 2
                    && !s[i + 2..].chars().next().is_none_or(char::is_whitespace)
                    && let Some(close) = find_emph_close(s, i + 2, b'~', 2)
                {
                    out.push_str("<s>");
                    push_inline(out, &s[i + 2..close], allow_file, in_link, depth + 1, on_link);
                    out.push_str("</s>");
                    i = close + 2;
                } else {
                    out.push_str(&s[i..i + run]);
                    i += run;
                }
            }
            b'*' | b'_' if depth < MAX_INLINE_DEPTH => {
                let ch = bytes[i];
                let run = bytes[i..].iter().take_while(|&&b| b == ch).count();
                let can_open = (ch != b'_' || !s[..i].chars().next_back().is_some_and(char::is_alphanumeric))
                    && !s[i + run..].chars().next().is_none_or(char::is_whitespace);
                let widths: &[usize] = match run {
                    1 => &[1],
                    2 => &[2],
                    _ => &[3, 2, 1],
                };
                if can_open && let Some((w, close)) = widths.iter().find_map(|&w| find_emph_close(s, i + w, ch, w).map(|c| (w, c))) {
                    let (open_tag, close_tag) = match w {
                        1 => ("<i>", "</i>"),
                        2 => ("<b>", "</b>"),
                        _ => ("<i><b>", "</b></i>"),
                    };
                    out.push_str(open_tag);
                    push_inline(out, &s[i + w..close], allow_file, in_link, depth + 1, on_link);
                    out.push_str(close_tag);
                    i = close + w;
                } else {
                    out.push_str(&s[i..i + run]);
                    i += run;
                }
            }
            _ => {
                let start = i;
                i += 1;
                while i < bytes.len() && !matches!(bytes[i], b'\n' | b'\\' | b'`' | b'!' | b'[' | b'<' | b'~' | b'*' | b'_') {
                    i += 1;
                }
                push_escaped(out, &s[start..i]);
            }
        }
    }
}

struct ListLevel {
    marker_col: usize,
    content_col: usize,
    ordered: Option<u64>,
    delim: u8,
}

fn push_list_level(lists: &mut Vec<ListLevel>, indent: usize, item: &ParsedItem<'_>) -> String {
    lists.push(ListLevel { marker_col: indent, content_col: indent + item.marker_width, ordered: item.ordered.map(|n| n + 1), delim: item.delim });
    item.ordered.map_or_else(|| "•".into(), |n| format!("{n}."))
}

fn pop_lists_to(lists: &mut Vec<ListLevel>, indent: usize, in_item: &mut bool, item_marker: &mut String, clear_marker: bool) {
    while lists.last().is_some_and(|l| indent < l.content_col) {
        lists.pop();
    }
    *in_item = !lists.is_empty();
    if clear_marker || !*in_item {
        item_marker.clear();
    }
}

fn render_inline(text: &str, allow_file: bool, on_link: &mut impl FnMut(&str)) -> String {
    let mut rendered = String::with_capacity(text.len());
    push_inline(&mut rendered, text, allow_file, false, 0, on_link);
    rendered.trim().to_owned()
}

fn join_para_lines(para: &mut Vec<String>) -> String {
    let mut joined = String::new();
    for (idx, line) in para.iter().enumerate() {
        if idx > 0 {
            joined.push('\n');
            joined.push_str(line.trim_start_matches([' ', '\t']));
        } else {
            joined.push_str(line);
        }
    }
    para.clear();
    joined
}

fn flush_para(
    para: &mut Vec<String>,
    out: &mut Vec<Block>,
    in_item: bool,
    lists: &[ListLevel],
    marker: &mut String,
    allow_file: bool,
    on_link: &mut impl FnMut(&str),
) {
    if para.is_empty() {
        return;
    }
    let markup = render_inline(&join_para_lines(para), allow_file, on_link);
    if markup.is_empty() {
        return;
    }
    out.push(if in_item {
        // Only the first paragraph of a list item carries its bullet/number; later paragraphs stay indented.
        Block::Item { depth: lists.len().saturating_sub(1), marker: std::mem::take(marker), markup }
    } else {
        Block::Para(markup)
    });
}

fn parse_blocks(md: &str, allow_file: bool, on_link: &mut impl FnMut(&str)) -> Vec<Block> {
    let lines: Vec<&str> = md.split('\n').collect();
    let mut out = Vec::new();
    let mut para: Vec<String> = Vec::new();
    let mut lists: Vec<ListLevel> = Vec::new();
    let mut in_item = false;
    let mut item_marker = String::new();
    let mut after_blank = false;
    let mut fence: Option<(u8, usize, usize, bool, Vec<String>)> = None;

    let mut idx = 0;
    while idx < lines.len() {
        let raw = lines[idx].strip_suffix('\r').unwrap_or(lines[idx]);
        if let Some((fch, flen, findent, is_diff, ref mut body)) = fence {
            let (indent, rest) = strip_indent(raw, usize::MAX);
            if indent <= findent + 3 && is_fence_close(rest, fch, flen) {
                out.push(Block::Code(format_code_block(&body.join("\n"), is_diff)));
                fence = None;
            } else {
                body.push(strip_indent(raw, findent).1.to_owned());
            }
            idx += 1;
            continue;
        }

        let line = strip_blockquote(raw);
        if line.trim().is_empty() {
            flush_para(&mut para, &mut out, in_item, &lists, &mut item_marker, allow_file, on_link);
            after_blank = true;
            idx += 1;
            continue;
        }

        let (indent, rest) = strip_indent(line, usize::MAX);
        let base_indent = lists.last().map_or(0, |l| l.content_col);
        let rel_indent = indent.saturating_sub(base_indent);

        // Setext heading underline right under a top-level paragraph.
        let setext = rest.trim_end_matches([' ', '\t']);
        if !para.is_empty()
            && !after_blank
            && lists.is_empty()
            && indent <= 3
            && let Some(&ch) = setext.as_bytes().first().filter(|b| matches!(b, b'=' | b'-'))
            && setext.bytes().all(|b| b == ch)
        {
            let markup = render_inline(&join_para_lines(&mut para), allow_file, on_link);
            if !markup.is_empty() {
                out.push(Block::Heading(markup));
            }
            idx += 1;
            continue;
        }

        // Fenced code block.
        if rel_indent <= 3
            && let Some((fch, flen, is_diff)) = parse_fence_open(rest)
        {
            flush_para(&mut para, &mut out, in_item, &lists, &mut item_marker, allow_file, on_link);
            if after_blank {
                pop_lists_to(&mut lists, indent, &mut in_item, &mut item_marker, false);
            }
            after_blank = false;
            fence = Some((fch, flen, indent, is_diff, Vec::new()));
            idx += 1;
            continue;
        }

        // ATX heading.
        if rel_indent <= 3
            && let Some(text) = parse_atx_heading(rest)
        {
            flush_para(&mut para, &mut out, in_item, &lists, &mut item_marker, allow_file, on_link);
            pop_lists_to(&mut lists, indent, &mut in_item, &mut item_marker, true);
            after_blank = false;
            let markup = render_inline(text, allow_file, on_link);
            if !markup.is_empty() {
                out.push(Block::Heading(markup));
            }
            idx += 1;
            continue;
        }

        // Thematic break (`---`, `***`, `___`), checked before list items so `- - -` isn't a bullet.
        if rel_indent <= 3 && is_thematic_break(rest) {
            flush_para(&mut para, &mut out, in_item, &lists, &mut item_marker, allow_file, on_link);
            pop_lists_to(&mut lists, indent, &mut in_item, &mut item_marker, true);
            after_blank = false;
            idx += 1;
            continue;
        }

        // GitHub-Flavored Markdown table (header row + `|---|` delimiter row + 0+ body rows).
        if rel_indent <= 3
            && rest.as_bytes().contains(&b'|')
            && idx + 1 < lines.len()
            && let next_raw = lines[idx + 1].strip_suffix('\r').unwrap_or(lines[idx + 1])
            && let (_, next_rest) = strip_indent(strip_blockquote(next_raw), usize::MAX)
            && let Some(alignments) = parse_table_delimiter(next_rest)
            && let raw_headers = split_table_cells(rest)
            && raw_headers.len() == alignments.len()
        {
            flush_para(&mut para, &mut out, in_item, &lists, &mut item_marker, allow_file, on_link);
            pop_lists_to(&mut lists, indent, &mut in_item, &mut item_marker, true);
            after_blank = false;
            let col_count = alignments.len();
            let headers = raw_headers.iter().map(|c| render_inline(c, allow_file, on_link)).collect();
            let mut rows = Vec::new();
            idx += 2;
            while idx < lines.len() {
                let b_raw = lines[idx].strip_suffix('\r').unwrap_or(lines[idx]);
                let b_line = strip_blockquote(b_raw);
                if b_line.trim().is_empty() {
                    break;
                }
                let (_, b_rest) = strip_indent(b_line, usize::MAX);
                if !b_rest.as_bytes().contains(&b'|')
                    || parse_fence_open(b_rest).is_some()
                    || parse_atx_heading(b_rest).is_some()
                    || is_thematic_break(b_rest)
                {
                    break;
                }
                let mut cells = split_table_cells(b_rest);
                cells.truncate(col_count);
                while cells.len() < col_count {
                    cells.push(String::new());
                }
                rows.push(cells.iter().map(|c| render_inline(c, allow_file, on_link)).collect());
                idx += 1;
            }
            out.push(Block::Table { headers, alignments, rows });
            continue;
        }

        // List item (ordered or unordered), supporting nested lists and multi-paragraph items.
        if let Some(item) = parse_list_item(rest) {
            let is_sibling = lists.last().is_some_and(|l| indent < l.content_col);
            let can_interrupt = is_sibling || para.is_empty() || after_blank || item.ordered.is_none() || item.ordered == Some(1);
            if can_interrupt && (lists.is_empty() || indent <= base_indent + 3) {
                flush_para(&mut para, &mut out, in_item, &lists, &mut item_marker, allow_file, on_link);
                after_blank = false;
                if lists.last().is_some_and(|l| indent >= l.content_col) {
                    item_marker = push_list_level(&mut lists, indent, &item);
                } else {
                    while lists.last().is_some_and(|l| indent < l.marker_col) {
                        lists.pop();
                    }
                    if let Some(top) = lists.last_mut().filter(|l| l.delim == item.delim && l.ordered.is_some() == item.ordered.is_some()) {
                        top.content_col = indent + item.marker_width;
                        item_marker = match top.ordered.as_mut() {
                            Some(n) => {
                                let m = format!("{n}.");
                                *n += 1;
                                m
                            }
                            None => "•".into(),
                        };
                    } else {
                        lists.pop();
                        item_marker = push_list_level(&mut lists, indent, &item);
                    }
                }
                in_item = true;
                if !item.content.is_empty() {
                    para.push(item.content.to_owned());
                }
                idx += 1;
                continue;
            }
        }

        // Plain paragraph line (or indented continuation paragraph of a list item).
        if after_blank || para.is_empty() {
            pop_lists_to(&mut lists, indent, &mut in_item, &mut item_marker, false);
        }
        after_blank = false;
        para.push(rest.to_owned());
        idx += 1;
    }

    if let Some((_, _, _, is_diff, body)) = fence {
        out.push(Block::Code(format_code_block(&body.join("\n"), is_diff)));
    }
    flush_para(&mut para, &mut out, in_item, &lists, &mut item_marker, allow_file, on_link);
    out
}

fn blocks(md: &str, allow_file: bool) -> Vec<Block> {
    parse_blocks(md, allow_file, &mut |_| {})
}

/// The last document the answer links to: a local `file:///` Markdown document, as a change to a document is
/// shown (the daemon's `changes.rs`). It is what Enter on an empty prompt opens.
pub fn last_document(md: &str) -> Option<String> {
    let mut last = None;
    parse_blocks(md, true, &mut |dest| {
        if dest.starts_with("file:///") && allowed_url(dest, true) && dest.to_ascii_lowercase().ends_with(".md") {
            last = Some(dest.to_owned());
        }
    });
    last
}

fn apply_markup(label: &gtk::Label, markup: &str) {
    if valid_markup(markup) {
        label.set_markup(markup);
    } else {
        label.set_text(markup); // half-written markup mid-stream: shown as text until it closes
    }
}

fn table_widget(headers: &[String], alignments: &[TableAlign], rows: &[Vec<String>]) -> gtk::Widget {
    let col_count = headers.len().max(1);
    let mut col_max = vec![1usize; col_count];
    for (c, h) in headers.iter().enumerate() {
        col_max[c] = col_max[c].max(plain_markup_len(h));
    }
    for row in rows {
        for (c, cell) in row.iter().enumerate().take(col_count) {
            col_max[c] = col_max[c].max(plain_markup_len(cell));
        }
    }
    let budget_per_col = (52 / col_count).clamp(4, 18);

    let grid = gtk::Grid::new();
    grid.add_css_class("md-table-grid");
    grid.set_column_homogeneous(false);
    grid.set_row_homogeneous(false);
    grid.set_hexpand(true);

    let attach_cell = |grid_row: i32, col: usize, markup: &str, is_header: bool, is_alt: bool| {
        let cell_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        cell_box.add_css_class(if is_header { "md-th" } else { "md-td" });
        if is_alt {
            cell_box.add_css_class("md-td-alt");
        }
        if col > 0 {
            cell_box.add_css_class("md-col-sep");
        }
        if !is_header && grid_row > 1 {
            cell_box.add_css_class("md-row-sep");
        }
        cell_box.set_hexpand(true);
        cell_box.set_halign(gtk::Align::Fill);
        cell_box.set_valign(gtk::Align::Fill);

        let align = alignments.get(col).copied().unwrap_or(TableAlign::Left);
        let min_chars = col_max[col].min(budget_per_col).max(1) as i32;
        let nat_chars = col_max[col].clamp(min_chars as usize, 36) as i32;

        let label = omui::label("", if is_header { "md-th-text" } else { "md-td-text" });
        apply_markup(&label, markup);
        label.set_wrap(true);
        label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        label.set_selectable(true);
        label.set_hexpand(true);
        label.set_valign(gtk::Align::Start);
        label.set_width_chars(min_chars);
        label.set_max_width_chars(nat_chars);
        label.set_xalign(match align {
            TableAlign::Left => 0.0,
            TableAlign::Center => 0.5,
            TableAlign::Right => 1.0,
        });
        label.set_justify(match align {
            TableAlign::Left => gtk::Justification::Left,
            TableAlign::Center => gtk::Justification::Center,
            TableAlign::Right => gtk::Justification::Right,
        });
        cell_box.append(&label);
        grid.attach(&cell_box, col as i32, grid_row, 1, 1);
    };

    for (c, h) in headers.iter().enumerate() {
        attach_cell(0, c, h, true, false);
    }
    for (r, row) in rows.iter().enumerate() {
        for c in 0..col_count {
            let cell = row.get(c).map_or("", String::as_str);
            attach_cell((r + 1) as i32, c, cell, false, r % 2 == 1);
        }
    }

    let frame = gtk::Box::new(gtk::Orientation::Vertical, 0);
    frame.add_css_class("md-table");
    frame.set_overflow(gtk::Overflow::Hidden);
    frame.set_hexpand(true);
    frame.append(&grid);
    frame.upcast()
}

fn widget_for(block: &Block) -> gtk::Widget {
    if let Block::Table { headers, alignments, rows } = block {
        return table_widget(headers, alignments, rows);
    }
    let (markup, class, indent, marker) = match block {
        Block::Para(m) => (m.as_str(), "md-p", 0, None),
        Block::Heading(m) => (m.as_str(), "md-h", 0, None),
        Block::Item { depth, marker, markup } => (markup.as_str(), "md-li", *depth, Some(marker.as_str())),
        Block::Code(m) => (m.as_str(), "md-code", 0, None),
        Block::Table { .. } => unreachable!(),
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
    fn inline_spans_fences_nested_lists_and_code_ignored_by_last_document() {
        // Inline formatting, snake_case preservation, code spans, strikethrough, escapes, balanced-paren URLs.
        let b = blocks(
            "Use `foo_bar` and snake_case_var with *em*, **bold**, ~~old~~, \\*lit\\*, [wiki](https://en.wikipedia.org/wiki/Foo_(bar)).",
            true,
        );
        assert_eq!(
            b[0],
            Block::Para(
                "Use <tt>foo_bar</tt> and snake_case_var with <i>em</i>, <b>bold</b>, <s>old</s>, *lit*, <a href=\"https://en.wikipedia.org/wiki/Foo_(bar)\">wiki</a>."
                    .into()
            )
        );
        // 4-backtick diff fence wrapping a nested 3-backtick fence (as changes.rs emits).
        let nested_diff = "````diff\n-old\n+```sh\n+date\n+```\n````";
        assert_eq!(
            blocks(nested_diff, true)[0],
            Block::Code(
                "<span foreground=\"#f85149\">-old</span>\n<span foreground=\"#3fb950\">+```sh</span>\n<span foreground=\"#3fb950\">+date</span>\n<span foreground=\"#3fb950\">+```</span>"
                    .into()
            )
        );
        // Nested lists and unclosed streaming fence produce valid markup.
        let nested = "- parent\n  - child\n    1. grand\n\n```rust\nlet x = 1 < 2;";
        let nb = blocks(nested, true);
        assert_eq!(nb[0], Block::Item { depth: 0, marker: "•".into(), markup: "parent".into() });
        assert_eq!(nb[1], Block::Item { depth: 1, marker: "•".into(), markup: "child".into() });
        assert_eq!(nb[2], Block::Item { depth: 2, marker: "1.".into(), markup: "grand".into() });
        assert_eq!(nb[3], Block::Code("let x = 1 &lt; 2;".into()));
        // Links inside code blocks or inline code spans are ignored by last_document.
        let doc = "[real](file:///home/o/a.md)\n```\n[fake](file:///home/o/b.md)\n```\n`[inline](file:///home/o/c.md)`";
        assert_eq!(last_document(doc).as_deref(), Some("file:///home/o/a.md"));
        // Hard breaks and soft breaks, plus non-ASCII after backslash never panics.
        assert_eq!(blocks("a  \nb\\\nc\nd", true)[0], Block::Para("a\nb\nc d".into()));
        assert_eq!(
            blocks("**caf\\é** [\\é](https://example.com \"\\é\")", true)[0],
            Block::Para("<b>caf\\é</b> <a href=\"https://example.com\">\\é</a>".into())
        );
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

    #[test]
    fn gfm_tables_parse_alignments_inline_formatting_and_escaped_pipes() {
        let md = "Summary:\n| Element | Earlier Renders | Dry-Deck | Cost |\n|---|:---:|---|---:|\n| **Roof** | Wave `a | b` | Flat \\| mono | ~$2k |\n| **Deck** | Pool | Timber [plan](file:///home/o/plan.md) |\n\nAfter.";
        let b = blocks(md, true);
        assert_eq!(b.len(), 3, "{b:?}");
        assert_eq!(b[0], Block::Para("Summary:".into()));
        assert_eq!(
            b[1],
            Block::Table {
                headers: vec!["Element".into(), "Earlier Renders".into(), "Dry-Deck".into(), "Cost".into()],
                alignments: vec![TableAlign::Left, TableAlign::Center, TableAlign::Left, TableAlign::Right],
                rows: vec![
                    vec!["<b>Roof</b>".into(), "Wave <tt>a | b</tt>".into(), "Flat | mono".into(), "~$2k".into()],
                    vec!["<b>Deck</b>".into(), "Pool".into(), "Timber <a href=\"file:///home/o/plan.md\">plan</a>".into(), "".into(),],
                ],
            }
        );
        assert_eq!(b[2], Block::Para("After.".into()));
        assert_eq!(last_document(md).as_deref(), Some("file:///home/o/plan.md"));
        assert_eq!(plain_markup_len("<b>Roof</b> &amp; &lt;deck&gt;"), 13);
        // Header/delimiter column mismatch falls back to plain paragraph instead of corrupting output.
        assert!(matches!(blocks("| a | b |\n|---|\n| 1 | 2 |", true)[0], Block::Para(_)));
    }
}
