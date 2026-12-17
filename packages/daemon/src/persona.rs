//! The ghost's system prompt: its instructions (`instructions.md`) followed by
//! the policy sections the caller appends.

pub const FIRST_MEETING_SECTION: &str =
    "## First meeting\nIf idle, offer `ghost help setup`, `ghost help style`, and drafting `instructions.md`; stop if declined.";

pub struct GhostSystemPromptInput<'a> {
    pub instructions: Option<&'a str>,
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
pub(crate) fn quoted_path(path: &std::path::Path) -> String {
    serde_json::Value::String(path.to_string_lossy().into_owned()).to_string()
}

/// The whole system prompt: sections separated by a blank line, ending in one newline.
pub fn build_ghost_system_prompt(input: &GhostSystemPromptInput<'_>) -> String {
    let mut sections = vec![instructions_section(input.instructions)];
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
        let prompt =
            build_ghost_system_prompt(&GhostSystemPromptInput { instructions: Some(written), extra_sections: &["## Extra\nmore".to_string()] });
        assert_eq!(prompt, "# Casper\n\nI print.\n\n## Extra\nmore\n");
    }
}
