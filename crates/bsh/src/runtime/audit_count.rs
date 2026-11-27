//! The audit counters folded from a session's stored transcript.
//!
//! The window and the Host each own a copy of the same session document, so the
//! counting rule lives here once. Both call it after a turn is committed; the
//! `upto` row makes a second call count only rows that are new.

use crate::model::{Role, Session};

/// Fold every transcript row after `audit.upto` into the session's counters.
pub(crate) fn record_session_audit(session: &mut Session) {
    let start = session
        .audit
        .upto
        .saturating_sub(session.loaded_from)
        .min(session.messages.len());
    let mut turns = 0u64;
    let mut calls = 0u64;
    let mut ok = 0u64;
    let mut failed = 0u64;
    for (offset, message) in session.messages[start..].iter().enumerate() {
        let first_of_log = session.audit.upto == 0 && offset == 0;
        if first_of_log || (message.role == Role::User && !message.steering) {
            turns += 1;
        }
        for tool in &message.tools {
            calls += 1;
            if let Some(output) = tool.output.as_deref() {
                if react::tool::ToolResult::text_is_error(output) {
                    failed += 1;
                } else {
                    ok += 1;
                }
            }
        }
    }
    session.audit.turns += turns;
    session.audit.calls += calls;
    session.audit.ok += ok;
    session.audit.failed += failed;
    session.audit.upto = session.loaded_from + session.messages.len();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ChatMessage, ToolEvent};

    fn call(output: &str) -> ToolEvent {
        ToolEvent {
            name: "read_file".to_string(),
            args: "{}".to_string(),
            output: Some(output.to_string()),
            ms: None,
            at: None,
        }
    }

    #[test]
    fn the_shared_counter_folds_only_new_rows() {
        let mut session = crate::model::Session::new("", "audit");
        session.messages.push(ChatMessage::user("do it"));
        let mut assistant = ChatMessage::assistant();
        assistant.text = "done".to_string();
        assistant.tools.extend([call("ok"), call("Error: failed")]);
        session.messages.push(assistant);

        record_session_audit(&mut session);
        assert_eq!(session.audit.turns, 1);
        assert_eq!(session.audit.calls, 2);
        assert_eq!(session.audit.ok, 1);
        assert_eq!(session.audit.failed, 1);
        assert_eq!(session.audit.upto, 2);

        // A second call sees no row after upto, so nothing is recounted.
        record_session_audit(&mut session);
        assert_eq!(session.audit.calls, 2);
    }
}
