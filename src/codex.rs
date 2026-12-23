//! Sensor 2c: Codex running out of usage, read from Codex's own session logs.
//!
//! Codex appends every session to `rollout-*.jsonl` under `<home>/sessions`,
//! and moves the file to `<home>/archived_sessions` when it is archived. The
//! tick reads what is new there. Nothing runs inside Codex.
//!
//! The ledger is saved with how far each log was read and what it said, in one
//! write, so a crash neither skips nor doubles an event.
//!
//! A false recovery or a second alert is worse than a late or missing
//! recovery, so whatever is not proven changes nothing.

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

/// Logs untouched for this long are forgotten, and older lines are no news.
const HORIZON_HOURS: i64 = 24;
/// Codex reports one window's reset time a second or so apart.
const SAME_WINDOW_SEC: i64 = 5;
/// A turn copied from an imported or forked session has a new line time, but its
/// old time in the payload.
const COPIED_SEC: i64 = 60;
/// A first turn this soon after its session was created still runs under the
/// account that created it.
const FRESH_SEC: i64 = 60;
/// A success this recent waits for the next tick, so that a refusal written
/// meanwhile to a log already read is seen before it.
const SETTLE_SEC: i64 = 5;

/// What the ledger keeps about Codex usage.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Usage {
    /// Lines before this are ignored; set on the first tick.
    since: Option<DateTime<Utc>>,
    /// By file name, which holds the session id and survives archiving.
    logs: BTreeMap<String, Cursor>,
    outages: Vec<Outage>,
    /// Account -> end of the turn that last ended an outage. Older refusals
    /// are no news.
    usable_at: BTreeMap<String, DateTime<Utc>>,
}

/// How far a log was read, and what the lines after that depend on.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct Cursor {
    offset: u64,
    /// The file's modified time when last read.
    touched: DateTime<Utc>,
    /// A hash of the account that created the session; `None` when the log
    /// names none or uses another provider, and then it is not read further.
    account: Option<String>,
    created: DateTime<Utc>,
    turns: u32,
    /// `None` before the first turn and in a copied one.
    turn_started: Option<DateTime<Utc>>,
    model: String,
    /// The turn got a response, whole or not.
    answered: bool,
    /// The session's latest reading of the account's own limit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    windows: Vec<Window>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
struct Window {
    minutes: i64,
    resets_at: i64,
    used_percent: f64,
}

/// An account out of usage. Kept beside the loops, not in one: the main agent
/// may close the loop once the user knows, and that must not re-arm the alert.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct Outage {
    account: String,
    /// Whether `account` was surely the one refused.
    proven: bool,
    since: DateTime<Utc>,
    last_refusal: DateTime<Utc>,
    /// The model refused last.
    model: String,
    resets_at: Option<DateTime<Utc>>,
    /// The latest reading with room after `resets_at`: a refusal by one of these
    /// windows is a new outage, whether or not a recovery was ever proven.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    room: Vec<Window>,
}

/// A turn that ended refused by the usage limit, or well; or a reading with
/// room.
#[derive(Debug, Clone)]
struct Event {
    at: DateTime<Utc>,
    account: String,
    /// `account` is surely the one in use. Codex never updates the account it
    /// logs, so only a new session's first turn can tell.
    proven: bool,
    turn_started: DateTime<Utc>,
    model: String,
    windows: Vec<Window>,
    what: What,
}

#[derive(Debug, Clone, PartialEq)]
enum What {
    /// With Codex's error text.
    Refused(String),
    Worked,
    /// A response came and left room in every window.
    Room,
}

/// What one tick read.
#[derive(Default)]
pub struct Intake {
    since: Option<DateTime<Utc>>,
    /// File name -> the offset read from, the new cursor and the events.
    logs: BTreeMap<String, (u64, Cursor, Vec<Event>)>,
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
        // The archive last: a log moved there meanwhile is still found.
        for path in [sessions, home.join("archived_sessions")]
            .iter()
            .flat_map(|dir| logs_under(dir))
        {
            // From the file itself: on Windows a folder lists an open file
            // with its old size and time.
            let Some((len, touched)) = fs::metadata(&path)
                .ok()
                .and_then(|m| Some((m.len(), DateTime::<Utc>::from(m.modified().ok()?))))
            else {
                continue;
            };
            let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
                continue;
            };
            if touched < since {
                continue;
            }
            let mut cursor = usage.logs.get(&name).cloned().unwrap_or_default();
            let from = cursor.offset;
            if len < cursor.offset {
                cursor = Cursor::default(); // Rewritten: start over.
            }
            cursor.touched = touched;
            let mut events = Vec::new();
            if len > cursor.offset {
                if let Err(e) = follow(&path, &mut cursor, since, now, &mut events) {
                    intake
                        .report
                        .push(format!("codex: {}: {e}", path.display()));
                }
            }
            intake.logs.insert(name, (from, cursor, events));
        }
    }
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
    out
}

