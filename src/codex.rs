//! Sensor 2c: Codex running out of usage. No polling of Codex: its
//! `PreModelRequest` and `PostModelRequest` hooks run around every model
//! request. They only drop a small file under `<root>/codex` and take no lock,
//! because Codex waits for the second one; the tick does the rest.
//!
//! - `start/<id>`: when a running request started.
//! - `events/<id>.json`: a finished request the tick has yet to read.
//! - `outage`: present while an outage may be open. Completed requests are
//!   recorded only then.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, Local, NaiveDateTime, NaiveTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::claude::{self, Hook};
use crate::config::Config;
use crate::ledger::{replace, Ledger, Loop};

/// How many folders a title names.
const NAMED: usize = 3;
/// How many refused request ids are kept to spot a replayed hook.
const REMEMBERED: usize = 100;
/// A start file this old belongs to a Codex that died mid-request.
const DEAD_START: StdDuration = StdDuration::from_secs(24 * 60 * 60);

/// One Codex home and account, whose usage limit is shared. Never removed, so
/// its place in the ledger's list names it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Quota {
    pub home: String,
    /// A hash of the account id. Codex leaves the id out of some sessions, so
    /// only two known, different accounts count as different.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Kept beside the loops, not in one: the main agent may close the loop
    /// once the user knows, and that must not re-arm the alert.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outage: Option<Outage>,
    /// Start of the request that ended the last outage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usable_at: Option<DateTime<Utc>>,
    /// The latest refused request ids.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Outage {
    pub since: DateTime<Utc>,
    /// End of the latest refused request.
    pub last_failure: DateTime<Utc>,
    /// The model it asked for.
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<DateTime<Utc>>,
    /// Folders whose Codex requests were refused.
    #[serde(default)]
    pub paused: Vec<String>,
}

/// A finished request, as the hook leaves it for the tick.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Event {
    id: String,
    /// The usage-limit error; `None` for a completed request.
    error: Option<String>,
    model: String,
    cwd: String,
    transcript: Option<String>,
    codex_home: String,
    /// When the start was recorded, up to `START_DELAY_SEC` late; `None` when
    /// it was not.
    started: Option<DateTime<Utc>>,
    ended: DateTime<Utc>,
}

/// An event with what its session transcript adds.
struct Finding {
    event: Event,
    account: Option<String>,
    limit: &'static str,
    /// The account's own limits had room left after this request began.
    has_room: bool,
}

/// What one tick read from `<root>/codex`.
#[derive(Default)]
pub struct Intake {
    findings: Vec<Finding>,
    files: Vec<PathBuf>,
    pub report: Vec<String>,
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

/// Which limit was hit. The error does not say, so look for the window with
/// this reset time in the session's last rate-limit reading; without one, a
/// reset more than 5 hours away cannot be the 5-hour limit.
fn limit_name(
    transcript: &[Value],
    reset: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> &'static str {
    let Some(reset) = reset else {
        return "usage limit";
    };
    let window = transcript.iter().rev().find_map(|line| {
        let limits = &line["payload"]["rate_limits"];
        ["primary", "secondary"].iter().find_map(|w| {
            let w = &limits[w];
            (w["resets_at"].as_i64()?.div_euclid(60) == reset.timestamp().div_euclid(60))
                .then(|| w["window_minutes"].as_i64())?
        })
    });
    match window {
        Some(300) => "5-hour limit",
        Some(10080) => "weekly limit",
        Some(_) => "usage limit",
        None if reset - now <= Duration::hours(5) => "probably the 5-hour limit",
        None if reset - now <= Duration::days(7) => "weekly limit",
        None => "usage limit",
    }
}

/// `attention hook codex`. Must stay quick: Codex waits for it.
pub fn on_hook(
    root: &Path,
    codex_home: &Path,
    input: &Value,
    now: DateTime<Utc>,
) -> Result<(), String> {
    let text = |key: &str| input[key].as_str().unwrap_or("").to_string();
    // Older builds send no request id. A turn makes one request at a time, so
    // there the turn finds the start, and the end time makes the event unique.
    let numbered = !text("request_id").is_empty();
    let mut id: String = if numbered {
        format!("{}-{}", text("request_id"), input["attempt_number"])
    } else {
        format!("{}-{}", text("session_id"), text("turn_id"))
    };
    id.retain(|c| c.is_ascii_alphanumeric() || c == '-');
    let dir = root.join("codex");
    let start = dir.join("start").join(&id);
    match input["hook_event_name"].as_str() {
        Some("PreModelRequest") => return write(&start, &now.to_rfc3339()),
        Some("PostModelRequest") => {}
        _ => return Ok(()),
    }
    let started = recorded_start(&start);
    let _ = fs::remove_file(&start);
    let error = text("error");
    let refused = match input["status"].as_str() {
        Some("failed") if is_usage_limit(&error) => true,
        Some("completed") if dir.join("outage").exists() => false,
        _ => return Ok(()),
    };
    if !numbered {
        id += &format!("-{}", now.timestamp_millis());
    }
    let event = Event {
        id,
        error: refused.then_some(error),
        model: text("model"),
        cwd: text("cwd"),
        transcript: input["transcript_path"].as_str().map(String::from),
        codex_home: codex_home.to_string_lossy().into_owned(),
        started,
        ended: now,
    };
    let body = serde_json::to_string(&event).map_err(|e| e.to_string())?;
    write(
        &dir.join("events").join(format!("{}.json", event.id)),
        &body,
    )?;
    if refused {
        write(&dir.join("outage"), "")?;
    }
    Ok(())
}

fn recorded_start(file: &Path) -> Option<DateTime<Utc>> {
    let text = fs::read_to_string(file).ok()?;
    let start = DateTime::parse_from_rfc3339(&text).ok()?;
    Some(start.with_timezone(&Utc))
}

/// Write a whole file or nothing, so the tick never reads half of one.
fn write(path: &Path, text: &str) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("{}: {e}", path.display());
    fs::create_dir_all(path.parent().expect("inside the root")).map_err(failed)?;
    let temp = path.with_extension("tmp");
    fs::write(&temp, text).map_err(failed)?;
    replace(&temp, path)
}

