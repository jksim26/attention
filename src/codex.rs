//! Sensor 2c: the Codex `PostModelRequest` hook. Codex runs it after every
//! model request, with the request's `status` and `error`. The first request
//! refused by the account's usage limit opens one urgent loop; the first one
//! that proves Codex works again opens one more. No polling.

use std::path::PathBuf;

use chrono::{DateTime, Duration, Local, NaiveDateTime, NaiveTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::claude::{self, Hook};
use crate::config::Config;
use crate::ledger::{Ledger, Loop, Store};

const OUT_KEY: &str = "codex:out";
const BACK_KEY: &str = "codex:back";
/// How many folders a title names.
const NAMED: usize = 3;

/// A running outage. Kept beside the loops, not in one: the main agent may
/// close the loop once the user knows, and that must not re-arm the alert.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Outage {
    pub since: DateTime<Utc>,
    pub last_failure: DateTime<Utc>,
    /// The model refused last.
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<DateTime<Utc>>,
    /// Folders whose Codex requests were refused.
    #[serde(default)]
    pub paused: Vec<String>,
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
    transcript: Option<&str>,
    reset: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> &'static str {
    let Some(reset) = reset else {
        return "usage limit";
    };
    let window = transcript.and_then(|path| {
        claude::tail_lines(path).iter().rev().find_map(|line| {
            let limits = &line["payload"]["rate_limits"];
            ["primary", "secondary"].iter().find_map(|w| {
                let w = &limits[w];
                (w["resets_at"].as_i64()?.div_euclid(60) == reset.timestamp().div_euclid(60))
                    .then(|| w["window_minutes"].as_i64())?
            })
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

/// When the turn started: Codex turn ids are UUIDv7, whose first 48 bits are
/// milliseconds. `None` for any other id.
fn turn_start(turn_id: &str) -> Option<DateTime<Utc>> {
    let hex = turn_id.replace('-', "");
    if hex.len() != 32 || hex.as_bytes()[12] != b'7' {
        return None;
    }
    let ms = i64::from_str_radix(hex.get(..12)?, 16).ok()?;
    Utc.timestamp_millis_opt(ms).single()
}

/// Whether a completed request proves the outage is over: any after the reset
/// time; before it, only the refused model in a turn begun after the last
/// refusal. A request already running when the limit hit, or a model with its
/// own allowance, still completes during an outage.
fn proves_usable(outage: &Outage, input: &Value, now: DateTime<Utc>) -> bool {
    // The error cuts the reset time to the minute.
    let reset = outage
        .resets_at
        .is_some_and(|r| now >= r + Duration::minutes(1));
    reset
        || (input["model"] == outage.model.as_str()
            && turn_start(input["turn_id"].as_str().unwrap_or(""))
                .is_some_and(|t| t > outage.last_failure))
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

/// `attention hook codex`.
pub fn on_model_request(
    store: &Store,
    config: &Config,
    input: &Value,
    now: DateTime<Utc>,
) -> Result<(), String> {
    if input["hook_event_name"] != "PostModelRequest" {
        return Ok(());
    }
    let error = input["error"].as_str().unwrap_or("");
    match input["status"].as_str() {
        Some("failed") if is_usage_limit(error) => {
            let resets_at = reset_time(error, now);
            let limit = limit_name(input["transcript_path"].as_str(), resets_at, now);
            store.with(|ledger| refused(ledger, config, input, resets_at, limit, now))
        }
        Some("completed") => {
            // Nearly every request ends here, so the lock is taken only in an outage.
            let over = |l: &Ledger| {
                l.codex_outage
                    .as_ref()
                    .is_some_and(|o| proves_usable(o, input, now))
            };
            if !over(&store.read()?) {
                return Ok(());
            }
            store.with(|ledger| {
                if over(ledger) {
                    usable_again(ledger, config, now);
                }
            })
        }
        _ => Ok(()),
    }
}

fn refused(
    ledger: &mut Ledger,
    config: &Config,
    input: &Value,
    resets_at: Option<DateTime<Utc>>,
    limit: &str,
    now: DateTime<Utc>,
) {
    let first = ledger.codex_outage.is_none();
    let outage = ledger.codex_outage.get_or_insert_with(|| Outage {
        since: now,
        last_failure: now,
        model: String::new(),
        resets_at: None,
        paused: Vec::new(),
    });
    outage.last_failure = now;
    outage.model = input["model"].as_str().unwrap_or("").into();
    outage.resets_at = resets_at;
    let folder = input["cwd"]
        .as_str()
        .and_then(|c| c.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next())
        .filter(|f| !f.is_empty());
    if let Some(f) = folder.filter(|f| !outage.paused.iter().any(|p| p == f)) {
        outage.paused.push(f.into());
    }
    let title = title(outage, limit, now);
    if first {
        if let Some(l) = ledger.by_key(BACK_KEY) {
            l.close("Codex is out of usage again", now);
        }
        open_urgent(ledger, config, OUT_KEY, title, now);
    } else if let Some(l) = ledger.by_key(OUT_KEY) {
        l.title = title;
        l.last_activity = now;
    }
}

/// The recovery loop stays open until the main agent closes it, so an outage
/// whose wakes were lost still shows in the next morning report.
fn usable_again(ledger: &mut Ledger, config: &Config, now: DateTime<Utc>) {
    let Some(outage) = ledger.codex_outage.take() else {
        return;
    };
    if let Some(l) = ledger.by_key(OUT_KEY) {
        l.close("a Codex request worked again", now);
    }
    let title = format!(
        "Codex is usable again (was out of usage since {})",
        clock(outage.since, now)
    );
    open_urgent(ledger, config, BACK_KEY, title, now);
}

/// The hook entry `setup --codex` installs.
pub const HOOKS: &[Hook] = &[Hook {
    event: "PostModelRequest",
    matcher: None,
    verb: "codex",
    // Longer than the 10 s a hook may wait for the ledger lock.
    timeout: 15,
}];

/// `hooks.json` in `CODEX_HOME`, else in `~/.codex`.
pub fn hooks_path() -> Option<PathBuf> {
    let set = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    let home = set("CODEX_HOME").map(PathBuf::from).or_else(|| {
        let home = set("USERPROFILE").or_else(|| set("HOME"))?;
        Some(PathBuf::from(home).join(".codex"))
    })?;
    Some(home.join("hooks.json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine;
    use crate::ledger::tests::{t, temp_root};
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

    fn turn(at: DateTime<Utc>) -> String {
        let hex = format!("{:012x}", at.timestamp_millis());
        format!("{}-{}-7000-8000-000000000000", &hex[..8], &hex[8..])
    }

    fn event(status: &str, error: Option<&str>, turn_at: DateTime<Utc>) -> Value {
        json!({ "hook_event_name": "PostModelRequest", "status": status, "error": error,
            "model": "m1", "turn_id": turn(turn_at), "cwd": "/w/project", "transcript_path": null })
    }

    /// One engine tick; the messages it would have sent.
    fn tick(store: &Store, now: DateTime<Utc>) -> Vec<String> {
        let mut sent = Vec::new();
        let mut send = |to: &str, _: Option<&str>, text: &str| {
            assert_eq!(to, "main");
            sent.push(text.to_string());
            Ok(())
        };
        let mut orca = |_: &[&str]| Err("no orca".to_string());
        engine::tick(store, &config(), &mut orca, &mut send, now, false).unwrap();
        sent
    }

    #[test]
    fn one_alert_per_outage_and_one_recovery_line() {
        let store = Store::new(temp_root("codex"));
        let c = config();
        let start = t("2026-12-21T02:00:00Z");
        let min = |n| start + Duration::minutes(n);
        let reset = min(120);
        let fail = |n: i64, folder: &str| {
            let mut e = event("failed", Some(&limit_error(reset, min(n))), min(n));
            e["cwd"] = json!(folder);
            on_model_request(&store, &c, &e, min(n)).unwrap();
        };
        fail(0, "/w/alpha");
        fail(0, "C:\\w\\beta");
        let sent = tick(&store, min(0));
        assert_eq!(sent.len(), 1);
        assert!(sent[0].starts_with("Attention URGENT: 1 item(s)"));
        let line = format!(
            "Codex is out of usage: probably the 5-hour limit, resets {}; paused: alpha, beta",
            clock(reset, start)
        );
        assert!(sent[0].contains(&line), "{}", sent[0]);
        // The main agent tells the user and closes the item; still one outage.
        let id = store.read().unwrap().loops[0].id.clone();
        let args = json!({ "id": id, "evidence": "told the user" });
        tools::call(&store, &c, "close_loop", &args, min(1)).unwrap();
        for n in 2..10 {
            fail(n, "/w/alpha");
            assert!(tick(&store, min(n)).is_empty());
        }
        // Requests that completed but prove nothing.
        let done = |turn_at, model: &str, now| {
            let mut e = event("completed", None, turn_at);
            e["model"] = json!(model);
            on_model_request(&store, &c, &e, now).unwrap();
        };
        done(min(-5), "m1", min(11));
        done(min(11), "reserve", min(11));
        assert!(tick(&store, min(11)).is_empty());
        // After the reset any request will do, and only the first one counts.
        done(min(119), "m2", min(122));
        done(min(122), "m1", min(123));
        let sent = tick(&store, min(123));
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("1 item(s)") && sent[0].contains("Codex is usable again"));
        assert!(tick(&store, min(200)).is_empty());
        // A later limit is a new outage.
        fail(300, "/w/alpha");
        assert_eq!(tick(&store, min(300)).len(), 1);
        assert_eq!(store.read().unwrap().loops.len(), 3);
    }

    #[test]
    fn bought_credits_end_the_outage_before_the_reset() {
        let store = Store::new(temp_root("codex-early"));
        let now = t("2026-12-21T02:00:00Z");
        let later = now + Duration::minutes(10);
        let error = limit_error(now + Duration::hours(4), now);
        on_model_request(&store, &config(), &event("failed", Some(&error), now), now).unwrap();
        on_model_request(&store, &config(), &event("completed", None, later), later).unwrap();
        assert_eq!(store.read().unwrap().codex_outage, None);
    }

    #[test]
    fn other_errors_and_events_write_nothing() {
        let store = Store::new(temp_root("codex-other"));
        let now = t("2026-12-21T02:00:00Z");
        for error in OTHER {
            on_model_request(&store, &config(), &event("failed", Some(error), now), now).unwrap();
        }
        on_model_request(&store, &config(), &event("completed", None, now), now).unwrap();
        on_model_request(&store, &config(), &event("cancelled", None, now), now).unwrap();
        let mut stop = event("failed", Some(&limit_error(now, now)), now);
        stop["hook_event_name"] = json!("Stop");
        on_model_request(&store, &config(), &stop, now).unwrap();
        assert!(!store.root().join("loops.json").exists());
        assert!(tick(&store, now).is_empty());
    }

    #[test]
    fn lost_wakes_still_reach_the_morning_report() {
        let store = Store::new(temp_root("codex-report"));
        let c = config();
        let now = t("2026-12-21T02:00:00Z");
        let report = || tools::call(&store, &c, "new_since_last_report", &json!({}), now).unwrap();
        let error = limit_error(now + Duration::hours(1), now);
        on_model_request(&store, &c, &event("failed", Some(&error), now), now).unwrap();
        assert!(report().contains("Codex is out of usage"));
        let later = now + Duration::hours(2);
        on_model_request(&store, &c, &event("completed", None, later), later).unwrap();
        assert!(report().contains("Codex is usable again (was out of usage since"));
    }

    #[test]
    fn names_the_limit_and_the_reset_time() {
        let now = t("2026-12-21T02:00:00Z");
        for reset in [now + Duration::minutes(3), now + Duration::days(4)] {
            assert_eq!(reset_time(&limit_error(reset, now), now), Some(reset));
        }
        let none = "You\u{2019}ve hit your usage limit. Try again later.";
        assert!(is_usage_limit(none));
        assert_eq!(reset_time(none, now), None);
        let soon = now + Duration::hours(3);
        assert_eq!(limit_name(None, None, now), "usage limit");
        assert_eq!(
            limit_name(None, Some(soon), now),
            "probably the 5-hour limit"
        );
        let days = Some(now + Duration::days(4));
        assert_eq!(limit_name(None, days, now), "weekly limit");
        // The session's own reading settles it: here the weekly limit ends soon.
        let path = temp_root("codex-window").join("rollout.jsonl");
        let reading = json!({ "payload": { "type": "token_count", "rate_limits": {
            "primary": { "window_minutes": 300, "resets_at": now.timestamp() + 60 },
            "secondary": { "window_minutes": 10080, "resets_at": soon.timestamp() + 44 } } } });
        let empty = json!({ "payload": { "rate_limits": { "primary": null, "secondary": null } } });
        std::fs::write(&path, format!("{reading}\n{empty}\n")).unwrap();
        assert_eq!(limit_name(path.to_str(), Some(soon), now), "weekly limit");
    }

    #[test]
    fn setup_adds_the_hook_beside_others_once() {
        let path = temp_root("codex-setup").join("hooks.json");
        std::fs::write(
            &path,
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"beep"}]}]}}"#,
        )
        .unwrap();
        let run = |root| claude::setup(&path, HOOKS, "/bin/attention", root, false).unwrap();
        run(" --root \"/data\"");
        assert!(run(" --root \"/data\"").ends_with("already installed"));
        assert!(run(" --root \"/other\"").contains("updated"));
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["hooks"]["Stop"][0]["hooks"][0]["command"], "beep");
        let ours = v["hooks"]["PostModelRequest"].as_array().unwrap();
        assert_eq!(ours.len(), 1);
        assert_eq!(
            ours[0]["hooks"][0]["command"],
            "/bin/attention hook codex --root \"/other\""
        );
    }
}