/// Read whole new lines from `cursor` on. A line still being written waits, and
/// so does a success too recent to settle.
fn follow(
    path: &Path,
    cursor: &mut Cursor,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
    events: &mut Vec<Event>,
) -> std::io::Result<()> {
    let settled = now - Duration::seconds(SETTLE_SEC);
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
                if event.what == What::Worked && event.at > settled {
                    return Ok(());
                }
                events.push(event);
            }
        }
        cursor.offset += n as u64;
    }
}

/// Take one line into the cursor; an event when it ends a turn, which changes
/// nothing in the cursor, or reads room.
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
    let at = DateTime::parse_from_rfc3339(v["timestamp"].as_str()?)
        .ok()?
        .with_timezone(&Utc);
    let p = &v["payload"];
    // The payload's own clock, in whole seconds, bounds the line's.
    let on_time = |key: &str| {
        let own = Utc.timestamp_opt(p[key].as_i64()?, 0).single()?;
        ((at - own).num_seconds().abs() <= COPIED_SEC).then(|| at.min(own + Duration::seconds(1)))
    };
    let kind = match v["type"].as_str()? {
        "event_msg" => p["type"].as_str()?,
        kind => kind,
    };
    let event = |cursor: &Cursor, at, what| {
        let turn_started = cursor.turn_started?;
        let fresh = (turn_started - cursor.created).num_seconds().abs() <= FRESH_SEC;
        Some(Event {
            at,
            account: cursor.account.clone()?,
            proven: cursor.turns == 1 && fresh,
            turn_started,
            model: cursor.model.clone(),
            windows: cursor.windows.clone(),
            what,
        })
    };
    match kind {
        "session_meta" if cursor.offset == 0 => {
            // Another provider can refuse with the same words over its own quota.
            if p["model_provider"] == "openai" {
                cursor.account = p["creator_account_id"].as_str().map(hash);
            }
            cursor.created = DateTime::parse_from_rfc3339(p["timestamp"].as_str()?)
                .ok()?
                .with_timezone(&Utc);
        }
        "turn_context" => cursor.model = p["model"].as_str().unwrap_or("").into(),
        "task_started" => {
            cursor.turns += 1;
            cursor.turn_started = on_time("started_at");
            cursor.answered = false;
        }
        "token_usage_record" => cursor.answered = true,
        "token_count" => {
            if let Some(reading) = windows(&p["rate_limits"]) {
                cursor.windows = reading;
                // Codex can repeat an old reading; one of its windows is over.
                let live = |w: &Window| w.resets_at > at.timestamp();
                if has_room(&cursor.windows) && cursor.windows.iter().all(live) {
                    return event(cursor, at, What::Room);
                }
            }
        }
        "task_complete" => {
            let at = on_time("completed_at")?;
            let what = if p["error"].is_null() {
                // An answer, not only the usage of a response cut short.
                p["last_agent_message"]
                    .as_str()
                    .filter(|_| cursor.answered)?;
                What::Worked
            } else {
                let message = p["error"]["message"].as_str().unwrap_or("");
                if p["error"]["codex_error_info"] != "usage_limit_exceeded"
                    || !is_usage_limit(message)
                {
                    return None;
                }
                What::Refused(message.to_string())
            };
            return event(cursor, at, what);
        }
        _ => {}
    }
    None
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

fn has_room(windows: &[Window]) -> bool {
    !windows.is_empty() && windows.iter().all(|w| w.used_percent < 100.0)
}

/// Codex's `UsageLimitReachedError` text for the account's own limit. "... usage
/// limit for <model>" is one model's limit: Codex itself still works.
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
    let Some(since) = intake.since else { return };
    let usage = &mut ledger.codex_usage;
    usage.since = Some(since);
    let mut events = Vec::new();
    for (name, (from, cursor, new)) in &intake.logs {
        // Another tick may have taken these lines since they were read.
        if usage.logs.get(name).map_or(0, |c| c.offset) == *from {
            usage.logs.insert(name.clone(), cursor.clone());
            events.extend(new.iter().cloned());
        }
    }
    usage.logs.retain(|_, c| c.touched >= since);
    events.sort_by_key(|e| e.at);
    for e in &events {
        match &e.what {
            What::Refused(error) => refused(ledger, config, e, error, now),
            What::Worked => worked(ledger, config, e, now),
            What::Room => {
                for o in &mut ledger.codex_usage.outages {
                    let over = |r| e.at > r + Duration::minutes(1);
                    if o.account == e.account && o.resets_at.is_some_and(over) {
                        o.room = e.windows.clone();
                    }
                }
            }
        }
    }
}

