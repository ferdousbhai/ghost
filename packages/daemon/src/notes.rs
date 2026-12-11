//! The ghost's notes (CONTRACTS.md "Notes"): the `Notes` folder of the
//! owner's documents, Markdown the ghost and the owner both read and write.
use std::path::{Path, PathBuf};

/// Where the notes are: `Notes` in the owner's documents directory.
pub fn dir(documents: &Path) -> PathBuf {
    documents.join("Notes")
}
