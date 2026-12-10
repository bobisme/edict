//! `edict protocol review-round`: where a security review stands in its loop.
//!
//! A dedicated security reviewer is a fresh session every round. Left to
//! itself it re-audits the whole range each time and finds the next edge case
//! it had not reached yet, so long reviews converge one finding per round.
//! `.agents/edict/security-review.md` fixes that with a delta re-review and a
//! round-based convergence rule, and both need two facts the reviewer must not
//! guess: which round this is, and which commit it last voted on.
//!
//! Both come from the review's Seal event log
//! (`.seal/reviews/<id>/events.jsonl` in the workspace):
//!
//! - **round** — votes already cast by the reviewer, plus one. Each vote closes
//!   a round; the launch about to happen is the next one.
//! - **`prev_target`** — the review's anchor commit when the reviewer last voted:
//!   the base of the delta a re-review must check.
//!
//! The output is plain data (a number, a hex commit id, a fixed vote word), so
//! the Launch contract can read it with `jq` without interpolating anything a
//! reviewer or author wrote.

use serde::Serialize;
use serde_json::Value;

use super::super::doctor::OutputFormat;
use super::context::ProtocolContext;
use super::exit_policy::ProtocolExitError;

/// Where one review stands for one reviewer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewRound {
    pub review_id: String,
    pub reviewer: String,
    /// The round about to be reviewed, starting at 1.
    pub round: u32,
    /// The commit the reviewer last voted on, if it voted on a git commit.
    pub prev_target: Option<String>,
    /// The reviewer's last vote (`lgtm` or `block`), if any.
    pub prev_vote: Option<String>,
    /// How many of the reviewer's votes were blocks.
    pub blocks: u32,
}

/// Error parsing a Seal event log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventLogError(pub String);

impl std::fmt::Display for EventLogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for EventLogError {}

/// The commit an `scm_anchor` names, if it is a git commit.
///
/// Seal writes git anchors as `detached:<sha>`. A jj change id is not a commit
/// the reviewer can diff against, so it yields `None` and the re-review falls
/// back to the whole range.
fn anchor_commit(anchor: &str) -> Option<String> {
    let sha = anchor.strip_prefix("detached:").unwrap_or(anchor);
    ((7..=64).contains(&sha.len()) && sha.chars().all(|c| c.is_ascii_hexdigit()))
        .then(|| sha.to_ascii_lowercase())
}

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// Compute where `review_id` stands for `reviewer` from its Seal event log.
///
/// Fails closed: a line that is not JSON, or an event without a type, is an
/// error rather than a skipped line, because skipping a vote would undercount
/// the round and loosen the convergence rule in the wrong direction. Events
/// for another review id are an error too: the log was read from the wrong
/// place.
///
/// # Errors
///
/// Returns an error for a malformed line, an event for another review, or a
/// log with no `ReviewCreated` event.
pub fn compute(review_id: &str, reviewer: &str, log: &str) -> Result<ReviewRound, EventLogError> {
    let mut created = false;
    let mut anchor: Option<String> = None;
    let mut round = ReviewRound {
        review_id: review_id.to_string(),
        reviewer: reviewer.to_string(),
        round: 1,
        prev_target: None,
        prev_vote: None,
        blocks: 0,
    };

    for (index, line) in log.lines().enumerate() {
        let lineno = index + 1;
        if line.trim().is_empty() {
            continue;
        }
        let event: Value = serde_json::from_str(line)
            .map_err(|e| EventLogError(format!("line {lineno}: not JSON: {e}")))?;
        let kind = str_field(&event, "event")
            .ok_or_else(|| EventLogError(format!("line {lineno}: no event type")))?;
        let data = event.get("data").unwrap_or(&Value::Null);

        if let Some(id) = str_field(data, "review_id")
            && id != review_id
        {
            return Err(EventLogError(format!(
                "line {lineno}: event for review {id}, expected {review_id}"
            )));
        }

        match kind {
            "ReviewCreated" => {
                created = true;
                anchor = str_field(data, "scm_anchor")
                    .and_then(anchor_commit)
                    .or_else(|| str_field(data, "initial_commit").and_then(anchor_commit));
            }
            "ReviewRetargeted" => {
                anchor = str_field(data, "new_scm_anchor").and_then(anchor_commit);
            }
            "ReviewerVoted" => {
                let voter = str_field(data, "reviewer").or_else(|| str_field(&event, "author"));
                if voter != Some(reviewer) {
                    continue;
                }
                let vote = str_field(data, "vote").unwrap_or_default();
                let vote = match vote {
                    "lgtm" | "block" => vote,
                    other => {
                        return Err(EventLogError(format!(
                            "line {lineno}: unknown vote {other:?}"
                        )));
                    }
                };
                round.round = round.round.saturating_add(1);
                if vote == "block" {
                    round.blocks = round.blocks.saturating_add(1);
                }
                round.prev_vote = Some(vote.to_string());
                round.prev_target.clone_from(&anchor);
            }
            _ => {}
        }
    }

    if !created {
        return Err(EventLogError(format!(
            "no ReviewCreated event for {review_id}"
        )));
    }
    Ok(round)
}

