//! The ghost's system prompt: its instructions (the home's `instructions.md`), the
//! section that tells it how to keep that file, and the policy sections the
//! caller appends.
use crate::home::INSTRUCTIONS_FILENAME;
use std::path::Path;

pub const FIRST_MEETING_SECTION: &str = "## First meeting\nWhen the owner has no task, offer to connect their accounts (`ghost help setup`), learn their voice from their own writing (`ghost help style`), and draft `instructions.md`. Ask only what stays unsettled, one question at a time; stop if they decline.";

pub struct GhostSystemPromptInput<'a> {
    pub instructions: Option<&'a str>,
    /// The ghost home; the prompt names its instructions file by absolute path.
    pub home_dir: &'a Path,
    pub extra_sections: &'a [String],
}

/// The instructions alone, or its unwritten stand-in.
fn instructions_section(instructions: Option<&str>) -> String {
    match instructions {
        Some(instructions) if !instructions.trim().is_empty() => instructions.trim_end().to_string(),
        _ => "You are the owner's ghost on this computer.\n\nYour instructions are unwritten.".to_string(),
    }
}

/// A path as the prompt quotes it: a JSON string.
pub(crate) fn quoted_path(path: &Path) -> String {
    serde_json::Value::String(path.to_string_lossy().into_owned()).to_string()
}

fn instructions_policy_section(home_dir: &Path) -> String {
    let instructions_path = quoted_path(&home_dir.join(INSTRUCTIONS_FILENAME));
    format!("## Instructions file\n{instructions_path} (max 20,000 chars) holds your rules and style. Show a draft and confirm before editing.")
}

/// The whole system prompt: sections separated by a blank line, ending in one newline.
pub fn build_ghost_system_prompt(input: &GhostSystemPromptInput<'_>) -> String {
    let mut sections = vec![instructions_section(input.instructions), instructions_policy_section(input.home_dir)];
    sections.extend(input.extra_sections.iter().cloned());
    format!("{}\n", sections.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unwritten_instructions_has_a_stand_in_and_a_written_one_is_served_whole() {
        let unwritten = "You are the owner's ghost on this computer.\n\nYour instructions are unwritten.";
        assert_eq!(instructions_section(None), unwritten);
        assert_eq!(instructions_section(Some(" \n")), unwritten);
        let written = "# Casper\n\nI print.\n";
        assert_eq!(instructions_section(Some(written)), "# Casper\n\nI print.");
        let prompt = build_ghost_system_prompt(&GhostSystemPromptInput {
            instructions: Some(written),
            home_dir: Path::new("/home/owner/.local/share/ghost"),
            extra_sections: &["## Extra\nmore".to_string()],
        });
        assert!(prompt.starts_with(
            "# Casper\n\nI print.\n\n## Instructions file\n\"/home/owner/.local/share/ghost/instructions.md\" (max 20,000 chars) holds your rules and style."
        ));
        assert!(prompt.ends_with("Show a draft and confirm before editing.\n\n## Extra\nmore\n"));
    }
}
