//! Sensor 2c: Codex running out of usage, read from Codex's own session logs.
//!
//! Codex appends every session to `<home>/sessions/**/rollout-*.jsonl`: a
//! record per completed model request with the account's quota windows, and the
//! error of each failed turn. The tick reads what is new there. Nothing runs
//! inside Codex, so nothing can slow it or be lost with it.
//!
//! The ledger is saved with how far each log was read and what it said, in one
//! write, so a crash neither skips nor doubles an event.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Local, NaiveDateTime, NaiveTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::ledger::{Ledger, Loop};

/// How many folders a title names.
const NAMED: usize = 3;
/// Logs untouched for this long are forgotten, and older lines are no news.
const HORIZON_HOURS: i64 = 24;
/// Codex reports one window's reset time a second or so apart.
const SAME_WINDOW_SEC: i64 = 5;
/// A turn copied from an imported or forked session has a new line time, but its
/// old time in the payload.
const COPIED_SEC: i64 = 60;

/// What the ledger keeps about Codex usage.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Usage {
    /// Lines before this are ignored; set on the first tick.
    #[serde(default)]
    since: Option<DateTime<Utc>>,
    #[serde(default)]
    logs: BTreeMap<String, Cursor>,
    #[serde(default)]
    quotas: Vec<Quota>,
}

/// How far a log was read, and what the lines after that depend on.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct Cursor {
    offset: u64,
    /// A hash of the account that created the session; `None` when the log
    /// names none or uses another provider, and then it is not read further.
    account: Option<String>,
    cwd: String,
    model: String,
    turns: u32,
    /// `None` before the first turn and in a copied one.
    turn_started: Option<DateTime<Utc>>,
    /// A completed request (time, model) whose quota reading comes next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    completed: Option<(DateTime<Utc>, String)>,
    /// The session's latest quota reading.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    windows: Vec<Window>,
}

/// One account's usage limit.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct Quota {
    account: String,
    /// The latest reading of its windows: 5 hours and a week.
    #[serde(default)]
    windows: Vec<Window>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_refusal: Option<DateTime<Utc>>,
    /// Refusals up to here are older than the proof that Codex works.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    usable_at: Option<DateTime<Utc>>,
    /// Kept beside the loops, not in one: the main agent may close the loop
    /// once the user knows, and that must not re-arm the alert.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    outage: Option<Outage>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
struct Window {
    minutes: i64,
    resets_at: i64,
    used_percent: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Outage {
    since: DateTime<Utc>,
    /// The model refused last.
    model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resets_at: Option<DateTime<Utc>>,
    /// Folders whose Codex requests were refused.
    #[serde(default)]
    paused: Vec<String>,
}

/// One finished request, as its log tells it.
#[derive(Debug)]
struct Event {
    at: DateTime<Utc>,
    account: String,
    /// The creating account is surely the one in use: the session's first
    /// turn. A later turn may follow a resume under another login.
    account_in_use: bool,
    turn_started: DateTime<Utc>,
    model: String,
    cwd: String,
    /// A completed request's own quota reading; for a refused one, which has
    /// none, the session's last.
    windows: Vec<Window>,
    result: Outcome,
}

#[derive(Debug)]
enum Outcome {
    /// Refused by the usage limit, with Codex's error text.
    Refused(String),
    Completed,
}

/// What one tick read.
#[derive(Default)]
pub struct Intake {
    since: Option<DateTime<Utc>>,
    logs: BTreeMap<String, Cursor>,
    events: Vec<Event>,
    pub report: Vec<String>,
}

/// Read what the configured Codex homes logged since the last tick. Changes
/// nothing.
pub fn read(config: &Config, usage: &Usage, now: DateTime<Utc>) -> Intake {
    let mut intake = Intake::default();
    if config.codex_homes.is_empty() {
        return intake;
    }
    let since = usage
        .since
        .map_or(now, |s| s.max(now - Duration::hours(HORIZON_HOURS)));
    intake.since = Some(since);
    for home in &config.codex_homes {
        let sessions = home.join("sessions");
        if !sessions.is_dir() {
            intake
                .report
                .push(format!("codex: no folder {}", sessions.display()));
        }
        for path in logs_under(&sessions) {
            // From the file itself: on Windows a folder lists an open file
            // with its old size and time.
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if meta
                .modified()
                .map_or(true, |m| DateTime::<Utc>::from(m) < since)
            {
                continue;
            }
            let key = path.to_string_lossy().into_owned();
            let mut cursor = usage.logs.get(&key).cloned().unwrap_or_default();
            if meta.len() < cursor.offset {
                cursor = Cursor::default(); // Rewritten: start over.
            }
            if meta.len() > cursor.offset {
                if let Err(e) = follow(&path, &mut cursor, since, &mut intake.events) {
                    intake
                        .report
                        .push(format!("codex: {}: {e}", path.display()));
                }
            }
            intake.logs.insert(key, cursor);
        }
    }
    intake.events.sort_by_key(|e| e.at);
    intake
}

fn logs_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                folders.push(path);
            } else if path.extension().is_some_and(|e| e == "jsonl") {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

/// Read whole new lines from `cursor` on; a line still being written waits.
fn follow(
    path: &Path,
    cursor: &mut Cursor,
    since: DateTime<Utc>,
    events: &mut Vec<Event>,
) -> std::io::Result<()> {
    let mut log = BufReader::new(File::open(path)?);
    log.seek(SeekFrom::Start(cursor.offset))?;
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = log.read_until(b'\n', &mut line)?;
        if line.last() != Some(&b'\n') {
            return Ok(());
        }
        if cursor.offset == 0 || cursor.account.is_some() {
            if let Some(event) = step(cursor, &line).filter(|e| e.at >= since) {
                events.push(event);
            }
        }
        cursor.offset += n as u64;
    }
}