/// The open outage a refusal belongs to: its account's, or one with the same
/// reset time (or none given) unless both accounts are proven, and differ.
fn outage_of(outages: &[Outage], e: &Event, reset: Option<DateTime<Utc>>) -> Option<usize> {
    let account = outages.iter().position(|o| o.account == e.account);
    account.or_else(|| {
        outages.iter().position(|o| {
            !(o.proven && e.proven)
                && (o.resets_at == reset || o.resets_at.is_none() || reset.is_none())
        })
    })
}

fn refused(ledger: &mut Ledger, config: &Config, e: &Event, error: &str, now: DateTime<Utc>) {
    let usage = &mut ledger.codex_usage;
    if usage.usable_at.get(&e.account).is_some_and(|u| e.at <= *u) {
        return;
    }
    let reset = reset_time(error, e.at);
    let title = title(limit_name(&e.windows, reset, e.at), reset, now);
    let mut known = outage_of(&usage.outages, e, reset);
    // This window had room after the outage's own reset, and is now used up.
    let renewed = |at: &usize| {
        let room = &usage.outages[*at].room;
        reset.is_some_and(|r| room.iter().any(|w| resets_with(w, r)))
    };
    if let Some(at) = known.filter(renewed) {
        let key = out_key(&usage.outages.remove(at));
        retire(ledger, &key, "a later limit was hit", "; since reset", now);
        known = None;
    }
    let usage = &mut ledger.codex_usage;
    if let Some(at) = known {
        let o = &mut usage.outages[at];
        if e.at > o.last_refusal {
            o.last_refusal = e.at;
            o.model = e.model.clone();
            o.resets_at = reset;
            let key = out_key(o);
            if let Some(l) = ledger.by_key(&key) {
                l.title = title;
                l.last_activity = now;
            }
        }
        let o = &mut ledger.codex_usage.outages[at];
        if e.proven && !o.proven {
            o.proven = true;
            o.account = e.account.clone();
        }
        return;
    }
    let outage = Outage {
        account: e.account.clone(),
        proven: e.proven,
        since: e.at,
        last_refusal: e.at,
        model: e.model.clone(),
        resets_at: reset,
        room: Vec::new(),
    };
    let key = out_key(&outage);
    usage.outages.push(outage);
    retire(
        ledger,
        &back_key(&e.account),
        "Codex is out of usage again",
        "",
        now,
    );
    open_urgent(ledger, config, &key, title, now);
}

/// A turn that ended well ends its account's outage when the account is proven,
/// the turn began after the last refusal, and it drew on the refused allowance:
/// the same model, or any model that then read room in the account's own limit.
fn worked(ledger: &mut Ledger, config: &Config, e: &Event, now: DateTime<Utc>) {
    let room = has_room(&e.windows);
    let usage = &mut ledger.codex_usage;
    let Some(at) = usage.outages.iter().position(|o| {
        e.proven
            && o.account == e.account
            && e.turn_started > o.last_refusal
            && (e.model == o.model || room)
    }) else {
        return;
    };
    // It is not known whose outage an unproven one is. Forget it once its limit
    // has surely reset, so it cannot hide a later one, but claim nothing.
    if !usage.outages[at].proven {
        let o = &usage.outages[at];
        let reset = o.resets_at.unwrap_or(o.last_refusal + Duration::days(7));
        if e.turn_started > reset + Duration::minutes(1) {
            let o = usage.outages.remove(at);
            retire(
                ledger,
                &out_key(&o),
                "its reset time has passed",
                "; since reset",
                now,
            );
        }
        return;
    }
    let outage = usage.outages.remove(at);
    usage.usable_at.insert(e.account.clone(), e.at);
    let over = format!("; over by {}", clock(e.at, now));
    retire(
        ledger,
        &out_key(&outage),
        "a Codex turn worked again",
        &over,
        now,
    );
    let title = format!(
        "Codex is usable again (was out of usage since {})",
        clock(outage.since, now)
    );
    open_urgent(ledger, config, &back_key(&e.account), title, now);
}

fn out_key(o: &Outage) -> String {
    format!("codex:out:{}", o.since.timestamp_millis())
}

