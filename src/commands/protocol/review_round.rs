//! `edict protocol review-round`: where a security review stands in its loop.
//!
//! A dedicated security reviewer is a fresh session every round. Left to
//! itself it re-audits the whole range each time and finds the next edge case
//! it had not reached yet, so long reviews converge one finding per round.
//! `.agents/edict/security-review.md` fixes that with a delta re-review and a
//! round-based convergence rule, and both need two facts the reviewer must not
//! guess: which round this is, and which commit it last voted on.
//!
//! Use Seal's reviewer-specific rounds API, or the event log on old releases:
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
    /// True when the workspace supports Seal's focused verification API.
    pub focused_rereview: bool,
    /// IDs from the last vote. Unknown links must never become an empty list.
    pub blocking_threads: Option<Vec<String>>,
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
        focused_rereview: false,
        blocking_threads: None,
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

fn from_rounds(review_id: &str, reviewer: &str, json: &str) -> anyhow::Result<ReviewRound> {
    use anyhow::{Context, ensure};
    let data: Value = serde_json::from_str(json)?;
    ensure!(
        data["review_id"] == review_id && data["reviewer"] == reviewer,
        "Seal rounds returned a different review or reviewer"
    );
    // `complete` may be false for a legacy BLOCK with unknown thread links.
    ensure!(
        data["history_complete"] == true,
        "incomplete Seal vote history"
    );
    let votes = data["rounds"].as_array().context("missing Seal rounds")?;
    let round = u32::try_from(votes.len() + 1)?;
    ensure!(data["next_round"] == round, "inconsistent Seal round count");
    let mut result = ReviewRound {
        review_id: review_id.into(),
        reviewer: reviewer.into(),
        round,
        prev_target: None,
        prev_vote: None,
        blocks: 0,
        focused_rereview: true,
        blocking_threads: None,
    };
    for (index, vote) in votes.iter().enumerate() {
        ensure!(
            vote["round"] == index + 1 && vote["reviewer"] == reviewer,
            "inconsistent Seal vote sequence"
        );
        let kind = str_field(vote, "vote").context("missing vote")?;
        ensure!(matches!(kind, "block" | "lgtm"), "unknown Seal vote");
        result.blocks += u32::from(kind == "block");
        result.prev_vote = Some(kind.into());
    }
    if let Some(last) = votes.last() {
        result.prev_target = Some(
            str_field(last, "target_commit")
                .and_then(anchor_commit)
                .context("missing or invalid previous vote target")?,
        );
        let links = &last["blocking_threads"];
        if !links.is_null() {
            let ids: Vec<String> = serde_json::from_value(links["ids"].clone())?;
            ensure!(
                links["count"] == ids.len()
                    && ids
                        .iter()
                        .all(|id| super::shell::validate_thread_id(id).is_ok()),
                "invalid Seal blocker links"
            );
            result.blocking_threads = Some(ids);
        }
    }
    Ok(result)
}