/// Take one line into the cursor; an event when it finishes a request.
fn step(cursor: &mut Cursor, line: &[u8]) -> Option<Event> {
    // Most lines are conversation: skip them unparsed.
    const KINDS: [&str; 6] = [
        "session_meta",
        "turn_context",
        "task_started",
        "token_usage_record",
        "token_count",
        "task_complete",
    ];
    let text = std::str::from_utf8(line).ok()?;
    if !KINDS.iter().any(|k| text.contains(k)) {
        return None;
    }
    let v: Value = serde_json::from_str(text).ok()?;
    let line_at = DateTime::parse_from_rfc3339(v["timestamp"].as_str()?)
        .ok()?
        .with_timezone(&Utc);
    let p = &v["payload"];
    let mut at = line_at;
    // The payload's own clock, in whole seconds, bounds the line's.
    let on_time = |key: &str| {
        let own = Utc.timestamp_opt(p[key].as_i64()?, 0).single()?;
        ((line_at - own).num_seconds().abs() <= COPIED_SEC)
            .then(|| line_at.min(own + Duration::seconds(1)))
    };
    let kind = match v["type"].as_str()? {
        "event_msg" => p["type"].as_str()?,
        kind => kind,
    };
    let result = match kind {
        "session_meta" if cursor.offset == 0 => {
            // Another provider can refuse with the same words over its own quota.
            if p["model_provider"] == "openai" {
                cursor.account = p["creator_account_id"].as_str().map(hash);
            }
            cursor.cwd = p["cwd"].as_str().unwrap_or("").into();
            return None;
        }
        "turn_context" => {
            cursor.model = p["model"].as_str().unwrap_or("").into();
            cursor.cwd = p["cwd"].as_str().unwrap_or(&cursor.cwd).into();
            return None;
        }
        "task_started" => {
            cursor.turns += 1;
            cursor.turn_started = on_time("started_at");
            cursor.completed = None;
            return None;
        }
        "token_usage_record" => {
            let model = p["model"].as_str().unwrap_or(&cursor.model).into();
            cursor.completed = Some((at, model));
            return None;
        }
        "token_count" => {
            let reading = windows(&p["rate_limits"]);
            // One reading per completed request; any other repeats an old one.
            let request = cursor.completed.take()?;
            cursor.windows = reading?;
            (at, cursor.model) = request;
            Outcome::Completed
        }
        "task_complete" => {
            let message = p["error"]["message"].as_str().unwrap_or("");
            if p["error"]["codex_error_info"] != "usage_limit_exceeded" || !is_usage_limit(message)
            {
                return None;
            }
            at = on_time("completed_at")?;
            Outcome::Refused(message.into())
        }
        _ => return None,
    };
    Some(Event {
        at,
        account: cursor.account.clone()?,
        account_in_use: cursor.turns == 1,
        turn_started: cursor.turn_started?,
        model: cursor.model.clone(),
        cwd: cursor.cwd.clone(),
        windows: cursor.windows.clone(),
        result,
    })
}