fn back_key(account: &str) -> String {
    format!("codex:back:{account}")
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

fn title(limit: &str, reset: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    match reset {
        Some(r) => format!("Codex is out of usage: {limit}, resets {}", clock(r, now)),
        None => format!("Codex is out of usage: {limit}, no reset time given"),
    }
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
    const A: Option<&str> = Some("acct-1");
    const B: Option<&str> = Some("acct-2");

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
            let started = json!({ "type": "task_started", "started_at": at.timestamp() });
            self.line(at, "event_msg", started);
            let context = json!({ "model": model, "cwd": "/w/secret-client" });
            self.line(at, "turn_context", context);
        }

        /// A response's usage, then a reading; resets are in minutes.
        fn usage(&self, at: DateTime<Utc>, five: (i64, f64), week: (i64, f64)) {
            self.line(at, "token_usage_record", json!({ "response_id": "r" }));
            let window = |minutes: i64, (reset, used): (i64, f64)| {
                json!({ "window_minutes": minutes, "used_percent": used,
                    "resets_at": min(reset).timestamp() + 44 })
            };
            let limits = json!({ "limit_id": "codex", "primary": window(300, five),
                "secondary": window(10080, week) });
            let reading = json!({ "type": "token_count", "rate_limits": limits });
            self.line(at, "event_msg", reading);
        }

        fn ended(&self, at: DateTime<Utc>, said: Option<&str>, error: Value) {
            // Codex repeats a reading without windows when it is refused.
            let none = json!({ "type": "token_count", "rate_limits": {
                "limit_id": "premium", "primary": null, "secondary": null } });
            self.line(at, "event_msg", none);
            let mut end = json!({ "type": "task_complete", "completed_at": at.timestamp(),
                "last_agent_message": said });
            if !error.is_null() {
                end["error"] = error;
            }
            self.line(at, "event_msg", end);
        }

        fn worked(&self, at: DateTime<Utc>) {
            self.ended(at, Some("done"), Value::Null);
        }

        fn failed(&self, at: DateTime<Utc>, info: &str, message: &str) {
            let error = json!({ "message": message, "codex_error_info": info });
            self.ended(at, None, error);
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

        /// A session made at `at`.
        fn session(&self, at: DateTime<Utc>, account: Option<&str>, provider: &str) -> Log {
            self.logs.set(self.logs.get() + 1);
            let dir = self.config.codex_homes[0].join("sessions/2026/12/21");
            fs::create_dir_all(&dir).unwrap();
            let log = Log(dir.join(format!("rollout-{}.jsonl", self.logs.get())));
            let meta = json!({ "model_provider": provider, "creator_account_id": account,
                "timestamp": at.to_rfc3339(), "cwd": "/w/secret-client" });
            log.line(at, "session_meta", meta);
            log
        }

        /// A fresh `codex exec` that is refused.
        fn exec_refused(&self, account: Option<&str>, at: DateTime<Utc>, reset: i64) {
            let start = at - Duration::seconds(2);
            let log = self.session(start, account, "openai");
            log.turn(start, "m1");
            log.refused(at, reset);
        }

        /// A fresh `codex exec` that works.
        fn exec_worked(&self, account: Option<&str>, start: DateTime<Utc>, end: DateTime<Utc>) {
            let log = self.session(start, account, "openai");
            log.turn(start, "m1");
            log.usage(end, (120, 100.0), (WEEK, 50.0));
            log.worked(end);
        }

        fn archive(&self, log: Log) -> Log {
            let dir = self.config.codex_homes[0].join("archived_sessions");
            fs::create_dir_all(&dir).unwrap();
            let to = dir.join(log.0.file_name().unwrap());
            fs::rename(&log.0, &to).unwrap();
            Log(to)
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

        /// (open outages, loops ever made)
        fn state(&self) -> (usize, usize) {
            let ledger = self.store.read().unwrap();
            (ledger.codex_usage.outages.len(), ledger.loops.len())
        }

        fn report(&self) -> String {
            let args = json!({});
            tools::call(
                &self.store,
                &self.config,
                "new_since_last_report",
                &args,
                min(9999),
            )
            .unwrap()
        }
    }

    #[test]
    fn one_alert_per_outage_and_one_recovery_line() {
        let s = Sim::new();
        // One session runs into the limit; its own reading names it.
        let log = s.session(min(-10), A, "openai");
        log.turn(min(-10), "m1");
        log.usage(min(-1), (120, 100.0), (WEEK, 50.0));
        log.refused(min(0), 120);
        let sent = s.tick(min(0));
        assert_eq!(sent.len(), 1);
        assert!(sent[0].starts_with("Attention URGENT: 1 item(s)"));
        let line = format!("{OUT}: 5-hour limit, resets {}", clock(min(120), min(0)));
        assert!(sent[0].contains(&line), "{}", sent[0]);
        // The main agent tells the user and closes the item; still one outage.
        let id = s.store.read().unwrap().loops[0].id.clone();
        let args = json!({ "id": id, "evidence": "told the user" });
        tools::call(&s.store, &s.config, "close_loop", &args, min(1)).unwrap();
        for n in 2..10 {
            s.exec_refused(A, min(n), 120);
            assert!(s.tick(min(n)).is_empty());
        }
        // Not even when a later refusal names another limit.
        s.exec_refused(A, min(121), WEEK);
        assert!(s.tick(min(121)).is_empty());
        s.exec_worked(A, min(122), min(123));
        s.exec_worked(A, min(123), min(124));
        let sent = s.tick(min(125));
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("1 item(s)") && sent[0].contains(BACK));
        assert!(s.tick(min(200)).is_empty());
        s.exec_refused(A, min(300), 421);
        assert_eq!(s.tick(min(300)).len(), 1, "a new outage");
        assert_eq!(s.state(), (1, 3));
    }

    #[test]
    fn other_errors_are_no_outage() {
        let s = Sim::new();
        for (info, message) in [
            ("server_overloaded", "Selected model is at capacity. Please try a different model."),
            ("other", NO_RESET),
            ("usage_limit_exceeded", "Quota exceeded. Check your plan and billing details."),
            ("usage_limit_exceeded", "You\u{2019}ve hit your usage limit for Some-Model. Switch to another model now, or try again later."),
            ("response_too_many_failed_attempts", "exceeded retry limit, last status: 429 Too Many Requests"),
        ] {
            let log = s.session(sec(0), A, "openai");
            log.turn(sec(0), "m1");
            log.failed(sec(1), info, message);
        }
        // Another provider's quota, and words in a conversation.
        let log = s.session(sec(0), None, "gateway");
        log.turn(sec(0), "m1");
        log.refused(sec(1), 120);
        let log = s.session(sec(0), A, "openai");
        log.turn(sec(0), "m1");
        let said = format!("task_complete usage_limit_exceeded {NO_RESET}");
        log.line(
            sec(1),
            "response_item",
            json!({ "type": "message", "text": said }),
        );
        assert!(s.tick(sec(2)).is_empty());
        assert_eq!(s.state(), (0, 0));
    }

    #[test]
    fn only_a_turn_that_ended_well_is_a_recovery() {
        let s = Sim::new();
        s.exec_refused(A, min(0), 120);
        s.tick(min(0));
        // A response cut short leaves its usage and a reading; the retry is
        // refused. Also with room, and with new windows, in the reading.
        for (n, reading) in [(1, (120, 100.0)), (130, (421, 1.0))] {
            let log = s.session(min(n), A, "openai");
            log.turn(min(n), "m1");
            log.usage(min(n + 1), reading, (WEEK, 50.0));
            assert!(s.tick(min(n + 2)).is_empty(), "still running");
            log.usage(min(n + 2), reading, (WEEK, 50.0));
            log.refused(min(n + 3), n + 200);
            assert!(s.tick(min(n + 4)).is_empty());
        }
        // Ends without an answer, without any response, or never.
        let log = s.session(min(140), A, "openai");
        log.turn(min(140), "m1");
        log.usage(min(141), (421, 1.0), (WEEK, 50.0));
        log.ended(min(141), None, Value::Null);
        let log = s.session(min(142), A, "openai");
        log.turn(min(142), "m1");
        log.worked(min(143));
        let log = s.session(min(144), A, "openai");
        log.turn(min(144), "m1");
        log.usage(min(145), (421, 1.0), (WEEK, 50.0));
        log.line(min(145), "event_msg", json!({ "type": "turn_aborted" }));
        assert!(s.tick(min(150)).is_empty());
        assert_eq!(s.state(), (1, 1), "one outage, one item");
        // A retry that then works is a recovery.
        let log = s.session(min(151), A, "openai");
        log.turn(min(151), "m1");
        log.usage(min(152), (421, 1.0), (WEEK, 50.0));
        log.usage(min(153), (421, 1.0), (WEEK, 50.0));
        log.worked(min(153));
        assert!(s.tick(min(154))[0].contains(BACK));
    }

    #[test]
    fn a_success_right_after_the_refusal_ends_the_outage_once_settled() {
        let s = Sim::new();
        s.exec_refused(A, sec(0), 120);
        assert_eq!(s.tick(sec(0)).len(), 1);
        s.exec_worked(A, sec(1), sec(3));
        assert!(s.tick(sec(4)).is_empty(), "too recent");
        assert!(s.tick(sec(9))[0].contains(BACK));
        assert_eq!(s.state().0, 0);
    }

    #[test]
    fn a_turn_running_at_a_refusal_never_ends_the_outage() {
        let s = Sim::new();
        let early = s.session(min(-5), A, "openai");
        early.turn(min(-5), "m1");
        s.exec_refused(A, min(0), 120);
        let between = s.session(min(1), A, "openai");
        between.turn(min(1), "m1");
        s.exec_refused(A, min(2), 120);
        for log in [&early, &between] {
            log.usage(min(130), (421, 1.0), (WEEK, 50.0));
            log.worked(min(130));
        }
        assert_eq!(s.tick(min(140)).len(), 1);
        assert_eq!(s.state(), (1, 1));
        // A refusal that reaches its log after a later success was read.
        s.exec_worked(A, min(150), min(152));
        s.tick(min(153));
        s.exec_refused(A, min(151), 421);
        assert!(s.tick(min(154)).is_empty());
        assert_eq!(s.state(), (0, 2));
    }

    #[test]
    fn another_model_counts_only_with_room_in_the_account_limit() {
        let s = Sim::new();
        s.exec_refused(A, min(0), 120);
        s.tick(min(0));
        for (n, used, open) in [(130, 100.0, 1), (140, 3.0, 0)] {
            let log = s.session(min(n), A, "openai");
            log.turn(min(n), "m2");
            log.usage(min(n + 1), (421, used), (WEEK, 50.0));
            log.worked(min(n + 1));
            s.tick(min(n + 2));
            assert_eq!(s.state().0, open);
        }
        // One with its own allowance has no reading of the account's limit.
        s.exec_refused(A, min(200), 421);
        let log = s.session(min(201), A, "openai");
        log.turn(min(201), "reserve");
        log.line(min(202), "token_usage_record", json!({}));
        log.worked(min(202));
        s.tick(min(203));
        assert_eq!(s.state().0, 1);
    }

    #[test]
    fn two_known_accounts_are_apart_even_with_one_reset_time() {
        let s = Sim::new();
        s.exec_refused(A, min(0), 120);
        assert_eq!(s.tick(min(0)).len(), 1);
        // B's windows: the same 5-hour reset, or both the same.
        s.exec_worked(B, min(1), min(2));
        assert!(s.tick(min(3)).is_empty());
        assert_eq!(s.state().0, 1);
        s.exec_refused(B, min(4), 120);
        assert_eq!(s.tick(min(4)).len(), 1, "B's own outage");
        s.exec_worked(B, min(5), min(6));
        assert!(s.tick(min(7))[0].contains(BACK));
        assert_eq!(s.state().0, 1, "A is still out");
    }

    #[test]
    fn an_unproven_account_never_recovers_or_alerts_twice() {
        let s = Sim::new();
        // Made by A long ago; who is signed in now is unknown.
        let old = s.session(min(-50), A, "openai");
        old.turn(min(-50), "m1");
        // Made by A, but first used much later.
        let idle = s.session(min(-50), A, "openai");
        s.exec_refused(A, min(0), 120);
        assert_eq!(s.tick(min(0)).len(), 1);
        for log in [&old, &idle] {
            log.turn(min(130), "m1");
            log.usage(min(131), (421, 1.0), (WEEK, 50.0));
            log.worked(min(131));
        }
        // No account at all.
        s.exec_worked(None, min(130), min(131));
        assert!(s.tick(min(132)).is_empty());
        assert_eq!(s.state().0, 1);
        // A session B made, resumed: refused with A's reset time, or none.
        let other = s.session(min(-50), B, "openai");
        other.turn(min(-50), "m1");
        other.turn(min(133), "m1");
        other.refused(min(134), 120);
        other.turn(min(135), "m1");
        other.failed(min(136), "usage_limit_exceeded", NO_RESET);
        assert!(s.tick(min(137)).is_empty());
        assert_eq!(s.state(), (1, 1));
    }

    #[test]
    fn an_unproven_refusal_is_told_and_claims_no_recovery() {
        let s = Sim::new();
        let old = s.session(min(-50), A, "openai");
        old.turn(min(-50), "m1");
        old.turn(min(-1), "m1");
        old.refused(min(0), 120);
        assert_eq!(s.tick(min(0)).len(), 1);
        s.exec_worked(A, min(1), min(2));
        assert!(s.tick(min(3)).is_empty());
        assert_eq!(s.state().0, 1);
        // Past its reset it is forgotten without a word, and hides nothing.
        s.exec_worked(A, min(130), min(131));
        assert!(s.tick(min(132)).is_empty());
        assert_eq!(s.state(), (0, 1));
        assert_eq!(s.store.read().unwrap().loops[0].status, "closed");
        // A proven refusal of the same outage makes it that account's.
        old.turn(min(199), "m1");
        old.refused(min(200), 421);
        s.exec_refused(B, min(201), 421);
        assert_eq!(s.tick(min(201)).len(), 1);
        s.exec_worked(B, min(202), min(203));
        assert!(s.tick(min(204))[0].contains(BACK));
    }

    #[test]
    fn a_continuing_thread_alerts_once_for_each_used_up_window() {
        // Read tick by tick, and all at once.
        for ticks in [true, false] {
            let s = Sim::new();
            let mut sent = Vec::new();
            let log = s.session(min(-1), A, "openai");
            log.turn(min(-1), "m1");
            log.refused(min(0), 120);
            // It goes on after the reset, and uses up the next 5 hours.
            log.turn(min(130), "m1");
            log.usage(min(131), (430, 5.0), (WEEK, 50.0));
            log.worked(min(132));
            if ticks {
                sent.extend(s.tick(min(133)));
            }
            log.turn(min(300), "m1");
            log.usage(min(301), (430, 100.0), (WEEK, 60.0));
            for n in [302, 304, 306] {
                log.refused(min(n), 430);
                if ticks {
                    sent.extend(s.tick(min(n)));
                }
                log.turn(min(n + 1), "m1");
            }
            // Refused elsewhere too: still that window.
            s.exec_refused(A, min(308), 430);
            // Then the week: usable after the reset, and used up later.
            log.usage(min(440), (740, 5.0), (WEEK, 99.0));
            log.usage(min(441), (740, 9.0), (WEEK, 100.0));
            log.refused(min(442), WEEK);
            s.exec_refused(A, min(443), WEEK);
            sent.extend(s.tick(min(450)));
            let sent = sent.concat();
            assert_eq!(sent.matches(OUT).count(), 3, "{sent}");
            assert!(!sent.contains(BACK), "{sent}");
            assert_eq!(s.state(), (1, 3));
        }
    }

    #[test]
    fn a_later_limit_without_room_in_between_is_the_same_outage() {
        let s = Sim::new();
        let log = s.session(min(-10), A, "openai");
        log.turn(min(-10), "m1");
        log.usage(min(-9), (120, 90.0), (WEEK, 99.0));
        log.refused(min(0), 120);
        assert_eq!(s.tick(min(0)).len(), 1);
        // The week was used up too. An old reading repeated after the reset
        // shows room, as does one from before it; neither is news.
        log.turn(min(1), "m1");
        log.usage(min(2), (120, 90.0), (WEEK, 99.0));
        log.usage(min(130), (120, 90.0), (WEEK, 99.0));
        log.refused(min(131), WEEK);
        log.turn(min(132), "m1");
        log.usage(min(133), (440, 0.0), (WEEK, 100.0));
        log.refused(min(134), WEEK);
        assert!(s.tick(min(135)).is_empty());
        assert_eq!(s.state(), (1, 1));
    }

    #[test]
    fn an_archived_session_is_read_once_and_to_the_end() {
        let s = Sim::new();
        // Refused and archived before any tick.
        let log = s.session(min(0), A, "openai");
        log.turn(min(0), "m1");
        log.refused(min(1), 120);
        let log = s.archive(log);
        assert_eq!(s.tick(min(1)).len(), 1);
        // Read, then moved again (unarchived): nothing is replayed.
        s.exec_worked(A, min(2), min(3));
        assert!(s.tick(min(4))[0].contains(BACK));
        let back = s.config.codex_homes[0].join("sessions/2026/12/21");
        fs::rename(&log.0, back.join(log.0.file_name().unwrap())).unwrap();
        assert!(s.tick(min(5)).is_empty());
        assert_eq!(s.state(), (0, 2));
        // Read in part, then refused and archived.
        let log = s.session(min(6), A, "openai");
        log.turn(min(6), "m1");
        s.tick(min(6));
        log.refused(min(7), 120);
        let log = s.archive(log);
        assert_eq!(s.tick(min(7)).len(), 1);
        // Out of sight for a tick, as in the middle of a move.
        let hidden = log.0.with_extension("away");
        fs::rename(&log.0, &hidden).unwrap();
        s.tick(min(8));
        fs::rename(&hidden, &log.0).unwrap();
        assert!(s.tick(min(9)).is_empty());
        assert_eq!(s.state(), (1, 3));
    }

    #[test]
    fn nothing_from_a_log_but_the_limit_and_its_reset_leaves() {
        let s = Sim::new();
        let log = s.session(min(-1), Some("secret-account"), "openai");
        log.turn(min(-1), "secret-model");
        let said = json!({ "type": "message", "text": "secret-prompt" });
        log.line(min(0), "response_item", said);
        let error = format!("{NO_RESET} secret-error");
        log.failed(min(0), "usage_limit_exceeded", &error);
        let mut out = s.tick(min(0));
        out.push(s.report());
        s.exec_worked(Some("secret-account"), min(1), min(2));
        out.extend(s.tick(min(3)));
        out.push(s.report());
        assert_eq!(out.len(), 3, "the model differs, so no recovery");
        for text in &out {
            assert!(text.contains(OUT) && !text.contains("secret"), "{text}");
        }
        let kept = fs::read_to_string(s.store.root().join("loops.json")).unwrap();
        for private in [
            "secret-client",
            "secret-account",
            "secret-prompt",
            "secret-error",
        ] {
            assert!(!kept.contains(private), "{private}");
        }
    }

    #[test]
    fn a_line_half_written_or_a_second_tick_loses_and_doubles_nothing() {
        let s = Sim::new();
        let log = s.session(sec(0), A, "openai");
        log.turn(sec(0), "m1");
        log.refused(sec(1), 120);
        let whole = fs::read(&log.0).unwrap();
        fs::write(&log.0, &whole[..whole.len() - 30]).unwrap();
        assert!(s.tick(sec(2)).is_empty());
        fs::write(&log.0, &whole).unwrap();
        assert_eq!(s.tick(sec(3)).len(), 1);
        assert!(s.tick(sec(4)).is_empty());
        // Two ticks that read the same lines: the second changes nothing.
        s.exec_worked(A, sec(5), sec(6));
        s.exec_refused(A, sec(9), 120);
        let usage = s.store.read().unwrap().codex_usage;
        let intake = read(&s.config, &usage, sec(20));
        for _ in 0..2 {
            s.store
                .with(|l| apply(l, &s.config, &intake, sec(20)))
                .unwrap();
        }
        assert_eq!(s.state(), (1, 3));
    }

    #[test]
    fn history_and_copied_turns_are_old_news() {
        let s = Sim::new();
        s.exec_refused(A, min(-90), 120);
        assert!(s.tick(min(0)).is_empty());
        // Copied into a new log: new line times over old payload times.
        let log = s.session(min(1), A, "openai");
        let old = min(-900).timestamp();
        let started = json!({ "type": "task_started", "started_at": old });
        log.line(min(1), "event_msg", started);
        let error = json!({ "message": NO_RESET, "codex_error_info": "usage_limit_exceeded" });
        let done = json!({ "type": "task_complete", "completed_at": old, "error": error });
        log.line(min(1), "event_msg", done);
        assert!(s.tick(min(1)).is_empty());
        assert_eq!(s.state(), (0, 0));
        // Cursors of untouched logs are dropped once past the horizon.
        assert!(!s.store.read().unwrap().codex_usage.logs.is_empty());
        s.tick(Utc::now() + Duration::hours(HORIZON_HOURS + 1));
        assert!(s.store.read().unwrap().codex_usage.logs.is_empty());
    }

    #[test]
    fn every_change_between_ticks_is_told() {
        let s = Sim::new();
        s.exec_refused(A, min(0), 120);
        s.exec_worked(A, min(1), min(2));
        s.exec_refused(A, min(4), 120);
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
        s.exec_refused(A, min(0), 120);
        s.tick_with(min(0), Err("timed out".into()));
        s.exec_worked(A, min(1), min(2));
        let sent = s.tick(min(3));
        assert!(sent[0].contains("2 item(s)"), "{}", sent[0]);
        assert!(sent[0].contains(OUT) && sent[0].contains(BACK));
        // The failed send may have arrived, so the retry says so, once.
        let again = "Sent before without confirmation: skip it if you already handled att-1";
        assert!(sent[0].contains(again));
        assert_eq!(sent[0].matches("without confirmation").count(), 1);
    }

    #[test]
    fn off_without_configured_homes() {
        let mut s = Sim::new();
        s.exec_refused(A, min(0), 120);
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
