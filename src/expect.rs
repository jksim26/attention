//! Expectation checks: configured rules ("this file exists", "this file is
//! fresh", "this file says X", "this command exits 0"), checked in plain code
//! outside the ledger lock. A rule failing past its grace opens a loop owned
//! by the rule's owner; the loop closes itself when the rule passes again.

use std::fs;
use std::path::Path;
use std::time::{Duration as StdDuration, SystemTime};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::engine::run_command;
use crate::ledger::{Ledger, Loop};

const DEFAULT_TIMEOUT_SEC: u64 = 30;
/// Upper bound for every minutes field: one year. Keeps minute arithmetic
/// far from overflow in `chrono::Duration` and `u64` seconds.
pub const MAX_MIN: i64 = 366 * 24 * 60;
/// Upper bound for a command check's `timeout_sec`: one hour.
pub const MAX_TIMEOUT_SEC: u64 = 3600;
/// The loop `rule` that marks an expectation loop.
pub const RULE: &str = "expectation";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expectation {
    pub id: String,
    pub title: String,
    /// An agent (stage 1 nudge first) or the user (straight to the main agent).
    pub owner: String,
    pub check: Check,
    /// Minutes a rule must keep failing before a loop opens.
    #[serde(default)]
    pub grace_min: i64,
    /// Minutes between checks; 0 checks every tick.
    #[serde(default)]
    pub check_every_min: i64,
    /// Skip the owner stage, batching and quiet hours, as any urgent loop.
    #[serde(default)]
    pub urgent: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Check {
    FileExists {
        path: String,
    },
    FileMaxAgeMin {
        path: String,
        max_age_min: i64,
    },
    /// `pattern` is a plain substring, not a regular expression.
    FileContains {
        path: String,
        pattern: String,
    },
    Command {
        argv: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_sec: Option<u64>,
    },
}

/// Per-rule state kept in `loops.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct State {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<DateTime<Utc>>,
    /// When the current run of failures began.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failing_since: Option<DateTime<Utc>>,
}

