//! `edict review-stats`: how the security-review loop is actually behaving.
//!
//! Reads every Seal event log under the trunk's `.seal/reviews/` and reports,
//! for one reviewer identity (default `<project>-security`):
//!
//! - rounds per review (one round per reviewer vote, the same count
//!   `edict protocol review-round` uses; a re-request that never got a vote,
//!   such as a relaunch after a timeout, is not a round), as percentiles and as
//!   buckets with each bucket's share of review wall time;
//! - per-round time: reviewer (request to vote), author fix (block to the next
//!   request), and approval to merge;
//! - the `risk:`/`severity:` tag on each new reviewer thread, by round;
//! - blocking votes, split by the most severe new thread they opened, and the
//!   time spent in rounds that followed a block that opened only medium/low
//!   threads — the loops the security-review severity gate is meant to stop;
//! - follow-up bones filed by `edict protocol finish`, and how many were later
//!   escalated (an escaped-defect signal: the gate deferred something real).
//!
//! `--since`/`--until` select reviews by creation time, so a run before and a
//! run after a policy change can be compared.
//!
//! The computation ([`parse_review`], [`aggregate`]) is pure; only
//! [`ReviewStatsArgs::execute`] touches the filesystem and `bn`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::Context;
use chrono::{DateTime, FixedOffset, NaiveDate};
use regex::Regex;
use serde::Serialize;
use serde_json::Value;

use super::doctor::OutputFormat;

/// Title prefix of the bones `edict protocol finish` files for open threads.
pub const FOLLOW_UP_TITLE_PREFIX: &str = "Follow-ups from security review";

/// Severity read from a thread's first reviewer comment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Critical,
    High,
    Medium,
    Low,
    Untagged,
}

impl Severity {
    const fn index(self) -> usize {
        match self {
            Self::Critical => 0,
            Self::High => 1,
            Self::Medium => 2,
            Self::Low => 3,
            Self::Untagged => 4,
        }
    }

    const fn blocks_under_gate(self) -> bool {
        matches!(self, Self::Critical | Self::High)
    }
}

static TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:risk|severity)\s*[:=]\s*(critical|high|medium|low|info)\b")
        .expect("valid regex")
});

/// The first `risk:`/`severity:` tag in a comment. `info` counts as low.
#[must_use]
pub fn severity_of(body: &str) -> Severity {
    TAG.captures(body).map_or(Severity::Untagged, |c| {
        match c[1].to_ascii_lowercase().as_str() {
            "critical" => Severity::Critical,
            "high" => Severity::High,
            "medium" => Severity::Medium,
            _ => Severity::Low,
        }
    })
}

type Ts = DateTime<FixedOffset>;

/// One completed round: the reviewer's request and its vote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Round {
    /// When this round was requested (or the review created, if never requested).
    pub requested_at: Ts,
    pub voted_at: Ts,
    pub blocked: bool,
    /// Severity of each thread the reviewer opened in this round.
    pub new_threads: Vec<Severity>,
    /// For a block: time from the vote to the next request, if there was one.
    pub fix_secs: Option<i64>,
}

/// One review's history for one reviewer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timeline {
    pub review_id: String,
    pub title: String,
    pub created_at: Ts,
    pub rounds: Vec<Round>,
    pub merged_at: Option<Ts>,
}

impl Timeline {
    /// First request (or creation) to the last vote, in seconds.
    #[must_use]
    pub fn wall_secs(&self) -> i64 {
        match (self.rounds.first(), self.rounds.last()) {
            (Some(first), Some(last)) => (last.voted_at - first.requested_at).num_seconds(),
            _ => 0,
        }
    }
}

fn ts(event: &Value) -> Option<Ts> {
    event
        .get("ts")
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
}

