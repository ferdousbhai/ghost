//! The ghost's notes (CONTRACTS.md "Notes"): the `Notes` folder of the
//! owner's documents, Markdown the ghost and the owner both read and write.
//! It is the ghost's lasting state: what outlives a conversation is there, and
//! a handoff brings it up to date. Ghost keeps no index of it: this lists the
//! folder whenever a handoff's writer needs to know what there is.
use std::path::{Path, PathBuf};

/// As many notes as a listing names; the rest are counted.
const LISTED: usize = 400;
const MAX_DEPTH: usize = 8;

/// Where the notes are: `Notes` in the owner's documents directory.
pub fn dir(documents: &Path) -> PathBuf {
    documents.join("Notes")
}

/// The `.md` files under `dir`, as paths within it, by name; hidden entries are some program's own.
fn names(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![(dir.to_path_buf(), 0)];
    while let Some((folder, depth)) = pending.pop() {
        let Ok(listing) = std::fs::read_dir(&folder) else { continue };
        for entry in listing.flatten() {
            let Ok(name) = entry.file_name().into_string() else { continue };
            if name.starts_with('.') || name.contains('\n') {
                continue;
            }
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() && depth < MAX_DEPTH {
                pending.push((entry.path(), depth + 1));
            } else if kind.is_file() && name.ends_with(".md") {
                found.extend(entry.path().strip_prefix(dir).ok().map(|under| under.to_string_lossy().into_owned()));
            }
        }
    }
    found.sort_unstable();
    found
}

/// One line per note, `- <path within the folder>`, by name, `LISTED` at most with the rest counted; None when
/// there are none.
pub fn listing(dir: &Path) -> Option<String> {
    let names = names(dir);
    let mut lines: Vec<String> = names.iter().take(LISTED).map(|name| format!("- {name}")).collect();
    if names.len() > LISTED {
        lines.push(format!("and {} more", names.len() - LISTED));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_the_notes_by_their_path_in_the_folder_and_nothing_else() {
        let root = std::env::temp_dir().join(format!("ghostd-notes-{}", crate::random::uuid()));
        let notes = dir(&root);
        assert_eq!(notes, root.join("Notes"));
        // No folder, or none in it.
        assert_eq!(listing(&notes), None);
        std::fs::create_dir_all(notes.join("Travel")).unwrap();
        std::fs::create_dir_all(notes.join(".obsidian")).unwrap();
        assert_eq!(listing(&notes), None);
        std::fs::write(notes.join("taxes.md"), "Filed.\n").unwrap();
        std::fs::write(notes.join("Travel/Ferry trip.md"), "# Trip\n").unwrap();
        std::fs::write(notes.join("scratch.txt"), "not a note").unwrap();
        std::fs::write(notes.join(".obsidian/workspace.md"), "a program's own").unwrap();
        assert_eq!(listing(&notes).as_deref(), Some("- Travel/Ferry trip.md\n- taxes.md"));
        // Past what a listing names, the rest are counted.
        for n in 0..LISTED {
            std::fs::write(notes.join(format!("n{n:04}.md")), "x").unwrap();
        }
        let long = listing(&notes).unwrap();
        assert_eq!(long.lines().count(), LISTED + 1);
        assert!(long.ends_with("\nand 2 more"), "{}", &long[long.len() - 40..]);
        std::fs::remove_dir_all(root).unwrap();
    }
}
