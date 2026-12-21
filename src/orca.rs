//! Sensor 2b: Orca bot items in `needs_you` or `waiting`, polled with the
//! `orca` CLI. Plain code: list the bots, then list each bot's items.

use std::collections::HashSet;

use chrono::{DateTime, TimeZone, Utc};
use serde_json::Value;

use crate::engine::{quiet_command, Config};
use crate::ledger::{Ledger, Loop};

/// Runs `orca <args>` and returns stdout.
pub type Runner<'a> = dyn FnMut(&[&str]) -> Result<String, String> + 'a;

pub fn cli_runner(config: &Config) -> impl FnMut(&[&str]) -> Result<String, String> + '_ {
    move |args| {
        let out = quiet_command(&config.orca)
            .args(args)
            .output()
            .map_err(|e| format!("{}: {e}", config.orca))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub bot: String,
    pub number: u64,
    pub needs_you: bool,
    pub title: String,
    pub question: String,
    pub done_means: String,
    pub last_activity: Option<DateTime<Utc>>,
    pub snoozed_until: Option<DateTime<Utc>>,
}

pub struct Poll {
    pub items: Vec<Item>,
    /// Bots whose items were read; only their loops may be closed.
    pub bots: HashSet<String>,
}

fn json(text: &str) -> Result<Value, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("orca JSON: {e}"))?;
    if v["ok"] == false {
        return Err(format!("orca: {}", v["error"]));
    }
    Ok(v)
}

/// RFC 3339 text, or epoch seconds or milliseconds.
fn when(v: &Value) -> Option<DateTime<Utc>> {
    if let Some(s) = v.as_str() {
        return DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|t| t.with_timezone(&Utc));
    }
    let n = v.as_i64()?;
    let ms = if n > 100_000_000_000 { n } else { n * 1000 };
    Utc.timestamp_millis_opt(ms).single()
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or("").trim().to_string()
}

pub fn poll(run: &mut Runner) -> Result<Poll, String> {
    let bots = json(&run(&["bot", "list", "--json"])?)?;
    let mut poll = Poll {
        items: Vec::new(),
        bots: HashSet::new(),
    };
    for bot in bots["result"]["bots"].as_array().into_iter().flatten() {
        let name = s(&bot["name"]);
        if name.is_empty() || bot["paused"] == true {
            continue;
        }
        let args = [
            "bot",
            "item",
            "list",
            "--bot",
            &name,
            "--status",
            "needs-you,waiting",
            "--limit",
            "100",
            "--json",
        ];
        let Ok(list) = run(&args).and_then(|t| json(&t)) else {
            continue;
        };
        poll.bots.insert(name.clone());
        for it in list["result"]["items"].as_array().into_iter().flatten() {
            let status = s(&it["status"]);
            if status != "needs_you" && status != "waiting" {
                continue;
            }
            let Some(number) = it["number"].as_u64() else {
                continue;
            };
            let q = &it["question"];
            let question = [s(&q["gist"]), s(&q["text"])]
                .into_iter()
                .find(|t| !t.is_empty());
            poll.items.push(Item {
                bot: name.clone(),
                number,
                needs_you: status == "needs_you",
                title: s(&it["title"]),
                question: question.unwrap_or_default(),
                done_means: s(&it["doneMeans"]),
                last_activity: when(&it["lastActivityAt"]).or_else(|| when(&it["updatedAt"])),
                snoozed_until: when(&it["snoozedUntil"]),
            });
        }
    }
    Ok(poll)
}

