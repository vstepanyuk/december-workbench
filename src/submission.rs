//! Serializes reviewed answer submissions and protects against duplicate POSTs.

use std::{
    collections::BTreeMap,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result, bail, ensure};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::{
    aoc::{Session, SubmissionKind, SubmissionReply},
    backend::{Backend, finish},
    storage::{Day, Part},
};

const MAX_ANSWER_BYTES: usize = 1024;
// Play it safe if AoC reports a wait but its duration is not recognized.
const FALLBACK_COOLDOWN: Duration = Duration::from_secs(15 * 60);

// A single gate spans the read, preflight, reservation, POST and any cooldown write.
// The map retains session deadlines in this process only when they cannot be saved.
static SUBMISSIONS: Mutex<BTreeMap<String, Duration>> = Mutex::const_new(BTreeMap::new());

/// Returns the exact value to review and submit, without surrounding whitespace.
pub(crate) fn normalize_answer(answer: &str) -> Result<&str> {
    ensure!(
        !answer
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}')),
        "Use a single line of text without control characters for the answer"
    );
    let normalized = answer.trim();
    ensure!(!normalized.is_empty(), "Enter an answer before submitting");
    ensure!(
        normalized.len() <= MAX_ANSWER_BYTES,
        "Keep the answer within {MAX_ANSWER_BYTES} bytes"
    );
    Ok(normalized)
}

/// Submits one reviewed answer only if the signed-in puzzle currently offers that part.
pub(crate) async fn submit(
    backend: Backend,
    session: Session,
    day: Day,
    part: Part,
    answer: String,
) -> Result<SubmissionReply> {
    let answer = normalize_answer(&answer)?;
    let attempt = attempt_key(day, part, answer);
    let mut unpersisted_cooldowns = SUBMISSIONS.lock().await;
    let read_session = session.clone();
    let mut ledger = finish(backend.disk(move |store| store.submission_ledger(&read_session)))
        .await
        .context("Could not read the local submission history. Check access to the app data folder before submitting")?;

    let now = unix_time();
    if let Some(deadline) = ledger
        .cooldown_until
        .max(unpersisted_cooldowns.get(session.cache_scope()).copied())
        && deadline > now
    {
        let remaining = deadline - now;
        let seconds = remaining
            .as_secs()
            .saturating_add(u64::from(remaining.subsec_nanos() != 0));
        return Ok(SubmissionReply {
            kind: SubmissionKind::Cooldown,
            retry_after: Some(remaining),
            message: format!(
                "Advent of Code is still on cooldown. Wait {seconds}s before submitting again."
            ),
        });
    }
    unpersisted_cooldowns.remove(session.cache_scope());

    if !ledger.attempts.insert(attempt.clone()) {
        bail!(
            "This answer is already recorded for {}. Check its status on Advent of Code before submitting a different answer",
            part.label()
        );
    }

    let available = backend.aoc.submission_part(&session, day).await.context(
        "Could not check the answer form on Advent of Code. Check your connection and session",
    )?;
    if available != Some(part) {
        let requested = part.label();
        let message = match available {
            Some(available) => format!(
                "Advent of Code is accepting {} answers, not {requested}. Review the answer for {} before submitting.",
                available.label(),
                available.label()
            ),
            None => format!(
                "Advent of Code has no answer form for {requested}. Check the puzzle on Advent of Code to see whether it is unlocked or already solved."
            ),
        };
        return Ok(SubmissionReply {
            kind: SubmissionKind::Unavailable,
            retry_after: None,
            message,
        });
    }

    // Keep the gate with the blocking write so cancelling the waiter cannot race a later submission.
    let write_session = session.clone();
    let (mut unpersisted_cooldowns, mut ledger) = finish(backend.disk(move |store| {
        store.save_submission_ledger(&write_session, &ledger)?;
        Ok((unpersisted_cooldowns, ledger))
    }))
    .await
    .context("Could not record the answer locally. Check access to the app data folder before submitting")?;

    let mut reply = backend
        .aoc
        .post_answer(&session, day, part, answer)
        .await
        .context("Advent of Code did not confirm the result. Check the puzzle on Advent of Code before submitting a different answer")?;

    match reply.kind {
        SubmissionKind::Cooldown => {
            // A pure cooldown rejected the request without grading the candidate.
            ledger.attempts.remove(&attempt);
        }
        SubmissionKind::Incorrect => {}
        // The reservation is already durable. Accepted does not depend on another write.
        SubmissionKind::Accepted | SubmissionKind::Unavailable => return Ok(reply),
        SubmissionKind::Unknown => {
            reply.message.push_str(
                " Check the puzzle on Advent of Code before submitting a different answer.",
            );
            return Ok(reply);
        }
    }

    let wait = reply.retry_after.unwrap_or(FALLBACK_COOLDOWN);
    if reply.retry_after.is_none() {
        let minutes = FALLBACK_COOLDOWN.as_secs() / 60;
        reply
            .message
            .push_str(&format!(" Wait {minutes} minutes before submitting again."));
    }
    reply.retry_after = Some(wait);
    let deadline = unix_time().saturating_add(wait);
    ledger.cooldown_until = Some(deadline);
    unpersisted_cooldowns.insert(session.cache_scope().to_owned(), deadline);
    if let Err(error) = finish(backend.disk(move |store| {
        store.save_submission_ledger(&session, &ledger)?;
        unpersisted_cooldowns.remove(session.cache_scope());
        Ok(())
    }))
    .await
    {
        reply.message.push_str(&format!(
            " The cooldown applies until it expires or the app closes, but could not be saved ({error:#}). Check access to the app data folder before submitting again."
        ));
    }
    Ok(reply)
}

fn attempt_key(day: Day, part: Part, answer: &str) -> String {
    let level = match part {
        Part::One => 1,
        Part::Two => 2,
    };
    let mut digest = Sha256::new();
    digest.update(day.year.to_be_bytes());
    digest.update([day.day, level]);
    digest.update(answer.as_bytes());
    hex::encode(digest.finalize())
}

fn unix_time() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_uses_one_nonblank_line_of_bounded_text() -> Result<()> {
        assert_eq!(normalize_answer("   café  au lait  ")?, "café  au lait");
        for input in [
            "  ",
            "12\r\n34",
            "12\n",
            "12\t34",
            "12\u{85}34",
            "12\u{2028}34",
            "1\u{0}2",
        ] {
            assert!(normalize_answer(input).is_err(), "accepted {input:?}");
        }
        assert!(normalize_answer(&"é".repeat(513)).is_err());
        Ok(())
    }

    #[test]
    fn dedup_keeps_the_same_candidate_independent_across_year_day_and_part() -> Result<()> {
        let day = Day { year: 2024, day: 1 };
        let answer = "42";
        let key = attempt_key(day, Part::One, answer);
        assert_eq!(key, attempt_key(day, Part::One, normalize_answer(" 42 ")?));
        assert_ne!(key, attempt_key(day, Part::Two, answer));
        assert_ne!(key, attempt_key(Day { day: 2, ..day }, Part::One, answer));
        assert_ne!(
            key,
            attempt_key(Day { year: 2025, ..day }, Part::One, answer)
        );
        Ok(())
    }
}
