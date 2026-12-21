//! Sensor 2b: Orca bot items in `needs_you` or `waiting`, polled with the
//! `orca` CLI. Plain code: list the bots, then list each bot's items.

use std::collections::HashSet;

use chrono::{DateTime, Duration, TimeZone, Utc};
use serde_json::Value;

use crate::config::Config;
use crate::engine::quiet_command;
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
    /// `wait.at`: when the bot started waiting (not when it resumes).
    pub wait_since: Option<DateTime<Utc>>,
    /// Earliest `wakesAt` of an active automation link: when the bot itself
    /// wakes to check again.
    pub wakes_at: Option<DateTime<Utc>>,
}

pub struct Poll {
    pub items: Vec<Item>,
    /// Bots whose items were read; only their loops may be closed.
    pub bots: HashSet<String>,
    /// Paused bots: their loops are closed, so they stop aging.
    pub paused: HashSet<String>,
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
        paused: HashSet::new(),
    };
    let list = bots["result"]["bots"]
        .as_array()
        .ok_or("orca bot list: no result.bots array")?;
    for bot in list {
        let name = s(&bot["name"]);
        if name.is_empty() {
            continue;
        }
        if bot["paused"] == true {
            poll.paused.insert(name);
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
        // Without an items array the answer says nothing: keep this bot's loops.
        let Some(items) = list["result"]["items"].as_array() else {
            continue;
        };
        poll.bots.insert(name.clone());
        for it in items {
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
                wait_since: when(&it["wait"]["at"]),
                wakes_at: it["links"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|l| l["kind"] == "automation" && l["active"] != false)
                    .filter_map(|l| when(&l["wakesAt"]))
                    .min(),
            });
        }
    }
    Ok(poll)
}