/// Fold one poll into the ledger; returns what changed.
pub fn apply(ledger: &mut Ledger, poll: &Poll, now: DateTime<Utc>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for it in &poll.items {
        let key = format!("orca:{}#{}", it.bot, it.number);
        seen.insert(key.clone());
        let what = if it.question.is_empty() {
            &it.title
        } else {
            &it.question
        };
        let title = format!("{} #{}: {}", it.bot, it.number, what);
        let (kind, owner, rule) = if it.needs_you {
            (
                "decision-needed",
                "jk".to_string(),
                Some("orca_needs_you".to_string()),
            )
        } else {
            (
                "waiting-on",
                format!("orca:{}", it.bot),
                Some("orca_waiting".to_string()),
            )
        };
        let existing = ledger.by_key(&key).is_some();
        if !existing {
            let id = ledger.new_id();
            let mut l = Loop::new(id, kind, &title, &owner, it.last_activity.unwrap_or(now));
            l.key = Some(key.clone());
            out.push(format!("opened {} ({key})", l.id));
            ledger.loops.push(l);
        }
        let l = ledger.by_key(&key).expect("just made");
        if existing && (l.kind != kind || l.title != title) {
            l.created = now; // a new state or a new question is a new episode
        }
        l.kind = kind.into();
        l.owner = owner;
        l.rule = rule;
        l.title = title;
        l.source = key.clone();
        l.expected_state = it.done_means.clone();
        l.last_activity = it.last_activity.unwrap_or(l.last_activity);
        l.snoozed_until = it.snoozed_until;
    }
    for l in ledger.loops.iter_mut().filter(|l| l.is_open()) {
        let Some(key) = l.key.clone() else { continue };
        let Some(rest) = key.strip_prefix("orca:") else {
            continue;
        };
        let bot = rest.rsplit_once('#').map_or(rest, |(b, _)| b);
        if poll.bots.contains(bot) && !seen.contains(&key) {
            l.close("Orca item left needs-you/waiting", now);
            out.push(format!("closed {} ({key})", l.id));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::tests::t;

    const BOTS: &str = r#"{"ok":true,"result":{"bots":[
        {"name":"Messenger","paused":false},{"name":"Trading PM","paused":false},{"name":"Old","paused":true}]}}"#;
    const MESSENGER: &str = r#"{"ok":true,"result":{"items":[
        {"number":7,"status":"needs_you","title":"Pick broker","doneMeans":"JK picks one",
         "question":{"text":"IBKR or Tiger?","gist":"Broker choice","decisions":[]},
         "lastActivityAt":"2026-12-21T01:00:00Z","updatedAt":"2026-12-21T01:00:00Z","snoozedUntil":null},
        {"number":8,"status":"waiting","title":"CI run","wait":{"text":"CI","at":1797000000000},
         "lastActivityAt":1796990000000}]}}"#;

    fn bot<'a>(args: &[&'a str]) -> &'a str {
        args.iter()
            .position(|a| *a == "--bot")
            .map_or("", |i| args[i + 1])
    }

    fn runner(
        items: &'static str,
        fail_pm: bool,
    ) -> impl for<'a, 'b> FnMut(&'a [&'b str]) -> Result<String, String> {
        move |args| match (args[1], bot(args)) {
            ("list", _) => Ok(BOTS.into()),
            (_, "Messenger") => Ok(items.into()),
            (_, "Trading PM") if fail_pm => Err("boom".into()),
            (_, "Trading PM") => Ok(r#"{"ok":true,"result":{"items":[]}}"#.into()),
            other => panic!("unexpected orca call {other:?}"),
        }
    }

    #[test]
    fn polls_every_unpaused_bot_and_parses_items() {
        let p = poll(&mut runner(MESSENGER, false)).unwrap();
        assert_eq!(p.bots.len(), 2);
        assert_eq!(p.items.len(), 2);
        let a = &p.items[0];
        assert!(a.needs_you && a.question == "Broker choice");
        assert_eq!(a.last_activity, Some(t("2026-12-21T01:00:00Z")));
        assert_eq!(p.items[1].last_activity.unwrap().timestamp(), 1_796_990_000);
    }

    #[test]
    fn apply_opens_updates_and_closes() {
        let now = t("2026-12-21T02:00:00Z");
        let mut ledger = Ledger::default();
        let p = poll(&mut runner(MESSENGER, false)).unwrap();
        apply(&mut ledger, &p, now);
        assert_eq!(ledger.loops.len(), 2);
        let l = &ledger.loops[0];
        assert_eq!(
            (l.owner.as_str(), l.rule.as_deref()),
            ("jk", Some("orca_needs_you"))
        );
        assert_eq!(l.title, "Messenger #7: Broker choice");
        assert_eq!(ledger.loops[1].owner, "orca:Messenger");
        assert_eq!(ledger.loops[1].rule.as_deref(), Some("orca_waiting"));

        // Same poll again: nothing new.
        assert!(apply(&mut ledger, &p, now).is_empty());

        // Messenger's query fails: its loops stay open.
        let failed = poll(&mut |args: &[&str]| match (args[1], bot(args)) {
            ("list", _) => Ok(BOTS.into()),
            (_, "Messenger") => Err("down".into()),
            _ => Ok(r#"{"ok":true,"result":{"items":[]}}"#.into()),
        })
        .unwrap();
        apply(&mut ledger, &failed, now);
        assert!(ledger.loops.iter().all(|l| l.is_open()));

        // Items gone from a bot that answered: closed.
        let empty = poll(&mut runner(r#"{"ok":true,"result":{"items":[]}}"#, false)).unwrap();
        let changed = apply(&mut ledger, &empty, now);
        assert_eq!(changed.len(), 2);
        assert!(ledger.loops.iter().all(|l| !l.is_open()));
    }

    #[test]
    fn bot_list_failure_is_an_error() {
        let mut bad = |_: &[&str]| Ok::<_, String>("not json".into());
        assert!(poll(&mut bad).is_err());
        let p = poll(&mut runner(MESSENGER, true)).unwrap();
        assert!(!p.bots.contains("Trading PM"));
    }
}
