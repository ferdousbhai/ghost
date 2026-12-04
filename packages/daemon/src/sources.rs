//! What the ghost looked at in a turn (CONTRACTS.md "Sources"): the items its commands showed it, which a client
//! draws as cards under the answer. The model is told none of this and asked for none of it. Each of the owner's
//! apps says what its command showed, a line an item, in the file `GHOST_SOURCES` names; a file of the owner's
//! documents that a command names is one too. Which of them the answer is about is told from the answer itself.
use crate::text;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The variable a turn's commands are given: the file an app adds its lines to.
pub const VARIABLE: &str = "GHOST_SOURCES";
/// That file's name, in the conversation's directory.
const FILE: &str = ".sources.jsonl";
/// As many lines of it as are read, and as much of each.
const LINES: usize = 400;
const LINE: usize = 8_000;
/// The cards an answer has, and those folded under them.
pub const CITED: usize = 6;
pub const ALSO: usize = 12;
/// The app a file of the owner's documents is said to be from.
pub const FILES: &str = "files";

/// One item a command showed.
#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    /// The app that holds it, by its command's name.
    pub app: String,
    /// What tells it from the app's other items; a file's path.
    pub id: String,
    /// Read in full, not only listed among a search's results.
    pub read: bool,
    pub title: String,
    /// Who it is from, or where it is: a sender, a chat, a calendar, a folder.
    pub from: Option<String>,
    /// When it is of, in Unix milliseconds.
    pub at: Option<i64>,
    /// Its first words.
    pub text: Option<String>,
}

impl Source {
    pub fn to_json(&self) -> Value {
        let mut value = json!({ "app": self.app, "id": self.id, "read": self.read, "title": self.title });
        for (key, field) in [("from", &self.from), ("text", &self.text)] {
            if let Some(field) = field {
                value[key] = json!(field);
            }
        }
        if let Some(at) = self.at {
            value["at"] = json!(at);
        }
        value
    }

    /// The item a line or a logged value says, its words clipped; None when it names no app, item or title. A
    /// line says `how` (`read` or `listed`); the log says `read`.
    pub fn from_json(value: &Value) -> Option<Self> {
        let words = |key: &str, most: usize| {
            let said = value.get(key)?.as_str()?.split_whitespace().collect::<Vec<_>>().join(" ");
            (!said.is_empty()).then(|| text::prefix(&said, most).to_string())
        };
        // An app is a command's name and nothing else: it is what a client runs to open the item.
        let app = words("app", 40).filter(|app| app.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))?;
        let id = value.get("id")?.as_str().filter(|id| !id.is_empty() && id.len() <= 1_000)?.to_string();
        Some(Self {
            app,
            id,
            read: value["how"] == "read" || value["read"] == true,
            title: words("title", 160)?,
            from: words("from", 80),
            at: value.get("at").and_then(Value::as_i64),
            text: words("text", 240),
        })
    }
}

pub fn file(dir: &Path) -> PathBuf {
    dir.join(FILE)
}

/// Before a pass: nothing has been shown yet.
pub fn start(dir: &Path) {
    let _ = std::fs::remove_file(file(dir));
}

/// What the apps said their commands showed, in the order they said it.
pub fn said(dir: &Path) -> Vec<Source> {
    let Ok(lines) = std::fs::read_to_string(file(dir)) else { return Vec::new() };
    lines
        .lines()
        .filter(|line| line.len() <= LINE)
        .take(LINES)
        .filter_map(|line| Source::from_json(&serde_json::from_str(line).ok()?))
        // A file is the daemon's own to say (`named`): no line stands in for one.
        .filter(|source| source.app != FILES)
        .collect()
}

/// A command's words, as a shell would split them: quotes and backslashes kept a path with spaces in one.
fn words(command: &str) -> Vec<String> {
    let (mut out, mut word, mut quote, mut any) = (Vec::new(), String::new(), None::<char>, false);
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') | (None, '\\') => word.extend(chars.next()),
            (Some(_), c) => word.push(c),
            (None, '\'' | '"') => (quote, any) = (Some(c), true),
            (None, c) if c.is_whitespace() || matches!(c, ';' | '|' | '&' | '<' | '>' | '(' | ')') => {
                if any || !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
                any = false;
            }
            (None, c) => word.push(c),
        }
    }
    if any || !word.is_empty() {
        out.push(word);
    }
    out
}