/// Fold one poll into the ledger; returns what changed. A waiting item whose
/// bot will wake itself is due `owner_grace_min` after that wake; one with no
/// wake falls to the `orca_waiting` rule.
pub fn apply(ledger: &mut Ledger, poll: &Poll, config: &Config, now: DateTime<Utc>) -> Vec<String> {
    let grace_min = config.owner_grace_min;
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
                config.user.clone(),
                Some("orca_needs_you"),
            )
        } else if it.wakes_at.is_some() {
            ("waiting-on", format!("orca:{}", it.bot), None)
        } else {
            (
                "waiting-on",
                format!("orca:{}", it.bot),
                Some("orca_waiting"),
            )
        };
        let since = if it.needs_you { None } else { it.wait_since };
        let existing = ledger.by_key(&key).is_some();
        if !existing {
            let id = ledger.new_id();
            let start = since.or(it.last_activity).unwrap_or(now);
            let mut l = Loop::new(id, kind, &title, &owner, start);
            l.key = Some(key.clone());
            l.origin = "sensor".into();
            out.push(format!("opened {} ({key})", l.id));
            ledger.loops.push(l);
        }
        let l = ledger.by_key(&key).expect("just made");
        if existing && (l.kind != kind || l.title != title) {
            l.created = now; // a new state or a new question is a new episode
        }
        l.kind = kind.into();
        l.owner = owner;
        l.rule = rule.map(String::from);
        l.check_back_at = match (it.needs_you, it.wakes_at) {
            (false, Some(wake)) => Some(wake + Duration::minutes(grace_min)),
            _ => None,
        };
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
        if poll.paused.contains(bot) {
            l.close("Orca bot paused", now);
            out.push(format!("closed {} ({key}, bot paused)", l.id));
        } else if poll.bots.contains(bot) && !seen.contains(&key) {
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

    fn c() -> Config {
        Config::default()
    }

    const BOTS: &str = r#"{"ok":true,"result":{"bots":[
        {"name":"Alpha","paused":false},{"name":"Beta","paused":false},{"name":"Old","paused":true}]}}"#;
    const MESSENGER: &str = r#"{"ok":true,"result":{"items":[
        {"number":7,"status":"needs_you","title":"Pick a vendor","doneMeans":"the user picks one",
         "question":{"text":"Vendor A or B?","gist":"Vendor choice","decisions":[]},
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
            (_, "Alpha") => Ok(items.into()),
            (_, "Beta") if fail_pm => Err("boom".into()),
            (_, "Beta") => Ok(r#"{"ok":true,"result":{"items":[]}}"#.into()),
            other => panic!("unexpected orca call {other:?}"),
        }
    }

    #[test]
    fn polls_every_unpaused_bot_and_parses_items() {
        let p = poll(&mut runner(MESSENGER, false)).unwrap();
        assert_eq!(p.bots.len(), 2);
        assert_eq!(p.items.len(), 2);
        let a = &p.items[0];
        assert!(a.needs_you && a.question == "Vendor choice");
        assert_eq!(a.last_activity, Some(t("2026-12-21T01:00:00Z")));
        assert_eq!(p.items[1].last_activity.unwrap().timestamp(), 1_796_990_000);
    }

    #[test]
    fn apply_opens_updates_and_closes() {
        let now = t("2026-12-21T02:00:00Z");
        let mut ledger = Ledger::default();
        let p = poll(&mut runner(MESSENGER, false)).unwrap();
        apply(&mut ledger, &p, &c(), now);
        assert_eq!(ledger.loops.len(), 2);
        let l = &ledger.loops[0];
        assert_eq!(
            (l.owner.as_str(), l.rule.as_deref()),
            ("user", Some("orca_needs_you"))
        );
        assert_eq!(l.title, "Alpha #7: Vendor choice");
        assert_eq!(ledger.loops[1].owner, "orca:Alpha");
        assert_eq!(ledger.loops[1].rule.as_deref(), Some("orca_waiting"));

        // Same poll again: nothing new.
        assert!(apply(&mut ledger, &p, &c(), now).is_empty());

        // Alpha's query fails: its loops stay open.
        let failed = poll(&mut |args: &[&str]| match (args[1], bot(args)) {
            ("list", _) => Ok(BOTS.into()),
            (_, "Alpha") => Err("down".into()),
            _ => Ok(r#"{"ok":true,"result":{"items":[]}}"#.into()),
        })
        .unwrap();
        apply(&mut ledger, &failed, &c(), now);
        assert!(ledger.loops.iter().all(|l| l.is_open()));

        // Items gone from a bot that answered: closed.
        let empty = poll(&mut runner(r#"{"ok":true,"result":{"items":[]}}"#, false)).unwrap();
        let changed = apply(&mut ledger, &empty, &c(), now);
        assert_eq!(changed.len(), 2);
        assert!(ledger.loops.iter().all(|l| !l.is_open()));
    }

    #[test]
    fn bot_list_failure_is_an_error() {
        let mut bad = |_: &[&str]| Ok::<_, String>("not json".into());
        assert!(poll(&mut bad).is_err());
        let p = poll(&mut runner(MESSENGER, true)).unwrap();
        assert!(!p.bots.contains("Beta"));
    }

    fn one_item(
        item: &'static str,
    ) -> impl for<'a, 'b> FnMut(&'a [&'b str]) -> Result<String, String> {
        move |args| match args[1] {
            "list" => Ok(r#"{"ok":true,"result":{"bots":[{"name":"PM","paused":false}]}}"#.into()),
            _ => Ok(format!(r#"{{"ok":true,"result":{{"items":[{item}]}}}}"#)),
        }
    }

    #[test]
    fn waiting_with_a_wake_is_due_after_the_wake_plus_grace() {
        // Shape copied from a real item (2026-12-21):
        // wait.at equals lastActivityAt; the wake is on the automation link.
        let item = r#"{"number":24,"status":"waiting","title":"P3","wait":{"text":"after reboot","at":1797842013910},
            "lastActivityAt":1797842014919,"links":[{"kind":"dispatch","ref":"x"},
            {"kind":"automation","ref":"a","active":true,"wakesAt":1797894000000},
            {"kind":"automation","ref":"b","active":false,"wakesAt":1797800000000}]}"#;
        let p = poll(&mut one_item(item)).unwrap();
        let it = &p.items[0];
        assert_eq!(it.wait_since.unwrap().timestamp_millis(), 1_797_842_013_910);
        assert_eq!(
            it.wakes_at.unwrap().timestamp_millis(),
            1_797_894_000_000,
            "inactive link ignored"
        );
        let mut ledger = Ledger::default();
        apply(&mut ledger, &p, &c(), Utc::now());
        let l = &ledger.loops[0];
        assert_eq!(l.created, it.wait_since.unwrap(), "waiting since wait.at");
        assert_eq!(
            l.check_back_at,
            Some(it.wakes_at.unwrap() + Duration::minutes(60))
        );
        assert_eq!(l.rule, None);
    }

    #[test]
    fn waiting_times_in_rfc3339_and_no_wake_uses_the_rule() {
        let item = r#"{"number":9,"status":"waiting","title":"reboot","wait":{"text":"the user","at":"2026-12-21T01:00:00Z"},
            "lastActivityAt":"2026-12-21T01:00:05Z","links":[{"kind":"automation","ref":"a","active":true,"wakesAt":"2026-12-22T00:00:00+08:00"}]}"#;
        let p = poll(&mut one_item(item)).unwrap();
        assert_eq!(p.items[0].wait_since, Some(t("2026-12-21T01:00:00Z")));
        assert_eq!(p.items[0].wakes_at, Some(t("2026-12-21T16:00:00Z")));
        let bare = r#"{"number":9,"status":"waiting","title":"reboot","wait":{"text":"the user","at":1797818546788},
            "lastActivityAt":1797818546788,"links":[{"kind":"automation","ref":"a","active":false}]}"#;
        let p = poll(&mut one_item(bare)).unwrap();
        let mut ledger = Ledger::default();
        apply(&mut ledger, &p, &c(), Utc::now());
        assert_eq!(ledger.loops[0].rule.as_deref(), Some("orca_waiting"));
        assert_eq!(ledger.loops[0].check_back_at, None);
    }

    #[test]
    fn paused_bot_loops_close_and_reopen_on_unpause() {
        let item =
            r#"{"number":7,"status":"needs_you","title":"Pick","lastActivityAt":1797818546788}"#;
        let now = t("2026-12-21T02:00:00Z");
        let mut ledger = Ledger::default();
        apply(&mut ledger, &poll(&mut one_item(item)).unwrap(), &c(), now);
        assert!(ledger.loops[0].is_open());
        let mut paused = |args: &[&str]| -> Result<String, String> {
            match args[1] {
                "list" => {
                    Ok(r#"{"ok":true,"result":{"bots":[{"name":"PM","paused":true}]}}"#.into())
                }
                _ => panic!("a paused bot is not queried"),
            }
        };
        let p = poll(&mut paused).unwrap();
        assert!(p.paused.contains("PM") && !p.bots.contains("PM"));
        apply(&mut ledger, &p, &c(), now);
        assert_eq!(
            ledger.loops[0].close_evidence.as_deref(),
            Some("Orca bot paused")
        );
        apply(&mut ledger, &poll(&mut one_item(item)).unwrap(), &c(), now);
        assert_eq!(ledger.loops.len(), 2);
        assert!(ledger.loops[1].is_open(), "unpaused: a fresh loop");
    }

    #[test]
    fn malformed_or_missing_arrays_close_nothing() {
        let mut no_bots = |_: &[&str]| Ok::<_, String>(r#"{"ok":true,"result":{}}"#.into());
        assert!(poll(&mut no_bots).is_err());
        let mut bots_not_array =
            |_: &[&str]| Ok::<_, String>(r#"{"ok":true,"result":{"bots":{}}}"#.into());
        assert!(poll(&mut bots_not_array).is_err());

        let now = t("2026-12-21T02:00:00Z");
        let mut ledger = Ledger::default();
        let p = poll(&mut runner(MESSENGER, false)).unwrap();
        apply(&mut ledger, &p, &c(), now);
        for broken in [
            r#"{"ok":true,"result":{}}"#,
            r#"{"ok":true,"result":{"items":null}}"#,
            r#"{"ok":false,"error":"x"}"#,
            "garbage",
        ] {
            let p = poll(&mut runner(broken, false)).unwrap();
            assert!(!p.bots.contains("Alpha"));
            apply(&mut ledger, &p, &c(), now);
            assert!(ledger.loops.iter().all(|l| l.is_open()), "{broken}");
        }
        // Items with a bad status or no number are skipped, not fatal.
        let odd = r#"{"ok":true,"result":{"items":[{"status":"needs_you"},{"number":3,"status":"done"},"x"]}}"#;
        let p = poll(&mut runner(odd, false)).unwrap();
        assert!(p.items.is_empty() && p.bots.contains("Alpha"));
    }
}
