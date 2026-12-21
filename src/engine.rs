//! The timer engine and escalation. Plain code, no LLM.

use std::path::PathBuf;
use std::process::Command;

use chrono::{DateTime, Duration, Local, NaiveTime, Utc};
use serde_json::json;

use crate::claude;
use crate::ledger::{Escalation, Ledger, Loop, Store};
use crate::orca;

pub struct Config {
    pub permission_min: i64,
    pub idle_min: i64,
    pub orca_min: i64,
    pub orca_wait_min: i64,
    pub owner_grace_min: i64,
    /// Local start and end of quiet hours; `None` is never quiet.
    pub quiet: Option<(NaiveTime, NaiveTime)>,
    /// Command used as `<lucid> call send <json>`.
    pub lucid: String,
    pub orca: String,
    /// lucid-dream's store, read only, for session numbers.
    pub lucid_root: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            permission_min: 15,
            idle_min: 120,
            orca_min: 240,
            orca_wait_min: 24 * 60,
            owner_grace_min: 60,
            quiet: None,
            lucid: "lucid-dream".into(),
            orca: "orca".into(),
            lucid_root: None,
        }
    }
}

impl Config {
    pub fn from_env() -> Result<Config, String> {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let mins = |k: &str, d: i64| -> Result<i64, String> {
            env(k).map_or(Ok(d), |v| {
                v.trim().parse().map_err(|_| format!("{k} must be minutes"))
            })
        };
        let d = Config::default();
        Ok(Config {
            permission_min: mins("ATTENTION_PERMISSION_MIN", d.permission_min)?,
            idle_min: mins("ATTENTION_IDLE_MIN", d.idle_min)?,
            orca_min: mins("ATTENTION_ORCA_MIN", d.orca_min)?,
            orca_wait_min: mins("ATTENTION_ORCA_WAIT_MIN", d.orca_wait_min)?,
            owner_grace_min: mins("ATTENTION_OWNER_GRACE_MIN", d.owner_grace_min)?,
            quiet: parse_quiet(&env("ATTENTION_QUIET").unwrap_or("23:00-08:00".into()))?,
            lucid: env("ATTENTION_LUCID").unwrap_or(d.lucid),
            orca: env("ATTENTION_ORCA").unwrap_or(d.orca),
            lucid_root: env("LUCID_ROOT").map(PathBuf::from),
        })
    }

    fn quiet_at(&self, now: DateTime<Utc>) -> bool {
        self.quiet
            .is_some_and(|(a, b)| in_window(now.with_timezone(&Local).time(), a, b))
    }
}

pub fn parse_quiet(text: &str) -> Result<Option<(NaiveTime, NaiveTime)>, String> {
    if text.trim() == "off" {
        return Ok(None);
    }
    let bad = || format!("ATTENTION_QUIET must be HH:MM-HH:MM or off, not {text}");
    let (a, b) = text.trim().split_once('-').ok_or_else(bad)?;
    let p = |s: &str| NaiveTime::parse_from_str(s.trim(), "%H:%M").map_err(|_| bad());
    Ok(Some((p(a)?, p(b)?)))
}

/// Whether `t` is in [start, end), wrapping past midnight.
pub fn in_window(t: NaiveTime, start: NaiveTime, end: NaiveTime) -> bool {
    if start <= end {
        start <= t && t < end
    } else {
        t >= start || t < end
    }
}

pub fn is_due(l: &Loop, config: &Config, now: DateTime<Utc>) -> bool {
    if !l.is_open() || l.snoozed_until.is_some_and(|s| s > now) {
        return false;
    }
    if l.due.is_some_and(|d| d <= now) || l.check_back_at.is_some_and(|c| c <= now) {
        return true;
    }
    let past = |since: DateTime<Utc>, min: i64| now - since >= Duration::minutes(min);
    match l.rule.as_deref() {
        Some("permission_prompt") => past(l.created, config.permission_min),
        Some("idle_prompt") => past(l.created, config.idle_min),
        Some("orca_needs_you") => past(l.last_activity, config.orca_min),
        Some("orca_waiting") => past(l.last_activity, config.orca_wait_min),
        _ => false,
    }
}

/// Sends one message through lucid-dream: (agent, session, text).
pub type Sender<'a> = dyn FnMut(&str, Option<&str>, &str) -> Result<(), String> + 'a;

pub fn lucid_sender(
    config: &Config,
) -> impl FnMut(&str, Option<&str>, &str) -> Result<(), String> + '_ {
    move |to, session, text| {
        let mut args = json!({ "to": to, "text": text });
        if let Some(s) = session {
            args["session"] = json!(s);
        }
        let out = quiet_command(&config.lucid)
            .args(["call", "send", &args.to_string()])
            .output()
            .map_err(|e| format!("{}: {e}", config.lucid))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "send failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }
}

/// A command that opens no console window on Windows.
pub fn quiet_command(program: &str) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