/// Read the waiting events and their transcripts. Changes nothing.
pub fn read(root: &Path) -> Intake {
    let mut intake = Intake::default();
    for entry in fs::read_dir(root.join("codex").join("events"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue; // Read again on the next tick.
        };
        match serde_json::from_str::<Event>(&text) {
            Ok(mut event) => {
                // A quick request can end before its background start hook ran.
                let start = root.join("codex").join("start").join(&event.id);
                if event.started.is_none() {
                    event.started = recorded_start(&start);
                    intake.files.push(start);
                }
                intake.findings.extend(find(event));
            }
            Err(e) => intake.report.push(format!("codex event dropped: {e}")),
        }
        intake.files.push(path);
    }
    // By id too, so that folder order never matters.
    intake
        .findings
        .sort_by(|a, b| (a.event.ended, &a.event.id).cmp(&(b.event.ended, &b.event.id)));
    intake
}

/// `None` unless the session's transcript says it uses the built-in OpenAI
/// provider: another provider can send the same error about its own quota.
fn find(event: Event) -> Option<Finding> {
    let path = event.transcript.as_deref()?;
    let meta = claude::first_line(path)?;
    let meta = &meta["payload"];
    if meta["model_provider"] != "openai" {
        return None;
    }
    // Hashed: the ledger has no use for the account id itself.
    let account = meta["creator_account_id"].as_str().map(|id| {
        let hash = Sha256::digest(id.as_bytes());
        hash.iter().take(8).map(|b| format!("{b:02x}")).collect()
    });
    let lines = claude::tail_lines(path);
    let limit = match &event.error {
        Some(e) => limit_name(&lines, reset_time(e, event.ended), event.ended),
        None => "",
    };
    let has_room = event.started.is_some_and(|s| has_room(&lines, s));
    Some(Finding {
        event,
        account,
        limit,
        has_room,
    })
}

/// Whether a rate-limit reading made after `since` shows room in every window
/// of the account's own limit (`codex`; single models have other ids).
fn has_room(lines: &[Value], since: DateTime<Utc>) -> bool {
    lines.iter().rev().any(|line| {
        let limits = &line["payload"]["rate_limits"];
        let after = line["timestamp"]
            .as_str()
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .is_some_and(|t| t > since);
        let used = |w: &str| limits[w]["used_percent"].as_f64();
        after
            && limits["limit_id"] == "codex"
            && used("primary").is_some_and(|p| p < 100.0)
            && used("secondary").is_none_or(|p| p < 100.0)
    })
}