/// Reject rules that could never be checked, so a typo is caught at load.
pub fn validate(rules: &[Expectation]) -> Result<(), String> {
    let mut ids = std::collections::HashSet::new();
    for r in rules {
        let bad = |why: &str| Err(format!("expectation {:?}: {why}", r.id));
        if r.id.trim().is_empty() || r.id.chars().any(|c| c.is_whitespace()) {
            return bad("id must be non-empty with no spaces");
        }
        if !ids.insert(r.id.as_str()) {
            return bad("duplicate id");
        }
        if r.title.trim().is_empty() || r.owner.trim().is_empty() {
            return bad("needs a title and an owner");
        }
        if !(0..=MAX_MIN).contains(&r.grace_min) || !(0..=MAX_MIN).contains(&r.check_every_min) {
            return bad("grace_min and check_every_min must be 0 to 527040 (one year)");
        }
        match &r.check {
            Check::FileExists { path } | Check::FileMaxAgeMin { path, .. }
                if path.trim().is_empty() =>
            {
                return bad("empty path")
            }
            Check::FileMaxAgeMin { max_age_min, .. } if !(1..=MAX_MIN).contains(max_age_min) => {
                return bad("max_age_min must be 1 to 527040 (one year)")
            }
            Check::FileContains { path, pattern }
                if path.trim().is_empty() || pattern.is_empty() =>
            {
                return bad("file_contains needs a path and a pattern")
            }
            Check::Command { argv, timeout_sec } => {
                if argv.is_empty() || argv[0].trim().is_empty() {
                    return bad("empty argv");
                }
                if timeout_sec.is_some_and(|t| !(1..=MAX_TIMEOUT_SEC).contains(&t)) {
                    return bad("timeout_sec must be 1 to 3600");
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Run one check: `Ok` passes, `Err` says why it failed.
pub fn check(c: &Check, now: SystemTime) -> Result<(), String> {
    match c {
        Check::FileExists { path } => match Path::new(path).exists() {
            true => Ok(()),
            false => Err(format!("{path} does not exist")),
        },
        Check::FileMaxAgeMin { path, max_age_min } => {
            let modified = fs::metadata(path)
                .and_then(|m| m.modified())
                .map_err(|e| format!("{path}: {e}"))?;
            let age = now.duration_since(modified).unwrap_or_default();
            // Validated to 1..=MAX_MIN; saturate anyway rather than wrap.
            let limit = StdDuration::from_secs((*max_age_min).max(0) as u64).saturating_mul(60);
            match age <= limit {
                true => Ok(()),
                false => Err(format!(
                    "{path} is {} min old (max {max_age_min})",
                    age.as_secs() / 60
                )),
            }
        }
        Check::FileContains { path, pattern } => {
            let bytes = fs::read(path).map_err(|e| format!("{path}: {e}"))?;
            match String::from_utf8_lossy(&bytes).contains(pattern.as_str()) {
                true => Ok(()),
                false => Err(format!("{path} does not contain {pattern:?}")),
            }
        }
        Check::Command { argv, timeout_sec } => {
            let t = StdDuration::from_secs(timeout_sec.unwrap_or(DEFAULT_TIMEOUT_SEC));
            run_command(argv, t).map(|_| ())
        }
    }
}

/// Which rules are due a check, from a snapshot read without the lock.
pub fn due<'a>(config: &'a Config, ledger: &Ledger, now: DateTime<Utc>) -> Vec<&'a Expectation> {
    config
        .expectations
        .iter()
        .filter(|r| {
            ledger
                .expectations
                .get(&r.id)
                .and_then(|s| s.checked_at)
                .is_none_or(|at| now - at >= Duration::minutes(r.check_every_min))
        })
        .collect()
}

/// Check every due rule. Runs outside the ledger lock.
pub fn run_due(
    config: &Config,
    ledger: &Ledger,
    now: DateTime<Utc>,
) -> Vec<(String, Result<(), String>)> {
    due(config, ledger, now)
        .into_iter()
        .map(|r| (r.id.clone(), check(&r.check, SystemTime::now())))
        .collect()
}

pub fn key(id: &str) -> String {
    format!("expectation:{id}")
}

/// Fold check results into the ledger under the lock: open or refresh a loop
/// for a rule failing past its grace, close it when the rule passes again or
/// leaves the config. Returns what changed.
pub fn apply(
    ledger: &mut Ledger,
    config: &Config,
    results: &[(String, Result<(), String>)],
    now: DateTime<Utc>,
) -> Vec<String> {
    let mut out = Vec::new();
    for (id, result) in results {
        let Some(rule) = config.expectations.iter().find(|r| &r.id == id) else {
            continue;
        };
        let k = key(id);
        let state = ledger.expectations.entry(id.clone()).or_default();
        state.checked_at = Some(now);
        match result {
            Ok(()) => {
                state.failing_since = None;
                if let Some(l) = ledger.by_key(&k) {
                    l.close("expectation passed again", now);
                    out.push(format!("closed {} ({k} passed again)", l.id));
                }
            }
            Err(why) => {
                let since = *state.failing_since.get_or_insert(now);
                let opens_at = since + Duration::minutes(rule.grace_min);
                if now < opens_at {
                    out.push(format!("{k} failing, in grace: {why}"));
                    continue;
                }
                let title = format!("{} (expectation {id} failing: {why})", rule.title);
                if ledger.by_key(&k).is_none() {
                    let lid = ledger.new_id();
                    let mut l = Loop::new(lid, "task", &title, &rule.owner, now);
                    l.key = Some(k.clone());
                    l.origin = "sensor".into();
                    l.rule = Some(RULE.into());
                    l.source = k.clone();
                    l.expected_state = "the expectation passes again".into();
                    l.due = Some(opens_at);
                    out.push(format!("opened {} ({k}: {why})", l.id));
                    ledger.loops.push(l);
                }
                // Refresh: the latest reason and rule fields; the episode stays.
                let l = ledger.by_key(&k).expect("just made");
                l.title = title;
                l.owner = rule.owner.clone();
                l.urgent = rule.urgent;
                l.last_activity = now;
            }
        }
    }
    for l in ledger.loops.iter_mut().filter(|l| l.is_open()) {
        let Some(id) = l
            .key
            .as_deref()
            .and_then(|k| k.strip_prefix("expectation:"))
            .map(String::from)
        else {
            continue;
        };
        if !config.expectations.iter().any(|r| r.id == id) {
            l.close("expectation removed from config", now);
            out.push(format!("closed {} (expectation:{id} removed)", l.id));
        }
    }
    ledger
        .expectations
        .retain(|id, _| config.expectations.iter().any(|r| &r.id == id));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::tests::{t, temp_root};

    fn rule(id: &str, owner: &str, check: Check) -> Expectation {
        Expectation {
            id: id.into(),
            title: format!("rule {id}"),
            owner: owner.into(),
            check,
            grace_min: 0,
            check_every_min: 0,
            urgent: false,
        }
    }

    fn exists(path: &Path) -> Check {
        Check::FileExists {
            path: path.to_string_lossy().into(),
        }
    }

    fn shell(script: &str) -> Vec<String> {
        if cfg!(windows) {
            vec!["cmd".into(), "/C".into(), script.into()]
        } else {
            vec!["sh".into(), "-c".into(), script.into()]
        }
    }

    #[test]
    fn file_exists_and_contains() {
        let root = temp_root("expect-file");
        let f = root.join("status.txt");
        let now = SystemTime::now();
        assert!(check(&exists(&f), now)
            .unwrap_err()
            .contains("does not exist"));
        let contains = Check::FileContains {
            path: f.to_string_lossy().into(),
            pattern: "state: ok".into(),
        };
        assert!(check(&contains, now).is_err(), "missing file fails");
        fs::write(&f, "state: degraded\n").unwrap();
        assert!(check(&exists(&f), now).is_ok());
        assert!(check(&contains, now)
            .unwrap_err()
            .contains("does not contain"));
        fs::write(&f, "x\nstate: ok\n").unwrap();
        assert!(check(&contains, now).is_ok());
    }

    #[test]
    fn file_max_age() {
        let root = temp_root("expect-age");
        let f = root.join("heartbeat");
        let c = Check::FileMaxAgeMin {
            path: f.to_string_lossy().into(),
            max_age_min: 10,
        };
        assert!(check(&c, SystemTime::now()).is_err(), "missing file fails");
        fs::write(&f, "").unwrap();
        assert!(check(&c, SystemTime::now()).is_ok());
        let later = SystemTime::now() + StdDuration::from_secs(11 * 60);
        assert!(check(&c, later).unwrap_err().contains("min old (max 10)"));
        let past = SystemTime::now() - StdDuration::from_secs(60);
        assert!(check(&c, past).is_ok(), "a file newer than now is fresh");
    }

    #[test]
    fn command_exit_code_and_timeout() {
        let ok = Check::Command {
            argv: shell("exit 0"),
            timeout_sec: None,
        };
        let fail = Check::Command {
            argv: shell("exit 4"),
            timeout_sec: None,
        };
        let missing = Check::Command {
            argv: vec!["attention-no-such-program-xyz".into()],
            timeout_sec: None,
        };
        let now = SystemTime::now();
        assert!(check(&ok, now).is_ok());
        assert!(check(&fail, now).is_err());
        assert!(check(&missing, now).is_err());
        let slow = Check::Command {
            argv: if cfg!(windows) {
                vec![
                    "powershell".into(),
                    "-NoProfile".into(),
                    "-Command".into(),
                    "Start-Sleep -Seconds 5".into(),
                ]
            } else {
                shell("sleep 5")
            },
            timeout_sec: Some(1),
        };
        assert!(check(&slow, now).unwrap_err().contains("timed out"));
    }

    #[test]
    fn config_parses_every_check_and_rejects_malformed_rules() {
        let c = Config::from_json(
            r#"{"expectations":[
            {"id":"a","title":"A","owner":"builder","check":{"type":"file_exists","path":"/x"}},
            {"id":"b","title":"B","owner":"user","grace_min":5,"check_every_min":10,"urgent":true,
             "check":{"type":"file_max_age_min","path":"/x","max_age_min":60}},
            {"id":"c","title":"C","owner":"builder","check":{"type":"file_contains","path":"/x","pattern":"ok"}},
            {"id":"d","title":"D","owner":"builder","check":{"type":"command","argv":["true"],"timeout_sec":5}}]}"#,
        )
        .unwrap();
        assert_eq!(c.expectations.len(), 4);
        assert_eq!(
            (c.expectations[1].grace_min, c.expectations[1].urgent),
            (5, true)
        );
        let bad = [
            // unknown check type, unknown field, missing field
            r#"{"id":"a","title":"A","owner":"o","check":{"type":"url_up","path":"/x"}}"#,
            r#"{"id":"a","title":"A","owner":"o","check":{"type":"file_exists","path":"/x","extra":1}}"#,
            r#"{"id":"a","title":"A","owner":"o","check":{"type":"file_max_age_min","path":"/x"}}"#,
            r#"{"id":"a","title":"A","owner":"o","colour":"red","check":{"type":"file_exists","path":"/x"}}"#,
            // empty or spaced id, empty owner, empty path or pattern or argv
            r#"{"id":"","title":"A","owner":"o","check":{"type":"file_exists","path":"/x"}}"#,
            r#"{"id":"a b","title":"A","owner":"o","check":{"type":"file_exists","path":"/x"}}"#,
            r#"{"id":"a","title":"A","owner":" ","check":{"type":"file_exists","path":"/x"}}"#,
            r#"{"id":"a","title":"A","owner":"o","check":{"type":"file_exists","path":""}}"#,
            r#"{"id":"a","title":"A","owner":"o","check":{"type":"file_contains","path":"/x","pattern":""}}"#,
            r#"{"id":"a","title":"A","owner":"o","check":{"type":"command","argv":[]}}"#,
            r#"{"id":"a","title":"A","owner":"o","check":{"type":"command","argv":["x"],"timeout_sec":0}}"#,
            r#"{"id":"a","title":"A","owner":"o","check":{"type":"file_max_age_min","path":"/x","max_age_min":0}}"#,
            r#"{"id":"a","title":"A","owner":"o","grace_min":-1,"check":{"type":"file_exists","path":"/x"}}"#,
        ];
        for b in bad {
            let text = format!(r#"{{"expectations":[{b}]}}"#);
            assert!(Config::from_json(&text).is_err(), "accepted: {b}");
        }
        // Extreme values are refused cleanly instead of overflowing later.
        let big = [
            r#"{"id":"a","title":"A","owner":"o","grace_min":9223372036854775807,"check":{"type":"file_exists","path":"/x"}}"#,
            r#"{"id":"a","title":"A","owner":"o","check_every_min":527041,"check":{"type":"file_exists","path":"/x"}}"#,
            r#"{"id":"a","title":"A","owner":"o","check":{"type":"file_max_age_min","path":"/x","max_age_min":9223372036854775807}}"#,
            r#"{"id":"a","title":"A","owner":"o","check":{"type":"file_max_age_min","path":"/x","max_age_min":527041}}"#,
            r#"{"id":"a","title":"A","owner":"o","check":{"type":"command","argv":["x"],"timeout_sec":18446744073709551615}}"#,
            r#"{"id":"a","title":"A","owner":"o","check":{"type":"command","argv":["x"],"timeout_sec":3601}}"#,
        ];
        for b in big {
            let text = format!(r#"{{"expectations":[{b}]}}"#);
            let e = Config::from_json(&text).unwrap_err();
            assert!(e.contains("must be"), "{b}: {e}");
        }
        let edge = format!(
            r#"{{"expectations":[{{"id":"a","title":"A","owner":"o","grace_min":{m},"check_every_min":{m},
            "check":{{"type":"file_max_age_min","path":"/x","max_age_min":{m}}}}},
            {{"id":"b","title":"B","owner":"o","check":{{"type":"command","argv":["x"],"timeout_sec":3600}}}}]}}"#,
            m = MAX_MIN
        );
        let c = Config::from_json(&edge).unwrap();
        // The largest accepted values do their arithmetic without panicking.
        let t0 = t("2026-12-21T02:00:00Z");
        let mut ledger = Ledger::default();
        apply(&mut ledger, &c, &[fail("a")], t0);
        assert!(due(&c, &ledger, t0).iter().all(|r| r.id != "a"));
        assert!(ledger.loops.is_empty(), "a year of grace");
        let root = temp_root("expect-edge");
        let f = root.join("f");
        fs::write(&f, "").unwrap();
        let far = Check::FileMaxAgeMin {
            path: f.to_string_lossy().into(),
            max_age_min: MAX_MIN,
        };
        assert!(check(&far, SystemTime::now()).is_ok());
        let dup = r#"{"expectations":[
            {"id":"a","title":"A","owner":"o","check":{"type":"file_exists","path":"/x"}},
            {"id":"a","title":"B","owner":"o","check":{"type":"file_exists","path":"/y"}}]}"#;
        assert!(Config::from_json(dup).unwrap_err().contains("duplicate"));
    }

    fn cfg(rules: Vec<Expectation>) -> Config {
        Config {
            expectations: rules,
            ..Config::default()
        }
    }

    fn fail(id: &str) -> (String, Result<(), String>) {
        (id.into(), Err("broken".into()))
    }

    fn pass(id: &str) -> (String, Result<(), String>) {
        (id.into(), Ok(()))
    }

    #[test]
    fn grace_then_open_refresh_and_close_when_passing_again() {
        let mut r = rule("x", "builder", exists(Path::new("/nope")));
        r.grace_min = 10;
        let c = cfg(vec![r]);
        let mut ledger = Ledger::default();
        let t0 = t("2026-12-21T02:00:00Z");
        let out = apply(&mut ledger, &c, &[fail("x")], t0);
        assert!(ledger.loops.is_empty() && out[0].contains("in grace"));
        apply(&mut ledger, &c, &[fail("x")], t0 + Duration::minutes(9));
        assert!(ledger.loops.is_empty());
        let out = apply(&mut ledger, &c, &[fail("x")], t0 + Duration::minutes(10));
        assert!(out[0].starts_with("opened att-1"), "{out:?}");
        let l = &ledger.loops[0];
        assert_eq!(l.key.as_deref(), Some("expectation:x"));
        assert_eq!((l.owner.as_str(), l.origin.as_str()), ("builder", "sensor"));
        assert_eq!(l.due, Some(t0 + Duration::minutes(10)));
        assert!(l.title.contains("rule x") && l.title.contains("broken"));
        // Still failing: the same loop and episode, no duplicate.
        let episode = l.created;
        apply(&mut ledger, &c, &[fail("x")], t0 + Duration::minutes(30));
        assert_eq!(ledger.loops.len(), 1);
        assert_eq!(ledger.loops[0].created, episode);
        // Passing again closes it with plain-code evidence.
        let out = apply(&mut ledger, &c, &[pass("x")], t0 + Duration::minutes(40));
        assert!(out[0].contains("passed again"));
        let l = &ledger.loops[0];
        assert!(!l.is_open());
        assert_eq!(
            l.close_evidence.as_deref(),
            Some("expectation passed again")
        );
        assert_eq!(ledger.expectations["x"].failing_since, None);
        // A new failure starts a new grace and then a new loop.
        apply(&mut ledger, &c, &[fail("x")], t0 + Duration::minutes(50));
        assert_eq!(ledger.loops.len(), 1);
        apply(&mut ledger, &c, &[fail("x")], t0 + Duration::minutes(60));
        assert_eq!(ledger.loops.len(), 2);
        assert!(ledger.loops[1].is_open());
    }

    #[test]
    fn a_brief_failure_inside_grace_opens_nothing() {
        let mut r = rule("x", "builder", exists(Path::new("/nope")));
        r.grace_min = 10;
        let c = cfg(vec![r]);
        let mut ledger = Ledger::default();
        let t0 = t("2026-12-21T02:00:00Z");
        apply(&mut ledger, &c, &[fail("x")], t0);
        apply(&mut ledger, &c, &[pass("x")], t0 + Duration::minutes(5));
        apply(&mut ledger, &c, &[fail("x")], t0 + Duration::minutes(12));
        assert!(ledger.loops.is_empty(), "the grace restarted");
    }

    #[test]
    fn check_every_min_skips_rules_checked_recently() {
        let mut r = rule("x", "builder", exists(Path::new("/nope")));
        r.check_every_min = 15;
        let c = cfg(vec![r, rule("y", "builder", exists(Path::new("/nope")))]);
        let mut ledger = Ledger::default();
        let t0 = t("2026-12-21T02:00:00Z");
        assert_eq!(due(&c, &ledger, t0).len(), 2);
        apply(&mut ledger, &c, &[fail("x"), fail("y")], t0);
        let ids = |n| -> Vec<String> { due(&c, &ledger, n).iter().map(|r| r.id.clone()).collect() };
        assert_eq!(ids(t0 + Duration::minutes(14)), ["y"]);
        assert_eq!(ids(t0 + Duration::minutes(15)), ["x", "y"]);
    }

    #[test]
    fn removed_rules_close_their_loops_and_drop_state() {
        let c = cfg(vec![rule("x", "builder", exists(Path::new("/nope")))]);
        let mut ledger = Ledger::default();
        let t0 = t("2026-12-21T02:00:00Z");
        apply(&mut ledger, &c, &[fail("x")], t0);
        assert!(ledger.loops[0].is_open());
        let out = apply(&mut ledger, &cfg(vec![]), &[], t0);
        assert!(out[0].contains("removed"));
        assert!(!ledger.loops[0].is_open() && ledger.expectations.is_empty());
    }

    #[test]
    fn run_due_checks_real_files() {
        let root = temp_root("expect-run");
        let f = root.join("ok");
        let c = cfg(vec![
            rule("present", "builder", exists(&root)),
            rule("absent", "builder", exists(&f)),
        ]);
        let results = run_due(&c, &Ledger::default(), Utc::now());
        assert!(results[0].1.is_ok() && results[1].1.is_err());
    }
}