fn s<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// Build one review's timeline for `reviewer` from its event log.
///
/// Lenient, unlike `review-round`: this is reporting over history, so a line
/// that does not parse is skipped and counted in `skipped` rather than failing
/// the whole report.
#[must_use]
pub fn parse_review(review_id: &str, log: &str, reviewer: &str) -> (Option<Timeline>, usize) {
    let mut skipped = 0;
    let mut created_at: Option<Ts> = None;
    let mut title = String::new();
    let mut merged_at = None;
    let mut rounds: Vec<Round> = Vec::new();
    // Start of the round in progress: the first request since the last vote.
    let mut pending_request: Option<Ts> = None;
    // Threads opened in the round in progress, and their first-comment tags.
    let mut open_round_threads: Vec<String> = Vec::new();
    let mut thread_severity: HashMap<String, Severity> = HashMap::new();
    let mut thread_round: HashMap<String, usize> = HashMap::new();

    for line in log.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            skipped += 1;
            continue;
        };
        let (Some(kind), Some(at)) = (s(&event, "event"), ts(&event)) else {
            skipped += 1;
            continue;
        };
        let author = s(&event, "author").unwrap_or_default();
        let data = event.get("data").unwrap_or(&Value::Null);
        match kind {
            "ReviewCreated" => {
                created_at = Some(at);
                title = s(data, "title").unwrap_or_default().to_string();
            }
            "ReviewersRequested" => {
                let includes = data
                    .get("reviewers")
                    .and_then(Value::as_array)
                    .is_some_and(|r| r.iter().any(|x| x.as_str() == Some(reviewer)));
                if includes {
                    if let Some(last) = rounds.last_mut()
                        && last.blocked
                        && last.fix_secs.is_none()
                    {
                        last.fix_secs = Some((at - last.voted_at).num_seconds());
                    }
                    pending_request.get_or_insert(at);
                }
            }
            "ThreadCreated" if author == reviewer => {
                if let Some(id) = s(data, "thread_id") {
                    thread_round.insert(id.to_string(), rounds.len());
                    open_round_threads.push(id.to_string());
                }
            }
            "CommentAdded" if author == reviewer => {
                if let (Some(id), Some(body)) = (s(data, "thread_id"), s(data, "body"))
                    && thread_round.contains_key(id)
                {
                    thread_severity
                        .entry(id.to_string())
                        .or_insert_with(|| severity_of(body));
                }
            }
            "ReviewerVoted" => {
                let voter = s(data, "reviewer").unwrap_or(author);
                if voter != reviewer {
                    continue;
                }
                let start = pending_request.take().or(created_at).unwrap_or(at);
                let new_threads = std::mem::take(&mut open_round_threads)
                    .iter()
                    .map(|id| {
                        thread_severity
                            .get(id)
                            .copied()
                            .unwrap_or(Severity::Untagged)
                    })
                    .collect();
                rounds.push(Round {
                    requested_at: start,
                    voted_at: at,
                    blocked: s(data, "vote") == Some("block"),
                    new_threads,
                    fix_secs: None,
                });
            }
            "ReviewMerged" => merged_at = Some(at),
            _ => {}
        }
    }

    let timeline = created_at.map(|created_at| Timeline {
        review_id: review_id.to_string(),
        title,
        created_at,
        rounds,
        merged_at,
    });
    (timeline, skipped)
}

/// Nearest-rank percentile of an already sorted slice.
fn percentile(sorted: &[i64], p: f64) -> Option<i64> {
    if sorted.is_empty() {
        return None;
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "rank of a small in-memory slice"
    )]
    let rank = ((p / 100.0) * sorted.len() as f64).ceil().max(1.0) as usize;
    sorted.get(rank - 1).copied()
}

/// Median and p90 of a set of durations, in seconds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Spread {
    pub count: usize,
    pub median_secs: Option<i64>,
    pub p90_secs: Option<i64>,
}

fn spread(mut v: Vec<i64>) -> Spread {
    v.sort_unstable();
    Spread {
        count: v.len(),
        median_secs: percentile(&v, 50.0),
        p90_secs: percentile(&v, 90.0),
    }
}

/// One rounds-per-review bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Bucket {
    pub label: &'static str,
    pub reviews: usize,
    pub wall_secs: i64,
}

/// New reviewer threads in one round bucket, by severity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SeverityRow {
    pub rounds: &'static str,
    pub critical: usize,
    pub high: usize,
    pub medium: usize,
    pub low: usize,
    pub untagged: usize,
}

/// Blocking votes, by the most severe thread they opened.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Blocks {
    pub total: usize,
    /// Opened at least one critical or high thread.
    pub opened_high: usize,
    /// Opened threads, all tagged medium or low: these would not block under
    /// the severity gate (unless they were a regression).
    pub opened_only_medium_low: usize,
    /// Opened threads, none high, at least one untagged.
    pub opened_untagged: usize,
    /// Opened nothing: blocked on an earlier thread's fix.
    pub opened_none: usize,
    /// Fix time plus the next round's review time, after each
    /// medium/low-only block.
    pub secs_after_medium_low_blocks: i64,
}