/// Cross-check the two Seal snapshots before launching. An old unlinked BLOCK
/// needs manual thread reconstruction, but can still have a valid patch.
fn validate_scope(round: &ReviewRound, head: &str, view: &Value) -> anyhow::Result<()> {
    use anyhow::ensure;
    ensure!(
        view["review_id"] == round.review_id
            && view["reviewer"] == round.reviewer
            && view["history_complete"] == true
            && view["next_round"] == round.round,
        "Seal verification history changed or is incomplete"
    );
    let diff = &view["diff"];
    ensure!(
        anchor_commit(head).is_some()
            && view["current_target"] == head
            && diff["to_commit"] == head
            && diff["patch"].is_string(),
        "missing Seal patch or target differs from workspace HEAD"
    );
    let prev = &view["previous_vote"];
    if round.round == 1 {
        ensure!(
            view["complete"] == true
                && view["scope"] == "full_review"
                && prev.is_null()
                && str_field(view, "persisted_base")
                    .and_then(anchor_commit)
                    .is_some()
                && diff["from_commit"] == view["persisted_base"],
            "first review requires the full persisted range"
        );
        return Ok(());
    }
    ensure!(
        view["scope"] == "since_last_vote"
            && str_field(prev, "vote") == round.prev_vote.as_deref()
            && str_field(prev, "target_commit") == round.prev_target.as_deref()
            && diff["from_commit"] == prev["target_commit"],
        "Seal verification does not start at the previous vote"
    );
    if let Some(ids) = &round.blocking_threads {
        let threads = view["prior_blockers"].as_array();
        ensure!(
            view["complete"] == true
                && threads.is_some_and(|threads| threads.len() == ids.len()
                    && ids
                        .iter()
                        .all(|id| threads.iter().any(|t| t["thread_id"] == *id))),
            "incomplete or inconsistent prior blockers"
        );
    } else {
        ensure!(
            round.prev_vote.as_deref() == Some("block")
                && view["complete"] == false
                && view["missing"]
                    .as_array()
                    .is_some_and(|gaps| gaps.len() == 1 && gaps[0]["kind"] == "blocker_links"),
            "incomplete verification beyond legacy blocker links"
        );
    }
    Ok(())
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
    verify_head: Option<&str>,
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
    let round = match ProtocolContext::seal_rounds(review_id, workspace, reviewer) {
        Ok(Some(data)) => from_rounds(review_id, reviewer, &data),
        Ok(None) => ProtocolContext::review_event_log(review_id, workspace)
            .map_err(anyhow::Error::from)
            .and_then(|log| Ok(compute(review_id, reviewer, &log)?)),
        Err(error) => Err(error.into()),
    }
    .map_err(|e| ProtocolExitError::operational("review-round", e.to_string()))?;

    if round.focused_rereview
        && let Some(head) = verify_head
    {
        let raw = ProtocolContext::verification_view(review_id, workspace, reviewer)
            .map_err(|e| ProtocolExitError::operational("review-round", e.to_string()))?;
        validate_scope(&round, head, &serde_json::from_str(&raw)?)
            .map_err(|e| ProtocolExitError::operational("review-round", e.to_string()))?;
    }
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

    #[test]
    fn focused_rounds_distinguish_legacy_and_linked_votes() {
        let mut data = serde_json::json!({
            "review_id":"cr-1","reviewer":"alice","history_complete":true,"complete":false,
            "next_round":2,"rounds":[{"round":1,"reviewer":"alice","vote":"block",
                "target_commit":SHA_A,"blocking_threads":null}]
        });
        let parse = |v: &Value| from_rounds("cr-1", "alice", &v.to_string());
        assert_eq!(parse(&data).unwrap().blocking_threads, None);
        data["rounds"][0]["blocking_threads"] = serde_json::json!({"count":0,"ids":[]});
        assert_eq!(parse(&data).unwrap().blocking_threads, Some(vec![]));
        data["rounds"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "round":2,"reviewer":"alice","vote":"block","target_commit":SHA_B,
                "blocking_threads":{"count":1,"ids":["th-1234"]}
            }));
        assert!(parse(&data).is_err());
        data["next_round"] = 3.into();
        let result = parse(&data).unwrap();
        assert!(result.focused_rereview);
        assert_eq!((result.round, result.blocks), (3, 2));
        assert_eq!(result.prev_target.as_deref(), Some(SHA_B));
        assert_eq!(result.blocking_threads.unwrap(), ["th-1234"]);
        assert!(from_rounds("cr-1", "bob", &data.to_string()).is_err());
        data["history_complete"] = false.into();
        assert!(parse(&data).is_err());
    }

    #[test]
    fn verification_requires_matching_range_and_prior_blockers() {
        let mut round = ReviewRound {
            review_id: "cr-1".into(),
            reviewer: "alice".into(),
            round: 1,
            prev_target: None,
            prev_vote: None,
            blocks: 0,
            focused_rereview: true,
            blocking_threads: None,
        };
        let mut view = serde_json::json!({
            "review_id":"cr-1","reviewer":"alice","history_complete":true,"complete":true,
            "next_round":1,"scope":"full_review","persisted_base":SHA_A,"current_target":SHA_C,
            "previous_vote":null,"prior_blockers":[],
            "diff":{"from_commit":SHA_A,"to_commit":SHA_C,"patch":"changes"}
        });
        validate_scope(&round, SHA_C, &view).unwrap();
        assert!(validate_scope(&round, SHA_B, &view).is_err());
        round.round = 2;
        round.blocks = 1;
        round.prev_target = Some(SHA_B.into());
        round.prev_vote = Some("block".into());
        round.blocking_threads = Some(vec!["th-1234".into()]);
        view["next_round"] = 2.into();
        view["previous_vote"] = serde_json::json!({"vote":"block","target_commit":SHA_B});
        view["scope"] = "since_last_vote".into();
        assert!(validate_scope(&round, SHA_C, &view).is_err());
        view["diff"]["from_commit"] = SHA_B.into();
        assert!(validate_scope(&round, SHA_C, &view).is_err());
        view["prior_blockers"] = serde_json::json!([{"thread_id":"th-1234","disposition":"fixed"}]);
        validate_scope(&round, SHA_C, &view).unwrap();
        view["diff"]["from_commit"] = SHA_A.into();
        assert!(validate_scope(&round, SHA_C, &view).is_err());
        view["diff"]["from_commit"] = SHA_B.into();
        round.blocking_threads = None;
        view["prior_blockers"] = Value::Null;
        view["complete"] = false.into();
        view["missing"] = serde_json::json!([{"kind":"blocker_links"}]);
        validate_scope(&round, SHA_C, &view).unwrap();
        view["missing"] = serde_json::json!([{"kind":"blocker_links"},{"kind":"diff"}]);
        assert!(validate_scope(&round, SHA_C, &view).is_err());
    }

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