/// One pass: Orca sensor, Claude sessions that moved on, then escalation.
pub fn tick(
    store: &Store,
    config: &Config,
    orca_run: &mut orca::Runner,
    send: &mut Sender,
    now: DateTime<Utc>,
) -> Result<Vec<String>, String> {
    let mut report = Vec::new();
    match orca::poll(orca_run) {
        Ok(found) => {
            let changed = store.with(|l| orca::apply(l, &found, now))?;
            report.extend(changed);
        }
        Err(e) => report.push(format!("orca: {e} (nothing closed)")),
    }
    let moved = store.with(|l| close_moved_on(l, now))?;
    report.extend(moved);
    let sent = store.with(|l| escalate(l, config, send, now))?;
    report.extend(sent);
    Ok(report)
}

fn close_moved_on(ledger: &mut Ledger, now: DateTime<Utc>) -> Vec<String> {
    let mut out = Vec::new();
    for l in ledger.loops.iter_mut().filter(|l| l.is_open()) {
        let Some(path) = &l.transcript else { continue };
        if claude::moved_on(path, l.last_activity) {
            l.close("session moved on (transcript advanced)", now);
            out.push(format!("closed {} (session moved on)", l.id));
        }
    }
    out
}

fn sent<'a>(l: &'a Loop, stage: &str) -> Option<&'a Escalation> {
    l.escalations
        .iter()
        .find(|e| e.stage == stage && e.episode == l.created)
}

fn escalate(
    ledger: &mut Ledger,
    config: &Config,
    send: &mut Sender,
    now: DateTime<Utc>,
) -> Vec<String> {
    let quiet = config.quiet_at(now);
    let mut out = Vec::new();
    for l in ledger.loops.iter_mut() {
        if !is_due(l, config, now) {
            continue;
        }
        let agent_owned = l.owner != "jk" && !l.owner.starts_with("orca:");
        let stage = if agent_owned && sent(l, "owner").is_none() {
            "owner"
        } else if sent(l, "jk").is_some()
            || (agent_owned
                && sent(l, "owner")
                    .is_some_and(|e| now - e.at < Duration::minutes(config.owner_grace_min)))
        {
            continue;
        } else if quiet {
            out.push(format!("held {} (quiet hours)", l.id));
            continue;
        } else {
            "jk"
        };
        let (to, session) = if stage == "owner" {
            match l.owner.split_once('#') {
                Some((a, s)) => (a.to_string(), Some(s.to_string())),
                None => (l.owner.clone(), None),
            }
        } else {
            ("chatgpt".to_string(), None)
        };
        let text = message(l, stage, config.owner_grace_min, now);
        match send(&to, session.as_deref(), &text) {
            Ok(()) => {
                l.escalations.push(Escalation {
                    stage: stage.into(),
                    episode: l.created,
                    at: now,
                    to: to.clone(),
                });
                out.push(format!("sent {} to {to} ({stage})", l.id));
            }
            Err(e) => out.push(format!("{}: {e} (will retry)", l.id)),
        }
    }
    out
}

fn age(d: Duration) -> String {
    let m = d.num_minutes();
    if m < 120 {
        format!("{m} min")
    } else if m < 48 * 60 {
        format!("{} h", m / 60)
    } else {
        format!("{} d", m / 1440)
    }
}

