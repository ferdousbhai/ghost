//! The ghost home: the one directory that is the machine's ghost. Where it
//! keeps things, its name, and its instructions file, read whole and replaced by
//! one rename.
use crate::env::Env;
use crate::error::{GhostError, Result};
use crate::private_file::write_text_atomic;
use crate::text;
use crate::xdg::{Base, base_dir};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub(crate) const INSTRUCTIONS_FILENAME: &str = "instructions.md";
pub(crate) const LANES_AUDIT_FILENAME: &str = "lanes_audit.jsonl";
pub(crate) const DECISIONS_FILENAME: &str = "decisions.jsonl";
pub(crate) const DECISION_OVERRIDES_FILENAME: &str = "decision_overrides.jsonl";
pub(crate) const DECISION_CALIBRATION_FILENAME: &str = "decision_calibration.json";
pub(crate) const DECISION_CALIBRATION_PREV_FILENAME: &str = "decision_calibration.prev.json";
pub(crate) const WORLD_DIRNAME: &str = "world";
pub(crate) const MAX_INSTRUCTIONS_BODY_LENGTH: usize = 20_000;
/// The instructions a new ghost home starts with.
const SEEDED_INSTRUCTIONS: &str = "# Instructions

You are the owner's ghost on this computer.

## Style

- Short, active sentences; exact names and numbers; answer first, no filler or closing offers.
- Keep replies to a few lines; write longer structured output as a note in `Notes/` and summarize it in one line.
";

/// No instructions yet: nothing written, or the seed untouched.
pub(crate) fn is_seeded_instructions(instructions: Option<&str>) -> bool {
    instructions.is_none_or(|text| text.trim().is_empty() || text == SEEDED_INSTRUCTIONS)
}

fn too_long(rest: &str) -> GhostError {
    GhostError::new("limit_exceeded", format!("{INSTRUCTIONS_FILENAME} may be at most {MAX_INSTRUCTIONS_BODY_LENGTH} characters; {rest}"), 400)
}

/// Resolve the active ghost home directory from config/XDG without requiring a running daemon.
pub(crate) fn resolve_home_dir(env: &Env, home: &Path) -> PathBuf {
    crate::config::load_config(&crate::config::Overrides::default(), env, home)
        .map(|cfg| cfg.home)
        .unwrap_or_else(|_| base_dir(env, Base::Data, home).join("ghost"))
}

/// The ghost home, `$XDG_DATA_HOME/ghost` by default: an absolute directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Home {
    pub(crate) dir: PathBuf,
}

impl Home {
    /// The home at the absolute `dir`, made with the seeded instructions when it holds none.
    pub(crate) fn open(dir: PathBuf) -> Result<Self> {
        let home = Self { dir };
        if !std::fs::metadata(home.instructions_file()).is_ok_and(|info| info.is_file()) {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&home.dir)?;
            // Fail rather than clobber an instructions.md that appeared since the check.
            let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(home.instructions_file())?;
            file.write_all(SEEDED_INSTRUCTIONS.as_bytes())?;
        }
        Ok(home)
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// The ghost's one conversation: the directory its commands run in, holding its log.
    pub(crate) fn conversation_dir(&self) -> PathBuf {
        self.dir.join("conversation")
    }

    /// Immutable read-only copies of prior conversations saved across `ghost new --yes` resets.
    pub(crate) fn archive_dir(&self) -> PathBuf {
        self.dir.join("archive")
    }

    pub(crate) fn instructions_file(&self) -> PathBuf {
        self.dir.join(INSTRUCTIONS_FILENAME)
    }

    /// Mode-0600 200-entry ring buffer of lane/privacy routing decisions (`ghost decide audit`).
    pub(crate) fn lanes_audit_file(&self) -> PathBuf {
        self.dir.join(LANES_AUDIT_FILENAME)
    }

    /// Mode-0600 bounded log of resolved `ask_question` metadata records.
    pub(crate) fn decisions_file(&self) -> PathBuf {
        self.dir.join(DECISIONS_FILENAME)
    }

    /// Mode-0600 10,000-entry persistent log of lane/privacy overrides surviving the 200-entry audit ring buffer.
    pub(crate) fn decision_overrides_file(&self) -> PathBuf {
        self.dir.join(DECISION_OVERRIDES_FILENAME)
    }

    /// Mode-0600 Layer-1 Empirical-Bayes calibration parameters (`decision_calibration.json`).
    pub(crate) fn decision_calibration_file(&self) -> PathBuf {
        self.dir.join(DECISION_CALIBRATION_FILENAME)
    }

    /// Mode-0600 previous Layer-1 calibration snapshot for `<1 s` `ghost learn undo`.
    pub(crate) fn decision_calibration_prev_file(&self) -> PathBuf {
        self.dir.join(DECISION_CALIBRATION_PREV_FILENAME)
    }