/// What re-review rounds found. One new finding per round is the pattern the
/// whole-class rule targets; none means the round re-checked earlier fixes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LaterRounds {
    /// Rounds 2 and later.
    pub total: usize,
    pub opened_one: usize,
    pub opened_none: usize,
    pub opened_several: usize,
}

/// A review that took many rounds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Straggler {
    pub review_id: String,
    pub title: String,
    pub rounds: usize,
    pub wall_secs: i64,
}

/// Follow-up bones filed for open threads at LGTM.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct FollowUps {
    pub filed: usize,
    pub open: usize,
    pub done: usize,
    /// Labelled `risk:high`/`risk:critical` or urgency `urgent`: the gate
    /// deferred something that turned out to matter.
    pub escalated: usize,
    pub escalated_ids: Vec<String>,
}

/// The whole report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Stats {
    pub reviewer: String,
    pub reviews: usize,
    pub voted: usize,
    pub unvoted: usize,
    pub approved_at_last_vote: usize,
    pub blocked_at_last_vote: usize,
    pub skipped_lines: usize,
    pub rounds_p50: Option<i64>,
    pub rounds_p90: Option<i64>,
    pub rounds_max: Option<i64>,
    pub total_wall_secs: i64,
    pub buckets: Vec<Bucket>,
    pub reviewer_time: Spread,
    pub fix_time: Spread,
    pub approval_to_merge: Spread,
    pub severity_by_round: Vec<SeverityRow>,
    pub blocks: Blocks,
    pub later_rounds: LaterRounds,
    pub stragglers: Vec<Straggler>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub follow_ups: Option<FollowUps>,
}

const BUCKETS: [(&str, usize, usize); 4] = [
    ("1", 1, 1),
    ("2", 2, 2),
    ("3-4", 3, 4),
    ("5+", 5, usize::MAX),
];

fn bucket_index(n: usize) -> usize {
    BUCKETS
        .iter()
        .position(|&(_, lo, hi)| (lo..=hi).contains(&n))
        .unwrap_or(BUCKETS.len() - 1)
}

/// Aggregate timelines into a report. Reviews with no vote from the reviewer
/// count as `unvoted` and are left out of every round statistic.
#[must_use]
#[allow(
    clippy::too_many_lines,
    reason = "one pass over every round feeding several independent tallies"
)]
pub fn aggregate(reviewer: &str, timelines: &[Timeline], skipped_lines: usize) -> Stats {
    let voted: Vec<&Timeline> = timelines.iter().filter(|t| !t.rounds.is_empty()).collect();

    let mut rounds: Vec<i64> = voted
        .iter()
        .map(|t| i64::try_from(t.rounds.len()).unwrap_or(i64::MAX))
        .collect();
    rounds.sort_unstable();

    let mut buckets: Vec<Bucket> = BUCKETS
        .iter()
        .map(|&(label, ..)| Bucket {
            label,
            reviews: 0,
            wall_secs: 0,
        })
        .collect();
    let mut severity = [[0usize; 5]; 4];
    let mut reviewer_time = Vec::new();
    let mut fix_time = Vec::new();
    let mut approval_to_merge = Vec::new();
    let mut blocks = Blocks::default();
    let mut later = LaterRounds::default();

    for t in &voted {
        let b = &mut buckets[bucket_index(t.rounds.len())];
        b.reviews += 1;
        b.wall_secs += t.wall_secs();

        for (i, round) in t.rounds.iter().enumerate() {
            reviewer_time.push((round.voted_at - round.requested_at).num_seconds());
            for sev in &round.new_threads {
                severity[bucket_index(i + 1)][sev.index()] += 1;
            }
            if i > 0 {
                later.total += 1;
                match round.new_threads.len() {
                    0 => later.opened_none += 1,
                    1 => later.opened_one += 1,
                    _ => later.opened_several += 1,
                }
            }
            if !round.blocked {
                continue;
            }
            blocks.total += 1;
            if let Some(fix) = round.fix_secs {
                fix_time.push(fix);
            }
            if round.new_threads.is_empty() {
                blocks.opened_none += 1;
            } else if round.new_threads.iter().any(|s| s.blocks_under_gate()) {
                blocks.opened_high += 1;
            } else if round.new_threads.contains(&Severity::Untagged) {
                blocks.opened_untagged += 1;
            } else {
                blocks.opened_only_medium_low += 1;
                let next_review = t
                    .rounds
                    .get(i + 1)
                    .map_or(0, |n| (n.voted_at - n.requested_at).num_seconds());
                blocks.secs_after_medium_low_blocks += round.fix_secs.unwrap_or(0) + next_review;
            }
        }

        if let (Some(last), Some(merged)) = (t.rounds.last(), t.merged_at)
            && !last.blocked
        {
            approval_to_merge.push((merged - last.voted_at).num_seconds());
        }
    }

    let mut stragglers: Vec<Straggler> = voted
        .iter()
        .filter(|t| t.rounds.len() >= 5)
        .map(|t| Straggler {
            review_id: t.review_id.clone(),
            title: t.title.clone(),
            rounds: t.rounds.len(),
            wall_secs: t.wall_secs(),
        })
        .collect();
    stragglers.sort_by(|a, b| b.rounds.cmp(&a.rounds).then(b.wall_secs.cmp(&a.wall_secs)));
    stragglers.truncate(10);

    Stats {
        reviewer: reviewer.to_string(),
        reviews: timelines.len(),
        voted: voted.len(),
        unvoted: timelines.len() - voted.len(),
        approved_at_last_vote: voted
            .iter()
            .filter(|t| t.rounds.last().is_some_and(|r| !r.blocked))
            .count(),
        blocked_at_last_vote: voted
            .iter()
            .filter(|t| t.rounds.last().is_some_and(|r| r.blocked))
            .count(),
        skipped_lines,
        rounds_p50: percentile(&rounds, 50.0),
        rounds_p90: percentile(&rounds, 90.0),
        rounds_max: rounds.last().copied(),
        total_wall_secs: buckets.iter().map(|b| b.wall_secs).sum(),
        buckets,
        reviewer_time: spread(reviewer_time),
        fix_time: spread(fix_time),
        approval_to_merge: spread(approval_to_merge),
        severity_by_round: BUCKETS
            .iter()
            .zip(severity)
            .map(|(&(label, ..), row)| SeverityRow {
                rounds: label,
                critical: row[0],
                high: row[1],
                medium: row[2],
                low: row[3],
                untagged: row[4],
            })
            .collect(),
        blocks,
        later_rounds: later,
        stragglers,
        follow_ups: None,
    }
}

