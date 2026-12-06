//! The ghost's system prompt: its instructions (the home's `instructions.md`), the
//! section that tells it how to keep that file, and the policy sections the
//! caller appends.
use crate::home::INSTRUCTIONS_FILENAME;
use std::path::Path;

pub const FIRST_MEETING_SECTION: &str = "## First meeting\n\nWhen the owner has no task for you, offer to connect the services that they use (`ghost help setup`). Then learn how they write and think from what they wrote themselves (`ghost help style`). Draft your instructions (`instructions.md`) from that. Ask them, one question at a time, only what it does not settle. Stop if they are not interested.";

pub struct GhostSystemPromptInput<'a> {
    pub instructions: Option<&'a str>,
    /// The ghost home; the prompt names its instructions file by absolute path.
    pub home_dir: &'a Path,
    pub extra_sections: &'a [String],
}

/// The instructions alone, or its unwritten stand-in.
fn instructions_section(instructions: Option<&str>) -> String {
    match instructions {
        Some(instructions) if !instructions.trim().is_empty() => instructions.to_string(),
        _ => "You are the owner's ghost on this computer.\n\nYour instructions are unwritten.".to_string(),
    }
}

/// A path as the prompt quotes it: a JSON string.
pub(crate) fn quoted_path(path: &Path) -> String {
    serde_json::Value::String(path.to_string_lossy().into_owned()).to_string()
}

fn instructions_policy_section(home_dir: &Path) -> String {
    let instructions_path = quoted_path(&home_dir.join(INSTRUCTIONS_FILENAME));
    [
        "## Instructions file".to_string(),
        format!(
            "{instructions_path} holds your instructions: how you write, how you show things, and the owner's standing instructions. It can have at most 20,000 characters. Show the owner a draft and get their yes before you write it."
        ),
    ]
    .join("\n")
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
    fn the_first_meeting_names_the_instructions_file_and_the_limit_is_the_one_the_prompt_states() {
        assert!(FIRST_MEETING_SECTION.contains(&format!("`{INSTRUCTIONS_FILENAME}`")));
        assert_eq!(crate::home::MAX_INSTRUCTIONS_BODY_LENGTH, 20_000);
        assert!(instructions_policy_section(Path::new("/h")).contains("at most 20,000 characters"));
    }

    #[test]
    fn an_unwritten_instructions_has_a_stand_in_and_a_written_one_is_served_whole() {
        let unwritten = "You are the owner's ghost on this computer.\n\nYour instructions are unwritten.";
        assert_eq!(instructions_section(None), unwritten);
        assert_eq!(instructions_section(Some(" \n")), unwritten);
        let written = "# Casper\n\nI print.\n";
        assert_eq!(instructions_section(Some(written)), written);
        let prompt = build_ghost_system_prompt(&GhostSystemPromptInput {
            instructions: Some(written),
            home_dir: Path::new("/home/owner/.local/share/ghost"),
            extra_sections: &["## Extra\nmore".to_string()],
        });
        assert!(prompt.starts_with(
            "# Casper\n\nI print.\n\n\n## Instructions file\n\"/home/owner/.local/share/ghost/instructions.md\" holds your instructions"
        ));
        assert!(prompt.ends_with("get their yes before you write it.\n\n## Extra\nmore\n"));
    }
}