    /// The instructions, or None when the home has none. `enforce_limit: false`
    /// is for the owner's editor: an oversize hand-edited file must still load
    /// so it can be shortened, while every prompt-bound reader passes `true`
    /// and gets the refusal.
    pub(crate) fn read_instructions(&self, enforce_limit: bool) -> Result<Option<String>> {
        let body = match std::fs::read(self.instructions_file()) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let length = text::len(&body);
        if enforce_limit && length > MAX_INSTRUCTIONS_BODY_LENGTH {
            return Err(too_long(&format!("it contains {length}. Shorten the file before the next turn.")));
        }
        Ok(Some(body))
    }

    /// The owner's edits land here so an oversize body is refused at write
    /// time, not discovered when the next turn fails to start.
    pub(crate) fn write_instructions(&self, body: &str) -> Result<()> {
        let length = text::len(body);
        if length > MAX_INSTRUCTIONS_BODY_LENGTH {
            return Err(too_long(&format!("that body is {length}. Nothing was written.")));
        }
        Ok(write_text_atomic(&self.instructions_file(), body)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch directory and the home `casper` in it, its instructions written
    /// as raw bytes rather than through this module's writer, so it witnesses
    /// the reader independently.
    struct Fixture {
        root: PathBuf,
        home: Home,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("ghost-home-test-{}", crate::random::uuid()));
            let home = Home { dir: root.join("casper") };
            std::fs::create_dir_all(home.dir()).unwrap();
            std::fs::write(home.instructions_file(), "# Casper\n\nYou are Casper, a letterpress printer.\n").unwrap();
            Self { root, home }
        }

        fn write(&self, instructions: &str) {
            std::fs::write(self.home.instructions_file(), instructions).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn keeps_the_conversation_in_its_own_directory() {
        let fixture = Fixture::new();
        let home = Home::open(fixture.home.dir.clone()).unwrap();
        assert_eq!(home.dir(), fixture.root.join("casper").as_path());
        assert_eq!(home.conversation_dir(), home.dir.join("conversation"));
    }

    #[test]
    fn is_made_with_the_seeded_instructions_where_there_is_none() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = Fixture::new();
        let home = Home::open(fixture.root.join("fresh")).unwrap();
        assert_eq!(home.read_instructions(true).unwrap().as_deref(), Some(SEEDED_INSTRUCTIONS));
        assert_eq!(std::fs::metadata(home.instructions_file()).unwrap().permissions().mode() & 0o777, 0o600);
        // Opening it again leaves what is there.
        std::fs::write(home.instructions_file(), "# Mine\n").unwrap();
        assert_eq!(Home::open(home.dir.clone()).unwrap().read_instructions(true).unwrap().as_deref(), Some("# Mine\n"));
    }

    #[test]
    fn knows_its_own_seed_and_nothing_else() {
        assert!(SEEDED_INSTRUCTIONS.starts_with("# Instructions\n\nYou are the owner's ghost on this computer.\n\n## Style\n"));
        assert!(!is_seeded_instructions(Some(&SEEDED_INSTRUCTIONS.replace("You are the owner's ghost", "You are Mina, the owner's ghost"))));
        assert!(is_seeded_instructions(None));
        assert!(is_seeded_instructions(Some(" \n")));
        assert!(is_seeded_instructions(Some(SEEDED_INSTRUCTIONS)));
    }

    #[test]
    fn reads_the_instructions_whole_and_none_where_there_is_no_file() {
        let fixture = Fixture::new();
        assert!(fixture.home.read_instructions(true).unwrap().unwrap().starts_with("# Casper"));
        // A body with no leading heading is served unchanged.
        fixture.write("I keep the old ledgers.\n");
        assert_eq!(fixture.home.read_instructions(true).unwrap().as_deref(), Some("I keep the old ledgers.\n"));
        assert_eq!(Home { dir: fixture.root.clone() }.read_instructions(true).unwrap(), None);
    }

    #[test]
    fn refuses_to_read_an_oversized_instructions_file_unless_the_owner_is_editing_it() {
        let fixture = Fixture::new();
        let oversized = "x".repeat(MAX_INSTRUCTIONS_BODY_LENGTH + 1);
        fixture.write(&oversized);
        let refusal = fixture.home.read_instructions(true).unwrap_err();
        assert_eq!((refusal.code.as_str(), refusal.status), ("limit_exceeded", 400));
        assert_eq!(refusal.message, "instructions.md may be at most 20000 characters; it contains 20001. Shorten the file before the next turn.");
        assert_eq!(fixture.home.read_instructions(false).unwrap().unwrap(), oversized);
    }

    #[test]
    fn refuses_an_oversized_owner_edit_before_writing_counting_characters() {
        let fixture = Fixture::new();
        let allowed = "🙂".repeat(MAX_INSTRUCTIONS_BODY_LENGTH);
        fixture.home.write_instructions(&allowed).unwrap();
        assert_eq!(fixture.home.read_instructions(true).unwrap().unwrap(), allowed);
        let refusal = fixture.home.write_instructions(&format!("{allowed}x")).unwrap_err();
        assert_eq!((refusal.code.as_str(), refusal.status), ("limit_exceeded", 400));
        assert_eq!(refusal.message, "instructions.md may be at most 20000 characters; that body is 20001. Nothing was written.");
        assert_eq!(fixture.home.read_instructions(true).unwrap().unwrap(), allowed);
    }
}