/// Count follow-up bones in `bn list --all --format json` output.
///
/// # Errors
///
/// Returns an error if the output is not the expected JSON.
pub fn follow_ups_from_bn(json: &str) -> anyhow::Result<FollowUps> {
    let v: Value = serde_json::from_str(json).context("bn list output is not JSON")?;
    let items = v
        .get("items")
        .and_then(Value::as_array)
        .context("bn list output has no items array")?;
    let mut f = FollowUps::default();
    for item in items {
        if !s(item, "title").is_some_and(|t| t.starts_with(FOLLOW_UP_TITLE_PREFIX)) {
            continue;
        }
        f.filed += 1;
        if s(item, "state") == Some("done") {
            f.done += 1;
        } else {
            f.open += 1;
        }
        let labels = item.get("labels").and_then(Value::as_array);
        let escalated = labels.is_some_and(|l| {
            l.iter()
                .any(|x| matches!(x.as_str(), Some("risk:high" | "risk:critical")))
        }) || s(item, "urgency") == Some("urgent");
        if escalated {
            f.escalated += 1;
            if let Some(id) = s(item, "id") {
                f.escalated_ids.push(id.to_string());
            }
        }
    }
    Ok(f)
}

fn fmt_dur(secs: i64) -> String {
    #[allow(clippy::cast_precision_loss, reason = "display only")]
    let s = secs as f64;
    if secs < 3600 {
        format!("{:.1}m", s / 60.0)
    } else {
        format!("{:.1}h", s / 3600.0)
    }
}

fn fmt_opt(secs: Option<i64>) -> String {
    secs.map_or_else(|| "-".to_string(), fmt_dur)
}

fn pct(part: usize, whole: usize) -> String {
    if whole == 0 {
        return "-".to_string();
    }
    #[allow(clippy::cast_precision_loss, reason = "display only")]
    let p = part as f64 * 100.0 / whole as f64;
    format!("{p:.0}%")
}

fn pct_secs(part: i64, whole: i64) -> String {
    if whole <= 0 {
        return "-".to_string();
    }
    #[allow(clippy::cast_precision_loss, reason = "display only")]
    let p = part as f64 * 100.0 / whole as f64;
    format!("{p:.1}%")
}