/// Render as `key=value` lines. Every value is a number, a hex commit id, a
/// fixed vote word or empty, so the lines are safe to read in a shell.
#[must_use]
pub fn render_text(round: &ReviewRound) -> String {
    format!(
        "review_id={}\nreviewer={}\nround={}\nprev_target={}\nprev_vote={}\nblocks={}\n",
        round.review_id,
        round.reviewer,
        round.round,
        round.prev_target.as_deref().unwrap_or_default(),
        round.prev_vote.as_deref().unwrap_or_default(),
        round.blocks,
    )
}

/// Run `edict protocol review-round`.
///
/// # Errors
///
/// Returns an operational error if the ids are invalid, the event log cannot be
/// read, or it does not parse.
pub fn execute(
    review_id: &str,
    workspace: &str,
    reviewer: &str,
    format: OutputFormat,
) -> anyhow::Result<()> {
    if !reviewer
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '/' | '.'))
        || reviewer.is_empty()
    {
        return Err(ProtocolExitError::operational(
            "review-round",
            format!("invalid reviewer name: {reviewer}"),
        )
        .into());
    }
    let log = ProtocolContext::review_event_log(review_id, workspace)
        .map_err(|e| ProtocolExitError::operational("review-round", e.to_string()))?;
    let round = compute(review_id, reviewer, &log)
        .map_err(|e| ProtocolExitError::operational("review-round", e.to_string()))?;

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&round)?),
        OutputFormat::Text | OutputFormat::Pretty => print!("{}", render_text(&round)),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA_A: &str = "90dff78b90fab1a2573b9d76929832a00d379b71";
    const SHA_B: &str = "9301085708b75d6b92c15a26030180991d48447f";
    const SHA_C: &str = "cef59e9ec24c9173646592efe5b9cbd76bc6bc33";

    fn ev(author: &str, event: &str, data: &serde_json::Value) -> String {
        serde_json::json!({"ts": "2026-12-10T00:00:00Z", "author": author, "event": event, "data": data})
            .to_string()
    }

    fn created(anchor: &str) -> String {
        ev(
            "dev",
            "ReviewCreated",
            &serde_json::json!({"review_id": "cr-1", "scm_anchor": format!("detached:{anchor}"), "initial_commit": anchor}),
        )
    }

    fn voted(author: &str, vote: &str) -> String {
        ev(
            author,
            "ReviewerVoted",
            &serde_json::json!({"review_id": "cr-1", "vote": vote, "reason": "x"}),
        )
    }

    fn retarget(new: &str) -> String {
        ev(
            "dev",
            "ReviewRetargeted",
            &serde_json::json!({"review_id": "cr-1", "new_scm_anchor": format!("detached:{new}")}),
        )
    }

    fn requested() -> String {
        ev(
            "dev",
            "ReviewersRequested",
            &serde_json::json!({"review_id": "cr-1", "reviewers": ["edict-security"]}),
        )
    }

    #[test]
    fn first_round_has_no_previous_target() {
        let log = [created(SHA_A), requested()].join("\n");
        let r = compute("cr-1", "edict-security", &log).unwrap();
        assert_eq!(r.round, 1);
        assert_eq!(r.prev_target, None);
        assert_eq!(r.prev_vote, None);
        assert_eq!(r.blocks, 0);
    }

    #[test]
    fn each_vote_closes_a_round_and_records_the_anchor_it_covered() {
        // Round 1 blocks on A; the author retargets to B and the reviewer
        // blocks again; the author retargets to C. The next launch is round 3
        // and its delta base is B, not A or C.
        let log = [
            created(SHA_A),
            requested(),
            voted("edict-security", "block"),
            requested(),
            retarget(SHA_B),
            voted("edict-security", "block"),
            retarget(SHA_C),
            requested(),
        ]
        .join("\n");
        let r = compute("cr-1", "edict-security", &log).unwrap();
        assert_eq!(r.round, 3);
        assert_eq!(r.prev_target.as_deref(), Some(SHA_B));
        assert_eq!(r.prev_vote.as_deref(), Some("block"));
        assert_eq!(r.blocks, 2);
    }

    #[test]
    fn other_reviewers_votes_do_not_count() {
        let log = [
            created(SHA_A),
            voted("edict-dev", "lgtm"),
            voted("edict-security", "block"),
        ]
        .join("\n");
        let r = compute("cr-1", "edict-security", &log).unwrap();
        assert_eq!(r.round, 2);
        assert_eq!(r.blocks, 1);
    }

    #[test]
    fn reviewer_field_in_data_wins_over_author() {
        let line = ev(
            "someone-else",
            "ReviewerVoted",
            &serde_json::json!({"review_id": "cr-1", "vote": "block", "reviewer": "edict-security"}),
        );
        let log = [created(SHA_A), line].join("\n");
        assert_eq!(compute("cr-1", "edict-security", &log).unwrap().round, 2);
    }

    #[test]
    fn malformed_line_fails_closed() {
        let log = [created(SHA_A), "{not json".to_string()].join("\n");
        assert!(compute("cr-1", "edict-security", &log).is_err());
    }

    #[test]
    fn event_for_another_review_fails_closed() {
        let other = ev(
            "edict-security",
            "ReviewerVoted",
            &serde_json::json!({"review_id": "cr-2", "vote": "block"}),
        );
        let log = [created(SHA_A), other].join("\n");
        assert!(compute("cr-1", "edict-security", &log).is_err());
    }

    #[test]
    fn unknown_vote_fails_closed() {
        let log = [created(SHA_A), voted("edict-security", "maybe")].join("\n");
        assert!(compute("cr-1", "edict-security", &log).is_err());
    }

    #[test]
    fn missing_creation_fails_closed() {
        assert!(compute("cr-1", "edict-security", &voted("edict-security", "block")).is_err());
        assert!(compute("cr-1", "edict-security", "").is_err());
    }

    #[test]
    fn jj_anchor_yields_no_delta_base() {
        let line = ev(
            "dev",
            "ReviewCreated",
            &serde_json::json!({"review_id": "cr-1", "scm_anchor": "vtztklykqvuskotzxswmlmuqvqotuppl"}),
        );
        let log = [line, voted("edict-security", "block")].join("\n");
        let r = compute("cr-1", "edict-security", &log).unwrap();
        assert_eq!(r.round, 2);
        assert_eq!(r.prev_target, None);
    }

    #[test]
    fn text_output_is_plain_key_values() {
        let log = [created(SHA_A), voted("edict-security", "block")].join("\n");
        let r = compute("cr-1", "edict-security", &log).unwrap();
        assert_eq!(
            render_text(&r),
            format!(
                "review_id=cr-1\nreviewer=edict-security\nround=2\nprev_target={SHA_A}\nprev_vote=block\nblocks=1\n"
            )
        );
    }

    #[test]
    fn real_seal_log_shape_parses() {
        // Trimmed from a real seal event log (cr-2dajj1): the vote carries no
        // reviewer field, so the event author is the voter.
        let log = r#"{"ts":"2026-09-23T17:55:46Z","author":"edict-6jkvat","event":"ReviewCreated","data":{"review_id":"cr-2dajj1","jj_change_id":"detached:90dff78b90fab1a2573b9d76929832a00d379b71","scm_kind":"git","scm_anchor":"detached:90dff78b90fab1a2573b9d76929832a00d379b71","initial_commit":"90dff78b90fab1a2573b9d76929832a00d379b71","title":"t","description":"d"}}
{"ts":"2026-09-23T17:56:00Z","author":"edict-6jkvat","event":"ReviewersRequested","data":{"review_id":"cr-2dajj1","reviewers":["edict-security"]}}
{"ts":"2026-09-23T18:00:00Z","author":"edict-security","event":"ThreadCreated","data":{"thread_id":"th-1","review_id":"cr-2dajj1","file_path":"a.rs","selection":{"type":"Line","line":1},"commit_hash":"90dff78b90fab1a2573b9d76929832a00d379b71"}}
{"ts":"2026-09-23T18:01:00Z","author":"edict-security","event":"CommentAdded","data":{"comment_id":"th-1.1","thread_id":"th-1"}}
{"ts":"2026-09-23T18:02:00Z","author":"edict-security","event":"ReviewerVoted","data":{"review_id":"cr-2dajj1","vote":"block","reason":"[severity:medium] BLOCK"}}
{"ts":"2026-09-23T18:30:00Z","author":"edict-6jkvat","event":"ReviewersRequested","data":{"review_id":"cr-2dajj1","reviewers":["edict-security"]}}
{"ts":"2026-09-23T18:31:00Z","author":"edict-6jkvat","event":"ReviewRetargeted","data":{"review_id":"cr-2dajj1","old_scm_anchor":"detached:90dff78b90fab1a2573b9d76929832a00d379b71","new_scm_anchor":"detached:9301085708b75d6b92c15a26030180991d48447f"}}
{"ts":"2026-09-23T18:40:00Z","author":"edict-security","event":"ThreadResolved","data":{"thread_id":"th-1","reason":"fixed"}}
"#;
        let r = compute("cr-2dajj1", "edict-security", log).unwrap();
        assert_eq!(r.round, 2);
        assert_eq!(r.prev_target.as_deref(), Some(SHA_A));
        assert_eq!(r.prev_vote.as_deref(), Some("block"));
    }
}