pub fn message(l: &Loop, stage: &str, grace_min: i64, now: DateTime<Utc>) -> String {
    let since = l.created.with_timezone(&Local).format("%Y-%m-%d %H:%M");
    let mut text = format!(
        "Attention: {}\nWaiting since {since} ({}). Owner: {}. Source: {}.",
        l.title,
        age(now - l.created),
        l.owner,
        if l.source.is_empty() { "-" } else { &l.source },
    );
    if !l.expected_state.is_empty() {
        text += &format!("\nDone when: {}", l.expected_state);
    }
    if stage == "owner" {
        text += &format!("\nLoop {} is yours and past its time. Finish it and close_loop with evidence, or update_loop with a new check_back_at. JK hears about it in {grace_min} min if it stays open.", l.id);
    } else {
        text += &format!("\nLoop {}. Close it with close_loop when handled.", l.id);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::tests::{t, temp_root};

    fn store_with(loops: Vec<Loop>) -> Store {
        let s = Store::new(temp_root("engine"));
        s.with(|l| {
            l.next = loops.len() as u64;
            l.loops = loops;
        })
        .unwrap();
        s
    }

    fn no_orca(args: &[&str]) -> Result<String, String> {
        if args[1] == "list" {
            Ok(r#"{"result":{"bots":[]}}"#.into())
        } else {
            Err("unexpected".into())
        }
    }

    fn run(s: &Store, c: &Config, now: DateTime<Utc>) -> Vec<(String, Option<String>, String)> {
        let mut sent = Vec::new();
        let mut send = |to: &str, session: Option<&str>, text: &str| {
            sent.push((to.to_string(), session.map(String::from), text.to_string()));
            Ok(())
        };
        tick(s, c, &mut no_orca, &mut send, now).unwrap();
        sent
    }

    #[test]
    fn quiet_window_wraps_midnight() {
        let (a, b) = parse_quiet("23:00-08:00").unwrap().unwrap();
        let at = |s| NaiveTime::parse_from_str(s, "%H:%M").unwrap();
        assert!(in_window(at("23:30"), a, b) && in_window(at("07:59"), a, b));
        assert!(!in_window(at("08:00"), a, b) && !in_window(at("12:00"), a, b));
        assert_eq!(parse_quiet("off").unwrap(), None);
        assert!(parse_quiet("late").is_err());
    }

    #[test]
    fn permission_prompt_escalates_once_after_15_min() {
        let start = t("2026-12-21T02:00:00Z");
        let mut l = Loop::new("att-1".into(), "waiting-on", "proj #5: Bash", "jk", start);
        l.rule = Some("permission_prompt".into());
        let s = store_with(vec![l]);
        let c = Config::default();
        assert!(run(&s, &c, start + Duration::minutes(14)).is_empty());
        let sent = run(&s, &c, start + Duration::minutes(15));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "chatgpt");
        assert!(sent[0].2.contains("proj #5: Bash"));
        assert!(
            run(&s, &c, start + Duration::minutes(60)).is_empty(),
            "deduped"
        );
    }

    #[test]
    fn new_episode_escalates_again() {
        let start = t("2026-12-21T02:00:00Z");
        let mut l = Loop::new("att-1".into(), "waiting-on", "x", "jk", start);
        l.rule = Some("permission_prompt".into());
        let s = store_with(vec![l]);
        let c = Config::default();
        assert_eq!(run(&s, &c, start + Duration::minutes(20)).len(), 1);
        let again = start + Duration::minutes(30);
        s.with(|l| l.loops[0].created = again).unwrap();
        assert!(run(&s, &c, again + Duration::minutes(10)).is_empty());
        assert_eq!(run(&s, &c, again + Duration::minutes(15)).len(), 1);
    }

    #[test]
    fn agent_owner_first_then_jk_after_grace() {
        let start = t("2026-12-21T02:00:00Z");
        let mut l = Loop::new(
            "att-1".into(),
            "commitment",
            "write spec",
            "claude#5",
            start,
        );
        l.due = Some(start + Duration::minutes(30));
        let s = store_with(vec![l]);
        let c = Config::default();
        assert!(run(&s, &c, start + Duration::minutes(29)).is_empty());
        let first = run(&s, &c, start + Duration::minutes(30));
        assert_eq!(
            (first[0].0.as_str(), first[0].1.as_deref()),
            ("claude", Some("5"))
        );
        assert!(run(&s, &c, start + Duration::minutes(89)).is_empty());
        let second = run(&s, &c, start + Duration::minutes(90));
        assert_eq!(second[0].0, "chatgpt");
        assert!(run(&s, &c, start + Duration::minutes(300)).is_empty());
    }

    #[test]
    fn quiet_hours_hold_jk_but_not_owner() {
        let start = t("2026-12-21T02:00:00Z");
        let mut jk = Loop::new("att-1".into(), "goal", "a", "jk", start);
        jk.due = Some(start);
        let mut agent = Loop::new("att-2".into(), "goal", "b", "codex", start);
        agent.due = Some(start);
        let s = store_with(vec![jk, agent]);
        let mut c = Config {
            quiet: parse_quiet("00:00-23:59").unwrap(),
            ..Config::default()
        };
        let now = start + Duration::minutes(1);
        let local = now.with_timezone(&Local).time();
        if local >= NaiveTime::from_hms_opt(23, 59, 0).unwrap() {
            return; // the window above misses the last minute of the day
        }
        let sent = run(&s, &c, now);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "codex");
        c.quiet = None;
        assert_eq!(run(&s, &c, now)[0].0, "chatgpt");
    }

    #[test]
    fn snooze_and_failed_send_retry() {
        let start = t("2026-12-21T02:00:00Z");
        let mut l = Loop::new("att-1".into(), "decision-needed", "orca", "jk", start);
        l.rule = Some("orca_needs_you".into());
        l.snoozed_until = Some(start + Duration::hours(10));
        let c = Config::default();
        assert!(!is_due(&l, &c, start + Duration::hours(5)));
        assert!(is_due(&l, &c, start + Duration::hours(10)));
        l.snoozed_until = None;
        let s = store_with(vec![l]);
        let mut fail = |_: &str, _: Option<&str>, _: &str| Err("down".to_string());
        let report = tick(&s, &c, &mut no_orca, &mut fail, start + Duration::hours(5)).unwrap();
        assert!(report.iter().any(|r| r.contains("will retry")));
        assert_eq!(run(&s, &c, start + Duration::hours(5)).len(), 1);
    }
}