/// The files of the owner's documents that the commands name, each read: the ghost named it itself. Not one it
/// changed (`changed`), which the answer shows as a change already, and no hidden one.
pub fn named(commands: &[&str], documents: &Path, home: &Path, changed: &[&str]) -> Vec<Source> {
    let mut found: Vec<Source> = Vec::new();
    for word in commands.iter().flat_map(|command| words(command)) {
        let path = match word.strip_prefix("~/").or_else(|| word.strip_prefix("$HOME/")) {
            Some(under) => home.join(under),
            None => PathBuf::from(&word),
        };
        let Ok(under) = path.strip_prefix(documents) else { continue };
        let hidden = under.components().any(|part| part.as_os_str().to_string_lossy().starts_with('.'));
        let id = path.to_string_lossy().into_owned();
        if hidden || changed.contains(&id.as_str()) || found.iter().any(|source| source.id == id) || !path.is_file() {
            continue;
        }
        let at = std::fs::metadata(&path).and_then(|info| info.modified()).ok();
        let at = at.and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok()).map(|since| since.as_millis() as i64);
        let prose = matches!(path.extension().and_then(|extension| extension.to_str()), Some("md" | "txt"));
        let title = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        let line = prose.then(|| first_line(&path, &title)).flatten();
        found.push(Source {
            app: FILES.to_string(),
            id,
            read: true,
            title,
            from: under.parent().map(|folder| folder.to_string_lossy().into_owned()).filter(|folder| !folder.is_empty()),
            at,
            text: line,
        });
    }
    found
}

/// A note's first line of prose: not its front matter, a heading's marks, a blank, or its title over again.
fn first_line(path: &Path, title: &str) -> Option<String> {
    use std::io::Read;
    let mut start = vec![0u8; 4_096];
    let read = std::fs::File::open(path).ok()?.read(&mut start).ok()?;
    let start = String::from_utf8_lossy(&start[..read]).into_owned();
    let body = match start.strip_prefix("---\n").and_then(|rest| rest.split_once("\n---")) {
        Some((_, after)) => after,
        None => &start,
    };
    let line =
        body.lines().map(|line| line.trim().trim_start_matches('#').trim()).find(|line| !line.is_empty() && !line.eq_ignore_ascii_case(title))?;
    Some(text::prefix(line, 240).to_string())
}

