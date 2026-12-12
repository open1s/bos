//! The request text one turn sends.

use crate::prompts::PLAN_DIRECTIVE;

/// Everything one request carries in front of the reader's own line.
pub(crate) fn turn_text(text: &str, plan_mode: bool) -> String {
    let mut out = String::new();
    if crate::reference::has_references(text) {
        out.push_str(crate::reference::FILE_REFERENCE_PROMPT);
        out.push_str("\n\n");
    }
    if plan_mode {
        out.push_str(PLAN_DIRECTIVE);
        out.push_str("\n\n");
    }
    out.push_str(text);
    out
}

#[cfg(test)]
mod tests {
    use super::turn_text;

    /// A plain turn is the reader's text, byte for byte; plan mode prepends the
    /// directive, and a reference prepends the resolution guidance.
    #[test]
    fn a_turn_carries_only_the_guidance_it_needs() {
        assert_eq!(turn_text("hello", false), "hello");
        let planned = turn_text("hello", true);
        assert!(planned.starts_with(crate::prompts::PLAN_DIRECTIVE));
        assert!(planned.ends_with("hello"));
        let referenced = turn_text("look at @src/main.rs#L3-L9", false);
        assert!(referenced.starts_with(crate::reference::FILE_REFERENCE_PROMPT));
        assert!(referenced.ends_with("look at @src/main.rs#L3-L9"));
    }
}
