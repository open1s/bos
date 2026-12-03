//! Prompt-row facts shared by the window and the Host.
//!
//! Injections are display-only, but their persona dedup is a session fact: the
//! first turn stores the full persona and later turns carry an empty block that
//! the transcript resolves back to it.

use crate::model::{ContextInjection, Role, Session};

/// Record the `/name` skill blocks behind one prompt row.
pub(crate) fn record_skills(
    session: &mut Session,
    index: usize,
    skills: &[crate::model::SkillInvocation],
) {
    if skills.is_empty() {
        return;
    }
    if let Some(row) = session.messages.get_mut(index)
        && row.role == Role::User
    {
        row.skills = skills.to_vec();
    }
}

/// Record the injected blocks behind one prompt row.
///
/// Does nothing when the row is not the user prompt a turn was opened from, so
/// a cancelled or malformed turn cannot write display-only facts onto an answer.
///
/// A row that already carries its blocks is left alone. The Host writes this
/// fact when the turn's request is assembled - that is what a terminal shows
/// while the turn runs - and settlement repeats the same list; running the
/// persona dedup a second time would turn the first turn's full persona into the
/// empty placeholder the NEXT turn carries.
pub(crate) fn record_injections(
    session: &mut Session,
    index: usize,
    injections: &[ContextInjection],
) {
    if injections.is_empty() {
        return;
    }
    let Some(row) = session.messages.get_mut(index) else {
        return;
    };
    if row.role != Role::User || !row.injections.is_empty() {
        return;
    }
    let mut recorded = Vec::with_capacity(injections.len());
    for injection in injections {
        if injection.kind == "persona" {
            if session.last_injected_persona.as_deref() == Some(injection.content.as_str()) {
                recorded.push(ContextInjection {
                    kind: injection.kind.clone(),
                    content: String::new(),
                    source: injection.source.clone(),
                });
            } else {
                session.last_injected_persona = Some(injection.content.clone());
                recorded.push(injection.clone());
            }
        } else {
            recorded.push(injection.clone());
        }
    }
    row.injections = recorded;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ChatMessage;

    fn persona(text: &str) -> ContextInjection {
        ContextInjection {
            kind: "persona".to_string(),
            content: text.to_string(),
            source: "persona".to_string(),
        }
    }

    #[test]
    fn the_persona_is_stored_once_and_carried_empty_afterwards() {
        let mut session = crate::model::Session::new("", "injections");
        session.messages.push(ChatMessage::user("one"));
        record_injections(&mut session, 0, &[persona("be kind")]);
        assert_eq!(session.messages[0].injections[0].content, "be kind");
        assert_eq!(session.last_injected_persona.as_deref(), Some("be kind"));

        session.messages.push(ChatMessage::user("two"));
        record_injections(&mut session, 1, &[persona("be kind")]);
        assert_eq!(session.messages[1].injections[0].content, "");
        assert_eq!(session.last_injected_persona.as_deref(), Some("be kind"));
    }
}
