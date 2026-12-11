//! User words from an Orchestrator's own message record.
//!
//! Some Orchestrators hand a provider agent the user's message wrapped in
//! their own harness text (T3 Code wraps what it sends `agy acp`), while
//! keeping the exact message in their own record. For a Session with a
//! resolved Orchestrator Link, the Orchestrator's user messages replace the
//! provider's user Dialog. Turns pair by order when both sides hold the
//! same number of user messages, else by exact text: an Orchestrator
//! message pairs with the next provider user message that contains it.
//! Nothing here reads the harness text itself, so a change in its wording
//! cannot leak it into Dialog. An unpaired provider message is left as is.
use super::*;

/// Sources whose provider-side user text an Orchestrator wraps.
const WRAPPED_SOURCES: &[&str] = &[crate::adapters::agy::SOURCE];

impl Db {
    pub(super) fn substitute_orchestrator_user_words(
        &self,
        session_id: i64,
        messages: &mut [Message],
    ) -> Result<()> {
        let link = self
            .conn
            .query_row(
                "SELECT s.source, l.orchestrator_source, l.orchestrator_native_id
                 FROM orchestrator_links l JOIN sessions s ON s.id = l.session_id
                 WHERE l.session_id = ?1
                 ORDER BY l.orchestrator_source, l.orchestrator_native_id LIMIT 1",
                [session_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((source, orchestrator_source, orchestrator_native_id)) = link else {
            return Ok(());
        };
        if !WRAPPED_SOURCES.contains(&source.as_str()) {
            return Ok(());
        }
        let words: Vec<String> = self
            .orchestrator_messages(&orchestrator_source, &orchestrator_native_id)?
            .into_iter()
            .filter(|message| message.role == "user" && !message.text.trim().is_empty())
            .map(|message| message.text)
            .collect();
        substitute(messages, &words);
        Ok(())
    }
}

/// Replace each paired provider user Dialog Message's text with its
/// Orchestrator counterpart.
pub(super) fn substitute(messages: &mut [Message], words: &[String]) {
    let users: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == Role::User && m.kind == MessageKind::Dialog)
        .map(|(index, _)| index)
        .collect();
    if users.len() == words.len() {
        for (index, text) in users.into_iter().zip(words) {
            messages[index].text = text.clone();
        }
        return;
    }
    let mut next = 0;
    for index in users {
        let found = words[next..]
            .iter()
            .position(|text| messages[index].text.contains(text.trim()));
        if let Some(offset) = found {
            messages[index].text = words[next + offset].clone();
            next += offset + 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(role: Role, text: &str) -> Message {
        Message {
            role,
            kind: MessageKind::Dialog,
            text: text.into(),
            timestamp_ms: None,
            actions_before: 0,
        }
    }

    fn texts(messages: &[Message]) -> Vec<&str> {
        messages.iter().map(|m| m.text.as_str()).collect()
    }

    #[test]
    fn equal_counts_pair_by_order_whatever_the_wrapper_says() {
        let mut messages = vec![
            message(Role::User, "<any_wrapper>\nfirst\n</any_wrapper>"),
            message(Role::Assistant, "reply"),
            message(Role::User, "[quote-1] reworded by the harness"),
        ];
        substitute(
            &mut messages,
            &["first".into(), "[Quote](x) as typed".into()],
        );
        assert_eq!(texts(&messages), ["first", "reply", "[Quote](x) as typed"]);
    }

    #[test]
    fn unequal_counts_pair_by_exact_contained_text_in_order() {
        let mut messages = vec![
            message(Role::User, "<w>alpha</w>"),
            message(Role::User, "harness notice"),
            message(Role::User, "<w>beta</w>"),
            message(Role::User, "<w>alpha</w>"),
        ];
        // "gamma" never reached the provider; a repeated "alpha" pairs with
        // the next occurrence only.
        substitute(
            &mut messages,
            &["alpha".into(), "gamma".into(), "beta".into()],
        );
        assert_eq!(
            texts(&messages),
            ["alpha", "harness notice", "beta", "<w>alpha</w>"]
        );
    }
}