/// Render the report as plain text.
#[must_use]
#[allow(clippy::too_many_lines, reason = "a flat sequence of report sections")]
pub fn render_text(st: &Stats) -> String {
    use std::fmt::Write as _;
    let mut o = String::new();
    let _ = writeln!(o, "Security review stats (reviewer {})", st.reviewer);
    let _ = writeln!(
        o,
        "Reviews: {} ({} voted, {} not yet voted); at last vote {} approved, {} blocked",
        st.reviews, st.voted, st.unvoted, st.approved_at_last_vote, st.blocked_at_last_vote
    );
    if st.skipped_lines > 0 {
        let _ = writeln!(o, "Skipped {} unparseable event line(s)", st.skipped_lines);
    }
    let _ = writeln!(
        o,
        "Rounds per review: p50 {}, p90 {}, max {}",
        st.rounds_p50.map_or_else(|| "-".into(), |v| v.to_string()),
        st.rounds_p90.map_or_else(|| "-".into(), |v| v.to_string()),
        st.rounds_max.map_or_else(|| "-".into(), |v| v.to_string()),
    );
    let _ = writeln!(o);
    let _ = writeln!(o, "Rounds  Reviews  Share  Wall time  Share of time");
    for b in &st.buckets {
        let _ = writeln!(
            o,
            "{:<7} {:>7}  {:>5}  {:>9}  {:>13}",
            b.label,
            b.reviews,
            pct(b.reviews, st.voted),
            fmt_dur(b.wall_secs),
            pct_secs(b.wall_secs, st.total_wall_secs),
        );
    }
    let _ = writeln!(o);
    let _ = writeln!(o, "Time per step          Median      p90      n");
    for (label, sp) in [
        ("Reviewer (per round)", &st.reviewer_time),
        ("Author fix (per block)", &st.fix_time),
        ("Approval to merge", &st.approval_to_merge),
    ] {
        let _ = writeln!(
            o,
            "{label:<22} {:>6} {:>8} {:>6}",
            fmt_opt(sp.median_secs),
            fmt_opt(sp.p90_secs),
            sp.count
        );
    }
    let _ = writeln!(o);
    let _ = writeln!(o, "New reviewer threads by round (first-comment tag)");
    let _ = writeln!(o, "Round  critical  high  medium  low  untagged");
    for r in &st.severity_by_round {
        let _ = writeln!(
            o,
            "{:<6} {:>8} {:>5} {:>7} {:>4} {:>9}",
            r.rounds, r.critical, r.high, r.medium, r.low, r.untagged
        );
    }
    let b = &st.blocks;
    let _ = writeln!(o);
    let _ = writeln!(
        o,
        "Blocking votes: {} (opened high/critical {}, only medium/low {}, untagged {}, nothing new {})",
        b.total, b.opened_high, b.opened_only_medium_low, b.opened_untagged, b.opened_none
    );
    let _ = writeln!(
        o,
        "Time after medium/low-only blocks (fix + next review): {}",
        fmt_dur(b.secs_after_medium_low_blocks)
    );
    let l = &st.later_rounds;
    let _ = writeln!(
        o,
        "Rounds 2+: {} (opened one new thread {}, none {}, several {})",
        l.total, l.opened_one, l.opened_none, l.opened_several
    );
    if !st.stragglers.is_empty() {
        let _ = writeln!(o);
        let _ = writeln!(o, "Reviews with 5+ rounds (longest first)");
        for s in &st.stragglers {
            let title: String = s.title.chars().take(70).collect();
            let _ = writeln!(
                o,
                "  {:<12} {:>3} rounds {:>7}  {title}",
                s.review_id,
                s.rounds,
                fmt_dur(s.wall_secs)
            );
        }
    }
    if let Some(f) = &st.follow_ups {
        let _ = writeln!(o);
        let _ = writeln!(
            o,
            "Follow-up bones: {} filed, {} open, {} done, {} escalated{}",
            f.filed,
            f.open,
            f.done,
            f.escalated,
            if f.escalated_ids.is_empty() {
                String::new()
            } else {
                format!(" ({})", f.escalated_ids.join(", "))
            }
        );
    }
    o
}