/// The items an answer has cards for, and the rest it looked at. Each item once, read if it ever was. The cards
/// are what the ghost read in full, then what it only saw listed but the answer names (its title, or who it is
/// from); the rest is folded under them.
pub fn chosen(all: Vec<Source>, answer: &str) -> (Vec<Source>, Vec<Source>) {
    let mut each: Vec<Source> = Vec::new();
    for source in all {
        match each.iter_mut().find(|known| known.app == source.app && known.id == source.id) {
            Some(known) if source.read && !known.read => *known = source,
            Some(_) => {}
            None => each.push(source),
        }
    }
    let answer = answer.to_lowercase();
    let named = |source: &Source| {
        let said = |words: &str| text::len(words) >= 4 && answer.contains(&words.to_lowercase());
        said(&source.title) || source.from.as_deref().is_some_and(said)
    };
    let (read, listed): (Vec<Source>, Vec<Source>) = each.into_iter().partition(|source| source.read);
    let (named, unnamed): (Vec<Source>, Vec<Source>) = listed.into_iter().partition(named);
    let mut cited: Vec<Source> = read.into_iter().chain(named).collect();
    let mut also: Vec<Source> = cited.split_off(cited.len().min(CITED));
    also.extend(unnamed);
    also.truncate(ALSO);
    (cited, also)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(app: &str, id: &str, title: &str, from: &str) -> Source {
        Source { app: app.into(), id: id.into(), read: false, title: title.into(), from: Some(from.into()), at: None, text: None }
    }

    #[test]
    fn an_app_says_what_its_command_showed_a_line_an_item_and_a_bad_line_is_left_out() {
        let dir = std::env::temp_dir().join(format!("ghost-sources-{}", crate::random::uuid()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(said(&dir), []);
        let lines = [
            r#"{"app":"cloudmail","id":"m1","how":"listed","title":"Ferry  tickets","from":"Sara","at":1760000000000,"text":"Two for the\n9:10."}"#,
            r#"{"app":"cloudmail","id":"m1","how":"read","title":"Ferry tickets"}"#,
            "not json",
            r#"{"app":"rm -rf","id":"x","title":"A command is not an app"}"#,
            r#"{"app":"cloudmail","id":"","title":"No item"}"#,
            r#"{"app":"files","id":"/etc/passwd","how":"read","title":"A file is the daemon's to say"}"#,
        ];
        std::fs::write(file(&dir), lines.join("\n")).unwrap();
        let sources = said(&dir);
        assert_eq!(sources.len(), 2);
        assert_eq!(
            sources[0],
            Source {
                app: "cloudmail".into(),
                id: "m1".into(),
                read: false,
                title: "Ferry tickets".into(),
                from: Some("Sara".into()),
                at: Some(1_760_000_000_000),
                text: Some("Two for the 9:10.".into())
            }
        );
        assert!(sources[1].read);
        // The log's own shape reads back as it was written.
        assert_eq!(Source::from_json(&sources[0].to_json()), Some(sources[0].clone()));
        start(&dir);
        assert_eq!(said(&dir), []);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_of_the_documents_that_a_command_names_is_one_it_read() {
        let home = std::env::temp_dir().join(format!("ghost-sources-{}", crate::random::uuid()));
        let documents = home.join("Documents");
        std::fs::create_dir_all(documents.join("Notes/Travel plans")).unwrap();
        std::fs::create_dir_all(documents.join("Notes/.state")).unwrap();
        let note = documents.join("Notes/Travel plans/Ferry trip.md");
        std::fs::write(&note, "---\nid: 7\n---\n\n# Ferry trip\n\n## The ferry\n\nIt leaves at nine.").unwrap();
        std::fs::write(documents.join("Notes/Changed.md"), "x").unwrap();
        std::fs::write(documents.join("Notes/.state/hidden.md"), "x").unwrap();
        let changed = documents.join("Notes/Changed.md").to_string_lossy().into_owned();
        let commands = [
            format!("cat '{}' | head -5; ls {}", note.display(), documents.display()),
            "cat ~/Documents/Notes/Travel\\ plans/Ferry\\ trip.md \"$HOME/Documents/Notes/Changed.md\" ~/Documents/Notes/.state/hidden.md /etc/hostname".to_string(),
        ];
        let commands: Vec<&str> = commands.iter().map(String::as_str).collect();
        let found = named(&commands, &documents, &home, &[&changed]);
        assert_eq!(found.len(), 1, "{found:?}");
        let source = &found[0];
        assert_eq!((source.app.as_str(), source.id.as_str(), source.read), (FILES, note.to_str().unwrap(), true));
        assert_eq!(
            (source.title.as_str(), source.from.as_deref(), source.text.as_deref()),
            ("Ferry trip", Some("Notes/Travel plans"), Some("The ferry"))
        );
        assert!(source.at.is_some());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn the_cards_are_what_was_read_and_what_the_answer_names_and_the_rest_is_folded_under() {
        let read = Source { read: true, ..listed("cloudmail", "m2", "Invoice", "Acme") };
        let all = vec![
            listed("cloudmail", "m1", "Ferry tickets", "Sara"),
            listed("cloudmail", "m2", "Invoice", "Acme"),
            listed("wacli", "w1", "Lunch?", "Imran Khan"),
            listed("cloudmail", "m3", "Newsletter", "Shop"),
            read.clone(),
        ];
        let (cited, also) = chosen(all, "Your ferry tickets are booked, and Imran Khan asked about lunch.");
        let ids = |sources: &[Source]| sources.iter().map(|source| source.id.clone()).collect::<Vec<_>>();
        // What was read comes first; a listed item counts once, as read, when it was opened after.
        assert_eq!(ids(&cited), ["m2", "m1", "w1"]);
        assert_eq!(ids(&also), ["m3"]);
        // More than the cards there is room for: the rest is folded, and that is capped too.
        let many: Vec<Source> = (0..30).map(|n| Source { read: n < 8, ..listed("cloudmail", &n.to_string(), "Subject", "Someone") }).collect();
        let (cited, also) = chosen(many, "nothing named");
        assert_eq!((cited.len(), also.len()), (CITED, ALSO));
        assert_eq!(chosen(Vec::new(), "x"), (Vec::new(), Vec::new()));
    }
}
