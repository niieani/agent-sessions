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
//!
//! When a Thread ran in several provider Sessions, each Session is paired
//! only with the Thread's messages from its own runs. A Session the Thread
//! moved to through a context handoff opens with the Orchestrator's summary
//! of the earlier runs: the provider user messages of the handoff run that
//! come before the user's own message are harness text and leave Dialog,
//! and the message carrying the user's words shows exactly those words.
use super::*;

/// Sources whose provider-side user text an Orchestrator wraps.
const WRAPPED_SOURCES: &[&str] = &[crate::adapters::agy::SOURCE];

struct Link {
    source: String,
    orchestrator_source: String,
    orchestrator_native_id: String,
    runs: Option<RunRange>,
    handoff_run: Option<i64>,
    thread_links: i64,
}

impl Db {
    pub(super) fn substitute_orchestrator_user_words(
        &self,
        session_id: i64,
        messages: &mut Vec<Message>,
    ) -> Result<()> {
        let link = self
            .conn
            .query_row(
                "SELECT s.source, l.orchestrator_source, l.orchestrator_native_id,
                        l.first_run, l.last_run, l.handoff_run,
                        (SELECT COUNT(*) FROM orchestrator_links o
                         WHERE o.orchestrator_source = l.orchestrator_source
                           AND o.orchestrator_native_id = l.orchestrator_native_id)
                 FROM orchestrator_links l JOIN sessions s ON s.id = l.session_id
                 WHERE l.session_id = ?1
                 ORDER BY l.orchestrator_source, l.orchestrator_native_id LIMIT 1",
                [session_id],
                |row| {
                    let runs = match (row.get::<_, Option<i64>>(3)?, row.get::<_, Option<i64>>(4)?)
                    {
                        (Some(first), Some(last)) => Some(RunRange { first, last }),
                        _ => None,
                    };
                    Ok(Link {
                        source: row.get(0)?,
                        orchestrator_source: row.get(1)?,
                        orchestrator_native_id: row.get(2)?,
                        runs,
                        handoff_run: row.get(5)?,
                        thread_links: row.get(6)?,
                    })
                },
            )
            .optional()?;
        let Some(link) = link else {
            return Ok(());
        };
        let wrapped = WRAPPED_SOURCES.contains(&link.source.as_str());
        if !wrapped && link.handoff_run.is_none() {
            return Ok(());
        }
        let users: Vec<OrchestratorMessage> = self
            .orchestrator_messages(&link.orchestrator_source, &link.orchestrator_native_id)?
            .into_iter()
            .filter(|message| message.role == "user" && !message.text.trim().is_empty())
            .collect();
        let own_runs = |message: &&OrchestratorMessage| {
            link.thread_links < 2
                || link
                    .runs
                    .zip(message.run_ordinal)
                    .is_some_and(|(runs, ordinal)| runs.contains(ordinal))
        };
        let words: Vec<&OrchestratorMessage> = users.iter().filter(own_runs).collect();
        if let Some(handoff) = link.handoff_run {
            drop_handoff_preamble(messages, &words, handoff);
        }
        if wrapped {
            let words: Vec<String> = words.iter().map(|message| message.text.clone()).collect();
            substitute(messages, &words);
        }
        Ok(())
    }
}

/// Remove the context-handoff preamble a Session opened with at run
/// `handoff`: every provider user Dialog Message after the last one carrying
/// an earlier run's user words and before the one carrying the handoff
/// run's first user message, which then shows exactly the user's words.
/// Without a provider message carrying those words nothing changes.
fn drop_handoff_preamble(
    messages: &mut Vec<Message>,
    words: &[&OrchestratorMessage],
    handoff: i64,
) {
    let Some(prompt) = words
        .iter()
        .find(|message| message.run_ordinal == Some(handoff))
        .map(|message| message.text.as_str())
    else {
        return;
    };
    let users: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == Role::User && m.kind == MessageKind::Dialog)
        .map(|(index, _)| index)
        .collect();
    let Some(target) = users
        .iter()
        .copied()
        .find(|&index| messages[index].text.contains(prompt.trim()))
    else {
        return;
    };
    let earlier: Vec<&str> = words
        .iter()
        .filter(|message| message.run_ordinal.is_some_and(|run| run < handoff))
        .map(|message| message.text.trim())
        .collect();
    // Pair earlier runs' words in order, each with the first provider
    // message carrying it, so a summary quoting them cannot stand in for them.
    let before: Vec<usize> = users
        .iter()
        .copied()
        .filter(|&index| index < target)
        .collect();
    let mut after = None;
    let mut next = 0;
    for text in earlier {
        if let Some(offset) = before[next..]
            .iter()
            .position(|&index| messages[index].text.contains(text))
        {
            after = Some(before[next + offset]);
            next += offset + 1;
        }
    }
    let preamble: Vec<usize> = users
        .into_iter()
        .filter(|&index| index < target && after.is_none_or(|after| index > after))
        .collect();
    messages[target].text = prompt.to_owned();
    for index in preamble.into_iter().rev() {
        let removed = messages.remove(index);
        // Actions recorded before a removed message stay counted.
        if let Some(next) = messages.get_mut(index) {
            next.actions_before += removed.actions_before;
        }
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

    fn word(text: &str, run: i64) -> OrchestratorMessage {
        OrchestratorMessage {
            role: "user".into(),
            text: text.into(),
            timestamp_ms: None,
            run_ordinal: Some(run),
        }
    }

    #[test]
    fn an_inline_handoff_keeps_only_the_users_words() {
        // One provider message carries the handoff summary and the prompt.
        let mut messages = vec![
            message(Role::User, "any summary wording\n\nfix the build"),
            message(Role::Assistant, "done"),
        ];
        let words = [word("fix the build", 2)];
        drop_handoff_preamble(&mut messages, &words.iter().collect::<Vec<_>>(), 2);
        assert_eq!(texts(&messages), ["fix the build", "done"]);
    }

    #[test]
    fn an_injected_handoff_leaves_dialog_but_a_summary_quoting_earlier_words_does_not_hide_them() {
        let mut messages = vec![
            message(Role::User, "first ask"),
            message(Role::Assistant, "reply"),
            message(Role::User, "summary: the user said first ask"),
            message(Role::User, "second ask"),
        ];
        messages[3].actions_before = 2;
        messages[2].actions_before = 1;
        let words = [word("first ask", 1), word("second ask", 2)];
        drop_handoff_preamble(&mut messages, &words.iter().collect::<Vec<_>>(), 2);
        assert_eq!(texts(&messages), ["first ask", "reply", "second ask"]);
        assert_eq!(messages[2].actions_before, 3, "Actions stay counted");
    }

    #[test]
    fn without_the_users_words_in_the_provider_nothing_is_dropped() {
        let mut messages = vec![
            message(Role::User, "summary"),
            message(Role::User, "reworded"),
        ];
        let words = [word("as typed", 2)];
        drop_handoff_preamble(&mut messages, &words.iter().collect::<Vec<_>>(), 2);
        assert_eq!(texts(&messages), ["summary", "reworded"]);
    }
}