/// The ledger has no use for the account id itself.
fn hash(id: &str) -> String {
    let hash = Sha256::digest(id.as_bytes());
    hash.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// The windows of the account's own limit. Single models have other ids.
fn windows(limits: &Value) -> Option<Vec<Window>> {
    if limits["limit_id"] != "codex" {
        return None;
    }
    let all: Vec<Window> = ["primary", "secondary"]
        .iter()
        .filter_map(|w| {
            let w = &limits[w];
            Some(Window {
                minutes: w["window_minutes"].as_i64()?,
                resets_at: w["resets_at"].as_i64()?,
                used_percent: w["used_percent"].as_f64()?,
            })
        })
        .collect();
    (!all.is_empty()).then_some(all)
}

/// Codex's `UsageLimitReachedError` text for the account's own limit. The
/// hook gets no error code, only this text. "... usage limit for <model>" is
/// one model's limit: Codex itself still works.
fn is_usage_limit(error: &str) -> bool {
    error
        .replace('\u{2019}', "'")
        .starts_with("You've hit your usage limit.")
}

/// The reset time in the error: "try again at 10:04 PM." (today) or "try
/// again at Dec 26th, 2026 1:05 AM.", in local time, cut to the minute.
fn reset_time(error: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let text = error.to_lowercase();
    let text = text.split_once("try again at ")?.1.trim_end_matches('.');
    let local = match NaiveTime::parse_from_str(text, "%I:%M %p") {
        Ok(time) => now.with_timezone(&Local).date_naive().and_time(time),
        Err(_) => {
            let (day, rest) = text.split_once(',')?;
            let day = day.trim_end_matches(|c: char| c.is_ascii_alphabetic());
            NaiveDateTime::parse_from_str(&format!("{day},{rest}"), "%b %d, %Y %I:%M %p").ok()?
        }
    };
    Some(
        Local
            .from_local_datetime(&local)
            .earliest()?
            .with_timezone(&Utc),
    )
}

/// Whether the error's reset time, cut to the minute, is this window's.
fn resets_with(window: &Window, reset: DateTime<Utc>) -> bool {
    (-SAME_WINDOW_SEC..60 + SAME_WINDOW_SEC).contains(&(window.resets_at - reset.timestamp()))
}

/// The error does not name the limit: find the window with its reset time.
/// Without one, a reset over 5 hours away cannot be the 5-hour limit.
fn limit_name(
    windows: &[Window],
    reset: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> &'static str {
    let Some(reset) = reset else {
        return "usage limit";
    };
    let window = windows.iter().find(|w| resets_with(w, reset));
    match window.map(|w| w.minutes) {
        Some(300) => "5-hour limit",
        Some(10080) => "weekly limit",
        Some(_) => "usage limit",
        None if reset - now <= Duration::hours(5) => "probably the 5-hour limit",
        None if reset - now <= Duration::days(7) => "weekly limit",
        None => "usage limit",
    }
}

/// Fold what was read into the ledger.
pub fn apply(ledger: &mut Ledger, config: &Config, intake: &Intake, now: DateTime<Utc>) {
    if intake.since.is_none() {
        return;
    }
    ledger.codex_usage.since = intake.since;
    ledger.codex_usage.logs = intake.logs.clone();
    for e in &intake.events {
        match &e.result {
            Outcome::Refused(error) => refused(ledger, config, e, error, now),
            Outcome::Completed => completed(ledger, config, e, now),
        }
    }
}

/// The quota with a window of this reading: same length, same reset time.
fn quota_sharing(quotas: &[Quota], windows: &[Window]) -> Option<usize> {
    quotas.iter().position(|q| {
        q.windows.iter().any(|a| {
            windows.iter().any(|b| {
                a.minutes == b.minutes && (a.resets_at - b.resets_at).abs() <= SAME_WINDOW_SEC
            })
        })
    })
}

/// The quota a completed request drew on, by its own reading, else the
/// account's when that is surely in use. `None` leaves everything as it is.
fn quota_read(quotas: &mut Vec<Quota>, e: &Event) -> Option<usize> {
    quota_sharing(quotas, &e.windows)
        .or_else(|| e.account_in_use.then(|| quota_named(quotas, &e.account)))
}

/// The quota a refusal is about, by its reset time. Without a match the
/// session's account has to do: a refusal is always told.
fn quota_refused(quotas: &mut Vec<Quota>, e: &Event, reset: Option<DateTime<Utc>>) -> usize {
    if e.account_in_use {
        return quota_named(quotas, &e.account);
    }
    let known = |q: &Quota| {
        reset.is_some_and(|r| {
            q.windows.iter().any(|w| resets_with(w, r))
                || q.outage.as_ref().is_some_and(|o| o.resets_at == reset)
        })
    };
    let known = quotas.iter().position(known);
    known.unwrap_or_else(|| quota_named(quotas, &e.account))
}

fn quota_named(quotas: &mut Vec<Quota>, account: &str) -> usize {
    let at = quotas.iter().position(|q| q.account == account);
    at.unwrap_or_else(|| {
        quotas.push(Quota {
            account: account.into(),
            ..Quota::default()
        });
        quotas.len() - 1
    })
}

fn refused(ledger: &mut Ledger, config: &Config, e: &Event, error: &str, now: DateTime<Utc>) {
    let reset = reset_time(error, e.at);
    let at = quota_refused(&mut ledger.codex_usage.quotas, e, reset);
    let quota = &mut ledger.codex_usage.quotas[at];
    let known = quota.last_refusal.max(quota.usable_at);
    if known.is_some_and(|k| e.at <= k) {
        return;
    }
    quota.last_refusal = Some(e.at);
    // The refused session's last reading is of this quota if it has the reset.
    if reset.is_some_and(|r| e.windows.iter().any(|w| resets_with(w, r))) {
        quota.windows = e.windows.clone();
    }
    // The refused window has since reset, and a later one is used up: Codex
    // worked in between, on another machine or unseen.
    let another = |o: &Outage| {
        o.resets_at
            .is_some_and(|old| e.at > old && reset.is_some_and(|new| new > old))
    };
    let first = quota.outage.take_if(|o| another(o)).is_some() || quota.outage.is_none();
    let outage = quota.outage.get_or_insert_with(|| Outage {
        since: e.at,
        model: String::new(),
        resets_at: None,
        paused: Vec::new(),
    });
    outage.model = e.model.clone();
    outage.resets_at = reset;
    let folder = e.cwd.trim_end_matches(['/', '\\']);
    let folder = folder.rsplit(['/', '\\']).next().unwrap_or("");
    if !folder.is_empty() && !outage.paused.iter().any(|p| p == folder) {
        outage.paused.push(folder.into());
    }
    let title = title(outage, limit_name(&quota.windows, reset, e.at), now);
    let (out, back) = keys(at);
    if first {
        retire(ledger, &out, "that limit has reset", "; since reset", now);
        retire(ledger, &back, "Codex is out of usage again", "", now);
        open_urgent(ledger, config, &out, title, now);
    } else if let Some(l) = ledger.by_key(&out) {
        l.title = title;
        l.last_activity = now;
    }
}

/// A completed request ends its quota's outage in two cases only:
/// - its turn began after the last refusal, on the refused model; or
/// - its own reading shows new windows with room, all past the refused reset.
///
/// A request already running at the refusal is in neither.
fn completed(ledger: &mut Ledger, config: &Config, e: &Event, now: DateTime<Utc>) {
    let Some(at) = quota_read(&mut ledger.codex_usage.quotas, e) else {
        return;
    };
    let quota = &mut ledger.codex_usage.quotas[at];
    quota.windows = e.windows.clone();
    let refusal = quota.last_refusal;
    let began_after = refusal.is_some_and(|r| e.turn_started > r);
    let ended_after = refusal.is_some_and(|r| e.at > r);
    let new_windows = |o: &Outage| {
        o.resets_at.is_some_and(|r| {
            e.windows.iter().all(|w| {
                w.used_percent < 100.0 && w.resets_at > r.timestamp() + 60 + SAME_WINDOW_SEC
            })
        })
    };
    let Some(outage) = quota
        .outage
        .take_if(|o| (began_after && e.model == o.model) || (ended_after && new_windows(o)))
    else {
        return;
    };
    quota.usable_at = Some(if began_after { e.turn_started } else { e.at });
    let (out, back) = keys(at);
    let over = format!("; over by {}", clock(e.at, now));
    retire(ledger, &out, "a Codex request worked again", &over, now);
    let title = format!(
        "Codex is usable again (was out of usage since {})",
        clock(outage.since, now)
    );
    open_urgent(ledger, config, &back, title, now);
}

fn keys(quota: usize) -> (String, String) {
    (format!("codex:out:{quota}"), format!("codex:back:{quota}"))
}

/// The state a loop reported has passed. Close it if the main agent has been
/// told; if not, it stays open until it is, under a title that says so.
fn retire(ledger: &mut Ledger, key: &str, evidence: &str, ended: &str, now: DateTime<Utc>) {
    let Some(l) = ledger.by_key(key) else { return };
    if l.told_main() {
        l.close(evidence, now);
    } else {
        l.key = None;
        l.title += ended;
    }
}

/// Local clock time, with the date when it is not today.
fn clock(at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let (at, now) = (at.with_timezone(&Local), now.with_timezone(&Local));
    let format = if at.date_naive() == now.date_naive() {
        "%H:%M"
    } else {
        "%a %d %b %H:%M"
    };
    at.format(format).to_string()
}

fn title(outage: &Outage, limit: &str, now: DateTime<Utc>) -> String {
    let reset = match outage.resets_at {
        Some(r) => format!("resets {}", clock(r, now)),
        None => "no reset time given".into(),
    };
    let mut text = format!("Codex is out of usage: {limit}, {reset}");
    if !outage.paused.is_empty() {
        let shown = &outage.paused[..outage.paused.len().min(NAMED)];
        text += &format!("; paused: {}", shown.join(", "));
        if outage.paused.len() > NAMED {
            text += &format!(" and {} more", outage.paused.len() - NAMED);
        }
    }
    text
}

fn open_urgent(ledger: &mut Ledger, config: &Config, key: &str, title: String, now: DateTime<Utc>) {
    let mut l = Loop::new(ledger.new_id(), "waiting-on", &title, &config.user, now);
    l.origin = "sensor".into();
    l.source = "codex".into();
    l.key = Some(key.into());
    l.urgent = true;
    ledger.loops.push(l);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine;
    use crate::ledger::tests::{t, temp_root};
    use crate::ledger::Store;
    use crate::tools;
    use serde_json::json;
    use std::io::Write;

    const NO_RESET: &str = "You\u{2019}ve hit your usage limit. Try again later.";
    const OUT: &str = "Codex is out of usage";
    const BACK: &str = "Codex is usable again";
    const WEEK: i64 = 3 * 24 * 60;

    /// Codex's own wording for a reset at `reset`.
    fn limit_error(reset: DateTime<Utc>, now: DateTime<Utc>) -> String {
        let (r, n) = (reset.with_timezone(&Local), now.with_timezone(&Local));
        let at = if r.date_naive() == n.date_naive() {
            r.format("%-I:%M %p").to_string()
        } else {
            r.format("%b %-dth, %Y %-I:%M %p").to_string()
        };
        format!("You\u{2019}ve hit your usage limit. Upgrade to Pro (https://example.com), visit https://example.com to purchase more credits or try again at {at}.")
    }

    /// Minutes after a fixed start.
    fn min(n: i64) -> DateTime<Utc> {
        t("2026-12-21T02:00:00Z") + Duration::minutes(n)
    }

    fn sec(n: i64) -> DateTime<Utc> {
        min(0) + Duration::seconds(n)
    }

    /// A Codex home with session logs, and an attention root that reads it.
    struct Sim {
        store: Store,
        config: Config,
        logs: std::cell::Cell<u32>,
    }

    /// One session log, written the way Codex writes it.
    struct Log(PathBuf);

    impl Log {
        fn line(&self, at: DateTime<Utc>, kind: &str, payload: Value) {
            let mut log = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.0)
                .unwrap();
            let line = json!({ "timestamp": at.to_rfc3339(), "type": kind, "payload": payload });
            writeln!(log, "{line}").unwrap();
        }

        fn turn(&self, at: DateTime<Utc>, model: &str) {
            let started =
                json!({ "type": "task_started", "turn_id": "t", "started_at": at.timestamp() });
            self.line(at, "event_msg", started);
            self.line(
                at,
                "turn_context",
                json!({ "model": model, "cwd": "/w/alpha" }),
            );
        }

        fn reading(&self, at: DateTime<Utc>, id: &str, five: (i64, f64), week: (i64, f64)) {
            let window = |minutes: i64, (reset, used): (i64, f64)| {
                json!({ "window_minutes": minutes, "used_percent": used,
                    "resets_at": min(reset).timestamp() + 44 })
            };
            self.line(
                at,
                "event_msg",
                json!({ "type": "token_count", "rate_limits": { "limit_id": id,
                    "primary": window(300, five), "secondary": window(10080, week) } }),
            );
        }

        /// A completed request and its reading; resets are in minutes.
        fn done(&self, at: DateTime<Utc>, model: &str, five: (i64, f64), week: (i64, f64)) {
            let record = json!({ "response_id": "r", "turn_id": "t", "model": model });
            self.line(at, "token_usage_record", record);
            self.reading(at, "codex", five, week);
        }

        fn failed(&self, at: DateTime<Utc>, info: &str, message: &str) {
            // Codex repeats a reading without windows before the failed turn ends.
            let none = json!({ "type": "token_count", "rate_limits": {
                "limit_id": "premium", "primary": null, "secondary": null } });
            self.line(at, "event_msg", none);
            self.line(
                at,
                "event_msg",
                json!({ "type": "task_complete", "turn_id": "t", "completed_at": at.timestamp(),
                    "error": { "message": message, "codex_error_info": info } }),
            );
        }

        fn refused(&self, at: DateTime<Utc>, reset: i64) {
            self.failed(at, "usage_limit_exceeded", &limit_error(min(reset), at));
        }
    }

    impl Sim {
        fn new() -> Sim {
            let root = temp_root("codex");
            let home = root.join("codex-home");
            fs::create_dir_all(home.join("sessions")).unwrap();
            let sim = Sim {
                store: Store::new(root),
                config: Config {
                    user: "pat".into(),
                    main_agent: "main".into(),
                    codex_homes: vec![home],
                    ..Config::default()
                },
                logs: 0.into(),
            };
            sim.tick(min(-60));
            sim
        }

        fn session(&self, account: Option<&str>, provider: &str) -> Log {
            self.logs.set(self.logs.get() + 1);
            let dir = self.config.codex_homes[0].join("sessions/2026/12/21");
            fs::create_dir_all(&dir).unwrap();
            let log = Log(dir.join(format!("rollout-{}.jsonl", self.logs.get())));
            let meta = json!({ "model_provider": provider, "creator_account_id": account, "cwd": "/w/alpha" });
            log.line(min(-60), "session_meta", meta);
            log
        }

        /// A fresh `codex exec` that is refused.
        fn exec_refused(&self, at: DateTime<Utc>, reset: i64) {
            let log = self.session(Some("acct-1"), "openai");
            log.turn(at - Duration::seconds(2), "m1");
            log.refused(at, reset);
        }

        /// A fresh `codex exec` that works.
        fn exec_done(&self, start: DateTime<Utc>, end: DateTime<Utc>, five: (i64, f64)) {
            let log = self.session(Some("acct-1"), "openai");
            log.turn(start, "m1");
            log.done(end, "m1", five, (WEEK, 50.0));
        }

        fn tick_with(&self, now: DateTime<Utc>, result: Result<(), String>) -> Vec<String> {
            let mut sent = Vec::new();
            let mut send = |to: &str, _: Option<&str>, text: &str| {
                assert_eq!(to, "main");
                sent.push(text.to_string());
                result.clone()
            };
            let mut orca = |_: &[&str]| Err("no orca".to_string());
            engine::tick(&self.store, &self.config, &mut orca, &mut send, now, false).unwrap();
            sent
        }

        fn tick(&self, now: DateTime<Utc>) -> Vec<String> {
            self.tick_with(now, Ok(()))
        }

        fn outages(&self) -> usize {
            let usage = self.store.read().unwrap().codex_usage;
            usage.quotas.iter().filter(|q| q.outage.is_some()).count()
        }

        fn loops(&self) -> usize {
            self.store.read().unwrap().loops.len()
        }

        fn report(&self) -> String {
            let args = json!({});
            tools::call(
                &self.store,
                &self.config,
                "new_since_last_report",
                &args,
                min(999),
            )
            .unwrap()
        }
    }

    #[test]
    fn one_alert_per_outage_and_one_recovery_line() {
        let s = Sim::new();
        // One session runs into the limit; its own reading names it.
        let log = s.session(Some("acct-1"), "openai");
        log.turn(min(-10), "m1");
        log.done(min(-1), "m1", (120, 100.0), (WEEK, 50.0));
        log.refused(min(0), 120);
        let sent = s.tick(min(0));
        assert_eq!(sent.len(), 1);
        assert!(sent[0].starts_with("Attention URGENT: 1 item(s)"));
        let line = format!(
            "{OUT}: 5-hour limit, resets {}; paused: alpha",
            clock(min(120), min(0))
        );
        assert!(sent[0].contains(&line), "{}", sent[0]);
        // The main agent tells the user and closes the item; still one outage.
        let id = s.store.read().unwrap().loops[0].id.clone();
        let args = json!({ "id": id, "evidence": "told the user" });
        tools::call(&s.store, &s.config, "close_loop", &args, min(1)).unwrap();
        for n in 2..10 {
            s.exec_refused(min(n), 120);
            assert!(s.tick(min(n)).is_empty());
        }
        s.exec_done(min(121), min(122), (421, 1.0));
        s.exec_done(min(122), min(123), (421, 1.0));
        let sent = s.tick(min(123));
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("1 item(s)") && sent[0].contains(BACK));
        assert!(s.tick(min(200)).is_empty());
        s.exec_refused(min(300), 421);
        assert_eq!(s.tick(min(300)).len(), 1, "a new outage");
        assert_eq!(s.loops(), 3);
    }

    #[test]
    fn other_errors_are_no_outage() {
        let s = Sim::new();
        for (info, message) in [
            ("server_overloaded", "Selected model is at capacity. Please try a different model."),
            ("other", "You\u{2019}ve hit your usage limit. Try again later."),
            ("usage_limit_exceeded", "Quota exceeded. Check your plan and billing details."),
            ("usage_limit_exceeded", "You\u{2019}ve hit your usage limit for Some-Model. Switch to another model now, or try again later."),
            ("response_too_many_failed_attempts", "exceeded retry limit, last status: 429 Too Many Requests"),
        ] {
            let log = s.session(Some("acct-1"), "openai");
            log.turn(sec(0), "m1");
            log.failed(sec(1), info, message);
        }
        // Another provider's quota, and words in a conversation.
        let log = s.session(None, "gateway");
        log.turn(sec(0), "m1");
        log.refused(sec(1), 120);
        let log = s.session(Some("acct-1"), "openai");
        log.turn(sec(0), "m1");
        let said = format!("task_complete usage_limit_exceeded {NO_RESET}");
        log.line(
            sec(1),
            "response_item",
            json!({ "type": "message", "text": said }),
        );
        assert!(s.tick(sec(2)).is_empty());
        assert_eq!((s.outages(), s.loops()), (0, 0));
    }

    #[test]
    fn a_success_right_after_the_refusal_ends_the_outage() {
        let s = Sim::new();
        s.exec_refused(sec(0), 120);
        assert_eq!(s.tick(sec(0)).len(), 1);
        // One second later, in the same quota windows (credits were bought).
        s.exec_done(sec(1), sec(3), (120, 100.0));
        assert!(s.tick(sec(3))[0].contains(BACK));
        assert_eq!(s.outages(), 0);
    }

    #[test]
    fn a_request_running_at_the_refusal_never_ends_the_outage() {
        let s = Sim::new();
        let running = s.session(Some("acct-1"), "openai");
        running.turn(min(-5), "m1");
        s.exec_refused(min(0), 120);
        s.tick(min(0));
        // Same windows, even with room, and even after the reset time.
        running.done(min(1), "m1", (120, 99.0), (WEEK, 50.0));
        running.done(min(122), "m1", (120, 99.0), (WEEK, 50.0));
        assert!(s.tick(min(122)).is_empty());
        assert_eq!(s.outages(), 1);
        // The same turn's next request reads new windows: that is proof.
        running.done(min(123), "m1", (421, 1.0), (WEEK, 50.0));
        assert!(s.tick(min(123))[0].contains(BACK));
    }

    #[test]
    fn a_reading_counts_only_for_the_request_it_belongs_to() {
        let s = Sim::new();
        let running = s.session(Some("acct-1"), "openai");
        running.turn(min(-5), "m2");
        s.exec_refused(min(0), 120);
        running.done(min(1), "m2", (120, 99.0), (WEEK, 50.0));
        // A later reading without a completed request proves nothing.
        running.reading(min(130), "codex", (421, 1.0), (WEEK, 50.0));
        s.tick(min(130));
        assert_eq!(s.outages(), 1);
        // Nor does another allowance's reading, or one with a window used up.
        let other = s.session(Some("acct-1"), "openai");
        other.turn(min(131), "m1");
        other.line(min(132), "token_usage_record", json!({ "model": "m1" }));
        other.reading(min(132), "reserve", (421, 1.0), (WEEK, 1.0));
        running.done(min(133), "m2", (421, 100.0), (WEEK, 50.0));
        s.tick(min(133));
        assert_eq!(s.outages(), 1);
        running.done(min(134), "m2", (421, 1.0), (WEEK, 50.0));
        s.tick(min(134));
        assert_eq!(s.outages(), 0);
    }

    #[test]
    fn a_weekly_outage_outlasts_new_five_hour_windows() {
        let s = Sim::new();
        let running = s.session(Some("acct-1"), "openai");
        running.turn(min(-5), "m2");
        running.done(min(-1), "m2", (120, 5.0), (WEEK, 100.0));
        s.exec_refused(min(0), WEEK);
        assert!(s.tick(min(0))[0].contains("weekly limit"));
        running.done(min(130), "m2", (421, 1.0), (WEEK, 99.0));
        s.tick(min(130));
        assert_eq!(s.outages(), 1);
    }

    #[test]
    fn accounts_are_kept_apart_and_an_unproven_one_changes_nothing() {
        let s = Sim::new();
        s.exec_done(min(-9), min(-8), (120, 90.0));
        s.exec_refused(min(0), 120);
        assert_eq!(s.tick(min(0)).len(), 1);
        // Another account works: first turn, other windows.
        let other = s.session(Some("acct-2"), "openai");
        other.turn(min(1), "m1");
        other.done(min(2), "m1", (200, 1.0), (WEEK + 500, 1.0));
        // A session of the refused account, resumed under a third login.
        let resumed = s.session(Some("acct-1"), "openai");
        resumed.turn(min(-30), "m1");
        resumed.turn(min(1), "m1");
        resumed.done(min(2), "m1", (222, 1.0), (WEEK + 900, 1.0));
        // No account, and windows nobody knows.
        let unknown = s.session(None, "openai");
        unknown.turn(min(1), "m1");
        unknown.done(min(2), "m1", (233, 1.0), (WEEK + 700, 1.0));
        assert!(s.tick(min(2)).is_empty());
        assert_eq!(s.outages(), 1);
        // The other account runs out too: its own outage, its own alert.
        other.turn(min(3), "m1");
        other.refused(min(4), 200);
        assert_eq!(s.tick(min(4)).len(), 1);
        assert_eq!(s.outages(), 2);
        // A resumed session that reads the refused account's windows is proof,
        // and one refused with its reset time joins its outage.
        resumed.turn(min(5), "m1");
        resumed.refused(min(6), 120);
        assert!(s.tick(min(6)).is_empty());
        resumed.turn(min(7), "m1");
        resumed.done(min(8), "m1", (120, 100.0), (WEEK, 60.0));
        assert!(s.tick(min(8))[0].contains(BACK));
        assert_eq!(s.outages(), 1);
    }

    #[test]
    fn one_long_session_alone_sees_its_outage_end() {
        let s = Sim::new();
        let log = s.session(Some("acct-1"), "openai");
        log.turn(min(-30), "m1");
        log.turn(min(-20), "m1");
        log.done(min(-1), "m1", (120, 100.0), (WEEK, 50.0));
        log.refused(min(0), 120);
        assert_eq!(s.tick(min(0)).len(), 1);
        log.turn(min(121), "m1");
        log.done(min(122), "m1", (421, 1.0), (WEEK, 50.0));
        assert!(s.tick(min(122))[0].contains(BACK));
    }

    #[test]
    fn a_limit_that_reset_unseen_and_ran_out_again_is_told_again() {
        let s = Sim::new();
        s.exec_refused(min(0), 120);
        assert_eq!(s.tick(min(0)).len(), 1);
        s.exec_refused(min(119), 120);
        assert!(s.tick(min(119)).is_empty());
        // Used up elsewhere: refused after the reset, until a later one.
        s.exec_refused(min(400), 430);
        let sent = s.tick(min(400));
        assert!(sent[0].contains("1 item(s)") && sent[0].contains(OUT));
        assert_eq!(s.outages(), 1);
    }

    #[test]
    fn a_line_half_written_or_a_crash_loses_and_doubles_nothing() {
        let s = Sim::new();
        let log = s.session(Some("acct-1"), "openai");
        log.turn(sec(0), "m1");
        log.refused(sec(1), 120);
        let whole = fs::read(&log.0).unwrap();
        fs::write(&log.0, &whole[..whole.len() - 30]).unwrap();
        assert!(s.tick(sec(2)).is_empty());
        fs::write(&log.0, &whole).unwrap();
        assert_eq!(s.tick(sec(3)).len(), 1);
        assert!(s.tick(sec(4)).is_empty());
        // Two ticks that read the same lines: the second changes nothing.
        s.exec_done(sec(5), sec(6), (120, 100.0));
        s.exec_refused(sec(9), 120);
        let usage = s.store.read().unwrap().codex_usage;
        let intake = read(&s.config, &usage, sec(10));
        assert_eq!(intake.events.len(), 2);
        for _ in 0..2 {
            s.store
                .with(|l| apply(l, &s.config, &intake, sec(10)))
                .unwrap();
        }
        assert_eq!((s.outages(), s.loops()), (1, 3));
        // A log rewritten from the start is read again, and is old news.
        fs::write(&log.0, &whole[..whole.len() - 30]).unwrap();
        s.tick(sec(11));
        fs::write(&log.0, &whole).unwrap();
        s.tick(sec(12));
        assert_eq!(s.loops(), 3);
    }

    #[test]
    fn a_held_ledger_and_a_stopped_server_lose_nothing() {
        // Codex only appends to its own log; nothing of ours runs then.
        let s = Sim::new();
        s.exec_refused(sec(0), 120);
        s.exec_done(sec(10), sec(20), (120, 100.0));
        s.exec_refused(sec(30), 120);
        assert_eq!(s.loops(), 0);
        let sent = s.tick(min(600));
        assert_eq!(sent[0].matches(OUT).count(), 2);
        assert_eq!(sent[0].matches(BACK).count(), 1);
    }

    #[test]
    fn history_and_copied_turns_are_old_news() {
        let s = Sim::new();
        // Before the first tick, and long untouched.
        s.exec_refused(min(-90), 120);
        assert!(s.tick(min(0)).is_empty());
        // Copied into a new log: new line times over old payload times.
        let log = s.session(Some("acct-1"), "openai");
        let old = min(-900).timestamp();
        let started = json!({ "type": "task_started", "started_at": old });
        log.line(min(1), "event_msg", started);
        let error = json!({ "message": NO_RESET, "codex_error_info": "usage_limit_exceeded" });
        let done = json!({ "type": "task_complete", "completed_at": old, "error": error });
        log.line(min(1), "event_msg", done);
        assert!(s.tick(min(1)).is_empty());
        assert_eq!(s.outages(), 0);
        // Cursors of untouched logs are dropped once past the horizon.
        assert!(!s.store.read().unwrap().codex_usage.logs.is_empty());
        s.tick(Utc::now() + Duration::hours(HORIZON_HOURS + 1));
        assert!(s.store.read().unwrap().codex_usage.logs.is_empty());
    }

    #[test]
    fn every_change_between_ticks_is_told() {
        let s = Sim::new();
        s.exec_refused(min(0), 120);
        s.exec_done(min(1), min(2), (120, 100.0));
        s.exec_refused(min(4), 120);
        // The first send fails: all three stay for the report and the retry.
        let lost = s.tick_with(min(5), Err("down".into()));
        for told in [&lost[0], &s.report(), &s.tick(min(6))[0]] {
            assert_eq!(told.matches(OUT).count(), 2, "{told}");
            assert_eq!(told.matches(BACK).count(), 1, "{told}");
            assert!(told.contains("; over by"));
        }
        assert!(s.tick(min(7)).is_empty());
    }

    #[test]
    fn an_outage_whose_alert_failed_is_still_told_after_recovery() {
        let s = Sim::new();
        s.exec_refused(min(0), 120);
        s.tick_with(min(0), Err("timed out".into()));
        s.exec_done(min(1), min(2), (120, 100.0));
        let sent = s.tick(min(2));
        assert!(sent[0].contains("2 item(s)"), "{}", sent[0]);
        assert!(sent[0].contains(OUT) && sent[0].contains(BACK));
        // The failed send may have arrived, so the retry says so, once.
        let again = "Sent before without confirmation: skip it if you already handled att-1";
        assert!(sent[0].contains(again));
        assert_eq!(sent[0].matches("without confirmation").count(), 1);
        assert!(s.report().contains(BACK));
    }

    #[test]
    fn off_without_configured_homes() {
        let mut s = Sim::new();
        s.exec_refused(min(0), 120);
        s.config.codex_homes.clear();
        assert!(s.tick(min(1)).is_empty());
        assert!(Config::from_json(r#"{"codex_homes": ["relative"]}"#).is_err());
    }

    #[test]
    fn names_the_limit_and_the_reset_time() {
        let now = min(0);
        for reset in [now + Duration::minutes(3), now + Duration::days(4)] {
            assert_eq!(reset_time(&limit_error(reset, now), now), Some(reset));
        }
        assert!(is_usage_limit(NO_RESET));
        assert_eq!(reset_time(NO_RESET, now), None);
        let soon = now + Duration::hours(3);
        assert_eq!(limit_name(&[], None, now), "usage limit");
        assert_eq!(
            limit_name(&[], Some(soon), now),
            "probably the 5-hour limit"
        );
        let days = Some(now + Duration::days(4));
        assert_eq!(limit_name(&[], days, now), "weekly limit");
        // A reading settles it: here the weekly limit ends soon.
        let week = Window {
            minutes: 10080,
            resets_at: soon.timestamp() + 44,
            used_percent: 100.0,
        };
        assert_eq!(limit_name(&[week], Some(soon), now), "weekly limit");
    }
}