/// Fold the events into the ledger. Safe to repeat: an event read twice (a
/// crash before `settle`, or two ticks at once) changes nothing.
pub fn apply(ledger: &mut Ledger, config: &Config, intake: &Intake, now: DateTime<Utc>) {
    for f in &intake.findings {
        match &f.event.error {
            Some(error) => refused(ledger, config, f, error, now),
            None => completed(ledger, config, f, now),
        }
    }
}

/// Once the ledger is saved: drop the events it holds, and the `outage`
/// marker when no outage is open.
pub fn settle(root: &Path, intake: &Intake, outage_open: bool) {
    let dir = root.join("codex");
    for file in &intake.files {
        let _ = fs::remove_file(file);
    }
    let waiting = fs::read_dir(dir.join("events")).is_ok_and(|mut d| d.next().is_some());
    if !outage_open && !waiting {
        let _ = fs::remove_file(dir.join("outage"));
    }
    for entry in fs::read_dir(dir.join("start"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let age = entry.metadata().and_then(|m| m.modified()).ok();
        if age
            .and_then(|m| m.elapsed().ok())
            .is_some_and(|a| a > DEAD_START)
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// The quota a finding speaks for: the same home and no other account, one
/// with an open outage first.
fn quota_of(ledger: &Ledger, f: &Finding) -> Option<usize> {
    let same = |q: &Quota| {
        q.home == f.event.codex_home
            && (q.account == f.account || q.account.is_none() || f.account.is_none())
    };
    let mine = || (0..ledger.codex.len()).filter(|&i| same(&ledger.codex[i]));
    mine()
        .find(|&i| ledger.codex[i].outage.is_some())
        .or_else(|| mine().next())
}

fn refused(ledger: &mut Ledger, config: &Config, f: &Finding, error: &str, now: DateTime<Utc>) {
    let e = &f.event;
    let at = quota_of(ledger, f).unwrap_or_else(|| {
        ledger.codex.push(Quota {
            home: e.codex_home.clone(),
            ..Quota::default()
        });
        ledger.codex.len() - 1
    });
    let quota = &mut ledger.codex[at];
    if quota.account.is_none() {
        quota.account = f.account.clone();
    }
    // Older than the proof that Codex works, or seen before.
    if quota
        .usable_at
        .is_some_and(|u| e.started.unwrap_or(e.ended) <= u)
        || quota.refused.contains(&e.id)
    {
        return;
    }
    quota.refused.push(e.id.clone());
    if quota.refused.len() > REMEMBERED {
        quota.refused.remove(0);
    }
    let first = quota.outage.is_none();
    let outage = quota.outage.get_or_insert_with(|| Outage {
        since: e.ended,
        last_failure: e.ended,
        model: e.model.clone(),
        resets_at: reset_time(error, e.ended),
        paused: Vec::new(),
    });
    if e.ended > outage.last_failure {
        outage.last_failure = e.ended;
        outage.model = e.model.clone();
        outage.resets_at = reset_time(error, e.ended);
    }
    let folder = e.cwd.trim_end_matches(['/', '\\']);
    let folder = folder.rsplit(['/', '\\']).next().unwrap_or("");
    if !folder.is_empty() && !outage.paused.iter().any(|p| p == folder) {
        outage.paused.push(folder.into());
    }
    let title = title(outage, f.limit, now);
    let (out, back) = keys(at);
    if first {
        retire(ledger, &back, "Codex is out of usage again", "", now);
        open_urgent(ledger, config, &out, title, now);
    } else if let Some(l) = ledger.by_key(&out) {
        l.title = title;
        l.last_activity = now;
    }
}

/// A completed request ends the outage when it surely began after the last refusal
/// ended, and drew on the same allowance: the refused model, or any model
/// whose session then shows room in the account's limit. The reset time alone
/// proves nothing.
fn completed(ledger: &mut Ledger, config: &Config, f: &Finding, now: DateTime<Utc>) {
    let e = &f.event;
    let Some(at) = quota_of(ledger, f) else {
        return;
    };
    let quota = &mut ledger.codex[at];
    let began = e
        .started
        .map(|s| s - Duration::seconds(START_DELAY_SEC as i64));
    let Some(outage) = quota.outage.take_if(|o| {
        began.is_some_and(|b| b > o.last_failure) && (e.model == o.model || f.has_room)
    }) else {
        return;
    };
    quota.usable_at = e.started;
    let (out, back) = keys(at);
    let over = format!("; over by {}", clock(e.ended, now));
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

/// How late a background `PreModelRequest` hook may record the start: Codex
/// stops the hook after this long.
const START_DELAY_SEC: u64 = 5;

/// The hook entries `setup --codex` installs. Codex waits for the second one,
/// because it stops background hooks when it exits, and `codex exec` exits
/// right after a refusal.
pub const HOOKS: &[Hook] = &[
    Hook {
        event: "PreModelRequest",
        matcher: None,
        verb: "codex",
        timeout: START_DELAY_SEC,
        background: true,
    },
    Hook {
        event: "PostModelRequest",
        matcher: None,
        verb: "codex",
        timeout: 5,
        background: false,
    },
];

/// `CODEX_HOME`, else `~/.codex`.
pub fn home() -> Option<PathBuf> {
    let set = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    set("CODEX_HOME").map(PathBuf::from).or_else(|| {
        let home = set("USERPROFILE").or_else(|| set("HOME"))?;
        Some(PathBuf::from(home).join(".codex"))
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine;
    use crate::ledger::tests::{t, temp_root};
    use crate::ledger::Store;
    use crate::tools;
    use serde_json::json;

    const OTHER: [&str; 6] = [
        "Selected model is at capacity. Please try a different model.",
        "exceeded retry limit, last status: 429 Too Many Requests",
        "stream disconnected before completion: usage limit",
        "Quota exceeded. Check your plan and billing details.",
        "You\u{2019}ve hit your usage limit for Some-Model. Switch to another model now, or try again later.",
        "unexpected status 401 Unauthorized",
    ];
    const NO_RESET: &str = "You\u{2019}ve hit your usage limit. Try again later.";
    const OUT: &str = "Codex is out of usage";
    const BACK: &str = "Codex is usable again";

    fn config() -> Config {
        Config {
            user: "pat".into(),
            main_agent: "main".into(),
            ..Config::default()
        }
    }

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

    /// Codex requests against one attention root.
    struct Sim {
        store: Store,
        home: PathBuf,
        transcript: String,
        model: &'static str,
        cwd: &'static str,
    }

    impl Sim {
        fn new() -> Sim {
            let store = Store::new(temp_root("codex"));
            let transcript = session(store.root(), "a", "openai", Some("acct-1"));
            Sim {
                store,
                home: "/home/pat/.codex".into(),
                transcript,
                model: "m1",
                cwd: "/w/alpha",
            }
        }

        fn hook(&self, event: &str, id: &str, status: &str, error: Option<&str>, at: i64) {
            let input = json!({ "hook_event_name": event, "request_id": id, "attempt_number": 1,
                "status": status, "error": error, "model": self.model, "cwd": self.cwd,
                "transcript_path": self.transcript });
            on_hook(self.store.root(), &self.home, &input, min(at)).unwrap();
        }

        fn start(&self, id: &str, at: i64) {
            self.hook("PreModelRequest", id, "", None, at);
        }

        fn refuse(&self, id: &str, at: i64) {
            let error = limit_error(min(120), min(at));
            self.hook("PostModelRequest", id, "failed", Some(&error), at);
        }

        fn complete(&self, id: &str, at: i64) {
            self.hook("PostModelRequest", id, "completed", None, at);
        }

        /// One tick with this sender result; the messages it sent.
        fn tick_with(&self, at: i64, result: Result<(), String>) -> Vec<String> {
            let mut sent = Vec::new();
            let mut send = |to: &str, _: Option<&str>, text: &str| {
                assert_eq!(to, "main");
                sent.push(text.to_string());
                result.clone()
            };
            let mut orca = |_: &[&str]| Err("no orca".to_string());
            let c = config();
            engine::tick(&self.store, &c, &mut orca, &mut send, min(at), false).unwrap();
            sent
        }

        fn tick(&self, at: i64) -> Vec<String> {
            self.tick_with(at, Ok(()))
        }

        fn out(&self) -> bool {
            let ledger = self.store.read().unwrap();
            ledger.codex.iter().any(|q| q.outage.is_some())
        }

        fn titles(&self) -> Vec<String> {
            let ledger = self.store.read().unwrap();
            ledger.loops.iter().map(|l| l.title.clone()).collect()
        }

        fn report(&self) -> String {
            let args = json!({});
            tools::call(
                &self.store,
                &config(),
                "new_since_last_report",
                &args,
                min(999),
            )
            .unwrap()
        }
    }

    fn session(dir: &Path, name: &str, provider: &str, account: Option<&str>) -> String {
        let path = dir.join(format!("{name}.jsonl"));
        let meta = json!({ "type": "session_meta",
            "payload": { "model_provider": provider, "creator_account_id": account } });
        fs::write(&path, format!("{meta}\n")).unwrap();
        path.to_str().unwrap().into()
    }

    fn reading(path: &str, at: i64, limit_id: &str, used: f64) {
        let line = json!({ "timestamp": min(at).to_rfc3339(), "payload": { "type": "token_count",
            "rate_limits": { "limit_id": limit_id, "secondary": null, "primary": {
                "used_percent": used, "window_minutes": 300, "resets_at": min(120).timestamp() } } } });
        let text = fs::read_to_string(path).unwrap();
        fs::write(path, format!("{text}{line}\n")).unwrap();
    }

    #[test]
    fn one_alert_per_outage_and_one_recovery_line() {
        let mut s = Sim::new();
        s.refuse("r1", 0);
        s.cwd = "C:\\w\\beta";
        s.refuse("r2", 0);
        let sent = s.tick(0);
        assert_eq!(sent.len(), 1);
        assert!(sent[0].starts_with("Attention URGENT: 1 item(s)"));
        let line = format!(
            "{OUT}: probably the 5-hour limit, resets {}; paused: alpha, beta",
            clock(min(120), min(0))
        );
        assert!(sent[0].contains(&line), "{}", sent[0]);
        // The main agent tells the user and closes the item; still one outage.
        let id = s.store.read().unwrap().loops[0].id.clone();
        let args = json!({ "id": id, "evidence": "told the user" });
        tools::call(&s.store, &config(), "close_loop", &args, min(1)).unwrap();
        for n in 2..10 {
            s.refuse(&format!("again{n}"), n);
            assert!(s.tick(n).is_empty());
        }
        s.start("ok1", 121);
        s.complete("ok1", 122);
        s.start("ok2", 122);
        s.complete("ok2", 123);
        let sent = s.tick(123);
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("1 item(s)") && sent[0].contains(BACK));
        assert!(s.tick(200).is_empty());
        // A later limit is a new outage. Nothing is left behind once it ends.
        s.refuse("r3", 300);
        assert_eq!(s.tick(300).len(), 1);
        s.start("ok3", 301);
        s.complete("ok3", 302);
        assert_eq!(s.tick(302).len(), 1);
        assert_eq!(s.titles().len(), 4);
        let dir = s.store.root().join("codex");
        assert!(!dir.join("outage").exists());
        assert_eq!(fs::read_dir(dir.join("events")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(dir.join("start")).unwrap().count(), 0);
    }

    #[test]
    fn other_errors_and_events_record_nothing() {
        let s = Sim::new();
        for (n, error) in OTHER.iter().enumerate() {
            s.hook(
                "PostModelRequest",
                &format!("o{n}"),
                "failed",
                Some(error),
                0,
            );
        }
        s.complete("fine", 0);
        s.hook("PostModelRequest", "c", "cancelled", None, 0);
        s.hook("Stop", "s", "failed", Some(NO_RESET), 0);
        assert!(!s.store.root().join("codex").join("events").exists());
        assert!(s.tick(0).is_empty() && s.titles().is_empty());
    }

    #[test]
    fn a_held_ledger_lock_neither_delays_the_hook_nor_loses_the_event() {
        let s = Sim::new();
        fs::write(s.store.root().join("loops.lock"), "").unwrap();
        let began = std::time::Instant::now();
        s.start("r1", 0);
        s.refuse("r1", 0);
        s.start("ok1", 1);
        s.complete("ok1", 2);
        assert!(began.elapsed() < StdDuration::from_secs(1));
        fs::remove_file(s.store.root().join("loops.lock")).unwrap();
        let sent = s.tick(3);
        assert!(sent[0].contains(OUT) && sent[0].contains(BACK));
    }

    #[test]
    fn a_request_already_running_at_the_refusal_never_ends_the_outage() {
        let mut s = Sim::new();
        s.start("old", -5);
        s.start("old-other", -5);
        s.start("r1", 0);
        s.refuse("r1", 0);
        s.tick(0);
        // Not even after the reset, and not on another model.
        s.complete("old", 122);
        s.model = "m2";
        reading(&s.transcript, 121, "other", 1.0);
        s.complete("old-other", 122);
        // Nor does one whose start was never seen.
        s.complete("unseen", 123);
        assert!(s.tick(123).is_empty() && s.out());
        s.refuse("r2", 124);
        assert!(s.tick(124).is_empty(), "still the same outage");
        assert_eq!(s.titles().len(), 1);
    }

    #[test]
    fn a_start_recorded_right_after_a_refusal_proves_nothing() {
        // The background hook may have recorded a request begun before it.
        let s = Sim::new();
        s.refuse("r1", 0);
        let after = |sec| min(0) + Duration::seconds(sec);
        for (id, sec, ends) in [("near", 5, false), ("clear", 6, true)] {
            let input = json!({ "hook_event_name": "PreModelRequest", "request_id": id, "attempt_number": 1 });
            on_hook(s.store.root(), &s.home, &input, after(sec)).unwrap();
            s.complete(id, 1);
            s.tick(1);
            assert_eq!(!s.out(), ends, "{id}");
        }
    }

    #[test]
    fn a_start_recorded_after_the_request_ended_still_counts() {
        let s = Sim::new();
        s.refuse("r1", 0);
        s.complete("quick", 1);
        s.start("quick", 1);
        assert!(s.tick(1)[0].contains(BACK) && !s.out());
        let starts = s.store.root().join("codex").join("start");
        assert_eq!(fs::read_dir(starts).unwrap().count(), 0);
    }

    #[test]
    fn builds_without_request_ids_lose_no_event() {
        let s = Sim::new();
        let hook = |event: &str, turn: &str, status: &str, error: Option<&str>, at: i64| {
            let input = json!({ "hook_event_name": event, "session_id": "s", "turn_id": turn,
                "status": status, "error": error, "model": "m1", "cwd": "/w/alpha",
                "transcript_path": s.transcript });
            on_hook(s.store.root(), &s.home, &input, min(at)).unwrap();
        };
        // The same turn is refused, then works, before any tick.
        hook("PreModelRequest", "t1", "", None, 0);
        hook("PostModelRequest", "t1", "failed", Some(NO_RESET), 1);
        hook("PreModelRequest", "t1", "", None, 2);
        hook("PostModelRequest", "t1", "completed", None, 3);
        let sent = s.tick(4);
        assert!(sent[0].contains(OUT) && sent[0].contains(BACK));
    }

    #[test]
    fn a_fresh_request_ends_the_outage_without_a_reset_time() {
        // Same session and turn as the refusal: only the request is new.
        let s = Sim::new();
        s.hook("PostModelRequest", "r1", "failed", Some(NO_RESET), 0);
        s.tick(0);
        s.start("ok1", 1);
        s.complete("ok1", 2);
        assert!(s.tick(2)[0].contains(BACK) && !s.out());
    }

    #[test]
    fn interleaved_and_late_events_are_ordered_by_their_own_times() {
        let s = Sim::new();
        s.refuse("r1", 0);
        s.tick(0);
        // Began after the first refusal, but a later refusal ended meanwhile.
        s.start("mid", 1);
        s.refuse("r2", 5);
        s.complete("mid", 9);
        s.tick(9);
        assert!(s.out());
        s.start("late", 9);
        s.start("ok1", 10);
        s.complete("ok1", 11);
        assert!(s.tick(11)[0].contains(BACK));
        // A refusal that began before the proof, and a replayed one.
        s.refuse("late", 12);
        s.refuse("r2", 13);
        assert!(s.tick(13).is_empty() && !s.out());
        // An older refusal does not move the outage back in time.
        s.start("r3", 20);
        s.refuse("r3", 30);
        s.tick(30);
        s.start("ok2", 25);
        s.start("r4", 21);
        s.refuse("r4", 22);
        s.complete("ok2", 31);
        s.tick(31);
        assert!(s.out());
    }

    #[test]
    fn events_read_twice_change_nothing() {
        let s = Sim::new();
        s.refuse("r1", 0);
        s.start("ok1", 1);
        s.complete("ok1", 2);
        let intake = read(s.store.root());
        for _ in 0..2 {
            s.store
                .with(|l| apply(l, &config(), &intake, min(3)))
                .unwrap();
        }
        assert_eq!(s.titles().len(), 2);
        assert!(!s.out());
    }

    #[test]
    fn another_model_counts_only_with_room_in_the_account_limit() {
        let mut s = Sim::new();
        s.refuse("r1", 0);
        s.model = "m2";
        let try_with = |n: i64, limit_id: &str, used: f64| {
            let id = format!("ok{n}");
            s.start(&id, n);
            reading(&s.transcript, n + 1, limit_id, used);
            s.complete(&id, n + 1);
            s.tick(n + 1);
            s.out()
        };
        assert!(try_with(130, "reserve", 5.0), "its own allowance");
        assert!(try_with(140, "codex", 100.0), "still used up");
        assert!(!try_with(150, "codex", 3.0));
    }

    #[test]
    fn homes_accounts_and_providers_are_kept_apart() {
        let mut s = Sim::new();
        let root = s.store.root().to_path_buf();
        // Another provider can send the same words about its own quota.
        let mine = s.transcript.clone();
        s.transcript = session(&root, "p", "gateway", None);
        s.refuse("p1", 0);
        assert!(s.tick(0).is_empty());
        s.transcript = mine.clone();
        s.refuse("r1", 1);
        s.tick(1);
        // Success elsewhere is no proof.
        s.transcript = session(&root, "b", "openai", Some("acct-2"));
        s.start("b1", 2);
        s.complete("b1", 3);
        s.transcript = session(&root, "g", "gateway", Some("acct-1"));
        s.start("g1", 2);
        s.complete("g1", 3);
        s.transcript = mine.clone();
        s.home = "/other/.codex".into();
        s.start("h1", 2);
        s.complete("h1", 3);
        assert!(s.tick(3).is_empty() && s.out());
        // The other home has an outage of its own.
        s.refuse("h2", 4);
        assert_eq!(s.tick(4).len(), 1);
        // A session that does not name its account shares the home's outage.
        s.home = "/home/pat/.codex".into();
        s.transcript = session(&root, "n", "openai", None);
        s.refuse("n1", 5);
        assert!(s.tick(5).is_empty());
        s.start("n2", 6);
        s.complete("n2", 7);
        assert!(s.tick(7)[0].contains(BACK));
        assert!(s.out(), "the other home is still out");
    }

    #[test]
    fn every_change_between_ticks_is_told() {
        let s = Sim::new();
        s.refuse("r1", 0);
        s.start("ok1", 1);
        s.complete("ok1", 2);
        s.start("r2", 3);
        s.refuse("r2", 4);
        // The first send fails: all three stay for the report and the retry.
        let lost = s.tick_with(5, Err("down".into()));
        for told in [&lost[0], &s.report(), &s.tick(6)[0]] {
            assert_eq!(told.matches(OUT).count(), 2, "{told}");
            assert_eq!(told.matches(BACK).count(), 1, "{told}");
            assert!(told.contains("; over by"));
        }
        assert!(s.tick(7).is_empty());
    }

    #[test]
    fn an_outage_whose_alert_failed_is_still_told_after_recovery() {
        let s = Sim::new();
        s.refuse("r1", 0);
        s.tick_with(0, Err("timed out".into()));
        s.start("ok1", 1);
        s.complete("ok1", 2);
        let sent = s.tick(2);
        assert!(sent[0].contains("2 item(s)"), "{}", sent[0]);
        assert!(sent[0].contains(OUT) && sent[0].contains(BACK));
        // The failed send may have arrived, so the retry says so, once.
        let again = "Sent before without confirmation: skip it if you already handled att-1";
        assert!(sent[0].contains(again));
        assert_eq!(sent[0].matches("without confirmation").count(), 1);
        // Delivered loops of a finished state close; the last one stays.
        assert!(s.report().contains(BACK));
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
        // The session's own reading settles it: here the weekly limit ends soon.
        let lines = [
            json!({ "payload": { "rate_limits": {
                "primary": { "window_minutes": 300, "resets_at": now.timestamp() + 60 },
                "secondary": { "window_minutes": 10080, "resets_at": soon.timestamp() + 44 } } } }),
            json!({ "payload": { "rate_limits": { "primary": null, "secondary": null } } }),
        ];
        assert_eq!(limit_name(&lines, Some(soon), now), "weekly limit");
    }
}