/// Arguments for `edict review-stats`.
#[derive(Debug, clap::Args)]
pub struct ReviewStatsArgs {
    /// Project root (default: current directory)
    #[arg(long)]
    pub project_root: Option<PathBuf>,
    /// Reviewer identity whose votes count (default: <project>-security)
    #[arg(long)]
    pub reviewer: Option<String>,
    /// Only reviews created on or after this date (YYYY-MM-DD, UTC)
    #[arg(long)]
    pub since: Option<NaiveDate>,
    /// Only reviews created before this date (YYYY-MM-DD, UTC)
    #[arg(long)]
    pub until: Option<NaiveDate>,
    /// Skip the follow-up bone count (does not run `bn`)
    #[arg(long)]
    pub no_bones: bool,
    /// Output format
    #[arg(long, value_enum)]
    pub format: Option<OutputFormat>,
}

fn in_window(t: &Timeline, since: Option<NaiveDate>, until: Option<NaiveDate>) -> bool {
    let day = t.created_at.naive_utc().date();
    since.is_none_or(|s| day >= s) && until.is_none_or(|u| day < u)
}

fn read_timelines(reviews_dir: &Path, reviewer: &str) -> anyhow::Result<(Vec<Timeline>, usize)> {
    let mut timelines = Vec::new();
    let mut skipped = 0;
    let entries = std::fs::read_dir(reviews_dir)
        .with_context(|| format!("reading {}", reviews_dir.display()))?;
    for entry in entries {
        let entry = entry?;
        let log_path = entry.path().join("events.jsonl");
        if !log_path.is_file() {
            continue;
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        let log = std::fs::read_to_string(&log_path)
            .with_context(|| format!("reading {}", log_path.display()))?;
        let (timeline, n) = parse_review(&id, &log, reviewer);
        skipped += n;
        timelines.extend(timeline);
    }
    timelines.sort_by_key(|t| t.created_at);
    Ok((timelines, skipped))
}

impl ReviewStatsArgs {
    /// Run `edict review-stats`.
    ///
    /// # Errors
    ///
    /// Returns an error if the project has no Seal review logs or they cannot
    /// be read, or output fails. A failing `bn` only drops the follow-up line.
    pub fn execute(&self) -> anyhow::Result<()> {
        let root = match &self.project_root {
            Some(p) => p.clone(),
            None => std::env::current_dir().context("could not determine current directory")?,
        };
        let layout = crate::layout::Layout::detect(&root);
        let trunk = root.join(layout.trunk_path());
        let reviewer = if let Some(r) = &self.reviewer {
            r.clone()
        } else {
            let (config_path, _) = crate::config::find_config_in_project(&root)
                .context("no .edict.toml found; pass --reviewer")?;
            let config = crate::config::Config::load(&config_path)?;
            format!("{}-security", config.project.name)
        };

        let (timelines, skipped) = read_timelines(&trunk.join(".seal/reviews"), &reviewer)?;
        let selected: Vec<Timeline> = timelines
            .into_iter()
            .filter(|t| in_window(t, self.since, self.until))
            .collect();
        let mut stats = aggregate(&reviewer, &selected, skipped);

        if !self.no_bones {
            let out = std::process::Command::new("bn")
                .args(["list", "--all", "--format", "json"])
                .current_dir(&trunk)
                .output();
            match out {
                Ok(o) if o.status.success() => {
                    match follow_ups_from_bn(&String::from_utf8_lossy(&o.stdout)) {
                        Ok(f) => stats.follow_ups = Some(f),
                        Err(e) => eprintln!("warning: follow-up count skipped: {e:#}"),
                    }
                }
                Ok(o) => eprintln!(
                    "warning: follow-up count skipped: bn list exited {}",
                    o.status.code().unwrap_or(-1)
                ),
                Err(e) => eprintln!("warning: follow-up count skipped: bn: {e}"),
            }
        }

        let format = self.format.unwrap_or(OutputFormat::Text);
        match format {
            OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&stats)?),
            OutputFormat::Text | OutputFormat::Pretty => print!("{}", render_text(&stats)),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: &str = "p-security";

    fn ev(ts: &str, author: &str, event: &str, data: &Value) -> String {
        serde_json::json!({"ts": ts, "author": author, "event": event, "data": data}).to_string()
    }

    fn t(min: u32) -> String {
        format!("2026-12-01T{:02}:{:02}:00Z", 10 + min / 60, min % 60)
    }

    fn created(at: u32) -> String {
        ev(
            &t(at),
            "dev",
            "ReviewCreated",
            &serde_json::json!({"review_id": "cr-1", "title": "T"}),
        )
    }
    fn requested(at: u32) -> String {
        ev(
            &t(at),
            "dev",
            "ReviewersRequested",
            &serde_json::json!({"review_id": "cr-1", "reviewers": [R]}),
        )
    }
    fn thread(at: u32, id: &str, body: &str) -> String {
        [
            ev(&t(at), R, "ThreadCreated", &serde_json::json!({"review_id": "cr-1", "thread_id": id})),
            ev(&t(at), R, "CommentAdded", &serde_json::json!({"thread_id": id, "comment_id": format!("{id}.1"), "body": body})),
        ]
        .join("\n")
    }
    fn vote(at: u32, v: &str) -> String {
        ev(
            &t(at),
            R,
            "ReviewerVoted",
            &serde_json::json!({"review_id": "cr-1", "vote": v}),
        )
    }
    fn merged(at: u32) -> String {
        ev(
            &t(at),
            "dev",
            "ReviewMerged",
            &serde_json::json!({"review_id": "cr-1"}),
        )
    }

    #[test]
    fn severity_tags_in_both_spellings() {
        assert_eq!(severity_of("risk:high — bypass"), Severity::High);
        assert_eq!(severity_of("[severity:medium] BLOCK"), Severity::Medium);
        assert_eq!(severity_of("Risk: CRITICAL"), Severity::Critical);
        assert_eq!(severity_of("severity:info nit"), Severity::Low);
        assert_eq!(severity_of("no tag here; high risk"), Severity::Untagged);
        assert_eq!(severity_of("risk:highest"), Severity::Untagged);
    }

    /// Three rounds: block with a high thread, block with a medium thread,
    /// then LGTM; merged two minutes later.
    fn three_rounds() -> String {
        [
            created(0),
            requested(1),
            thread(5, "th-a", "risk:high — x"),
            vote(7, "block"),
            // a later comment by the reviewer must not change th-a's tag
            ev(
                &t(8),
                R,
                "CommentAdded",
                &serde_json::json!({"thread_id": "th-a", "body": "risk:low now"}),
            ),
            requested(27),
            thread(30, "th-b", "risk:medium — y"),
            vote(33, "block"),
            requested(53),
            vote(57, "lgtm"),
            merged(59),
        ]
        .join("\n")
    }

    #[test]
    fn timeline_splits_rounds_fix_times_and_thread_tags() {
        let (tl, skipped) = parse_review("cr-1", &three_rounds(), R);
        let tl = tl.unwrap();
        assert_eq!(skipped, 0);
        assert_eq!(tl.rounds.len(), 3);
        let r = &tl.rounds;
        assert_eq!((r[0].voted_at - r[0].requested_at).num_minutes(), 6);
        assert_eq!(r[0].fix_secs, Some(20 * 60));
        assert_eq!(r[0].new_threads, vec![Severity::High]);
        assert_eq!(r[1].new_threads, vec![Severity::Medium]);
        assert_eq!(r[1].fix_secs, Some(20 * 60));
        assert!(!r[2].blocked);
        assert_eq!(r[2].new_threads, Vec::<Severity>::new());
        assert_eq!(tl.wall_secs(), 56 * 60);
    }

    #[test]
    fn aggregate_counts_blocks_by_what_they_opened() {
        let (tl, _) = parse_review("cr-1", &three_rounds(), R);
        let st = aggregate(R, &[tl.unwrap()], 0);
        assert_eq!(st.voted, 1);
        assert_eq!(st.rounds_p50, Some(3));
        assert_eq!(st.buckets[2].reviews, 1); // 3-4
        assert_eq!(st.blocks.total, 2);
        assert_eq!(st.blocks.opened_high, 1);
        assert_eq!(st.blocks.opened_only_medium_low, 1);
        // fix 20m + next review 4m after the medium-only block
        assert_eq!(st.blocks.secs_after_medium_low_blocks, 24 * 60);
        assert_eq!(st.severity_by_round[0].high, 1);
        assert_eq!(st.severity_by_round[1].medium, 1);
        assert_eq!(st.approval_to_merge.median_secs, Some(120));
        assert_eq!(st.fix_time.count, 2);
        assert_eq!(st.approved_at_last_vote, 1);
        assert_eq!(
            st.later_rounds,
            LaterRounds {
                total: 2,
                opened_one: 1,
                opened_none: 1,
                opened_several: 0
            }
        );
    }

    #[test]
    fn other_voters_and_threads_do_not_count() {
        let log = [
            created(0),
            requested(1),
            ev(
                &t(2),
                "someone",
                "ThreadCreated",
                &serde_json::json!({"review_id": "cr-1", "thread_id": "th-x"}),
            ),
            ev(
                &t(3),
                "someone",
                "ReviewerVoted",
                &serde_json::json!({"review_id": "cr-1", "vote": "block"}),
            ),
            vote(4, "lgtm"),
        ]
        .join("\n");
        let tl = parse_review("cr-1", &log, R).0.unwrap();
        assert_eq!(tl.rounds.len(), 1);
        assert_eq!(tl.rounds[0].new_threads, Vec::<Severity>::new());
    }

    #[test]
    fn unvoted_reviews_are_counted_but_not_measured() {
        let log = [created(0), requested(1)].join("\n");
        let tl = parse_review("cr-1", &log, R).0.unwrap();
        let st = aggregate(R, &[tl], 0);
        assert_eq!((st.reviews, st.voted, st.unvoted), (1, 0, 1));
        assert_eq!(st.rounds_p50, None);
        assert_eq!(st.total_wall_secs, 0);
    }

    #[test]
    fn bad_lines_are_skipped_and_counted() {
        let log = [
            created(0),
            "{oops".to_string(),
            r#"{"event":"X"}"#.to_string(),
            vote(3, "lgtm"),
        ]
        .join("\n");
        let (tl, skipped) = parse_review("cr-1", &log, R);
        assert_eq!(skipped, 2);
        assert_eq!(tl.unwrap().rounds.len(), 1);
        assert!(parse_review("cr-1", &vote(1, "lgtm"), R).0.is_none());
    }

    #[test]
    fn untagged_and_empty_blocks_are_separated() {
        let log = [
            created(0),
            requested(1),
            thread(2, "th-a", "something is off"),
            vote(3, "block"),
            requested(10),
            vote(12, "block"),
        ]
        .join("\n");
        let st = aggregate(R, &[parse_review("cr-1", &log, R).0.unwrap()], 0);
        assert_eq!(st.blocks.opened_untagged, 1);
        assert_eq!(st.blocks.opened_none, 1);
        assert_eq!(st.blocks.secs_after_medium_low_blocks, 0);
        assert_eq!(st.blocked_at_last_vote, 1);
    }

    #[test]
    fn percentile_is_nearest_rank() {
        let v: Vec<i64> = (1..=10).collect();
        assert_eq!(percentile(&v, 50.0), Some(5));
        assert_eq!(percentile(&v, 90.0), Some(9));
        assert_eq!(percentile(&[7], 90.0), Some(7));
        assert_eq!(percentile(&[], 50.0), None);
    }

    #[test]
    fn follow_ups_counted_from_bn_json() {
        let json = serde_json::json!({"items": [
            {"id": "bn-1", "title": "Follow-ups from security review cr-1 (bn-9)", "state": "open", "urgency": "default", "labels": ["review"]},
            {"id": "bn-2", "title": "Follow-ups from security review cr-2 (bn-8)", "state": "done", "urgency": "default", "labels": ["review", "risk:high"]},
            {"id": "bn-3", "title": "Follow-ups from security review cr-3 (bn-7)", "state": "doing", "urgency": "urgent", "labels": []},
            {"id": "bn-4", "title": "Unrelated", "state": "open", "urgency": "urgent", "labels": ["risk:high"]}
        ]})
        .to_string();
        let f = follow_ups_from_bn(&json).unwrap();
        assert_eq!((f.filed, f.open, f.done, f.escalated), (3, 2, 1, 2));
        assert_eq!(f.escalated_ids, vec!["bn-2", "bn-3"]);
        assert!(follow_ups_from_bn("[]").is_err());
    }

    #[test]
    fn window_selects_by_creation_day() {
        let tl = parse_review("cr-1", &three_rounds(), R).0.unwrap();
        let d = |s: &str| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok();
        assert!(in_window(&tl, d("2026-12-01"), None));
        assert!(!in_window(&tl, d("2026-12-02"), None));
        assert!(in_window(&tl, None, d("2026-12-02")));
        assert!(!in_window(&tl, None, d("2026-12-01")));
    }

    #[test]
    fn text_report_renders() {
        let st = aggregate(R, &[parse_review("cr-1", &three_rounds(), R).0.unwrap()], 0);
        let text = render_text(&st);
        assert!(text.contains("Rounds per review: p50 3, p90 3, max 3"));
        assert!(text.contains("only medium/low 1"));
    }
}
