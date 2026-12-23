//! The timer engine and escalation. Plain code, no LLM.

use std::collections::BTreeMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration as StdDuration, Instant};

use chrono::{DateTime, Duration, Local, NaiveDate, Utc};
use serde_json::json;

use crate::claude;
use crate::codex;
use crate::config::Config;
use crate::digest;
use crate::expect;
use crate::ledger::{Escalation, Ledger, Loop, Store};
use crate::morning;
use crate::orca;
use crate::priority::priority;

pub fn is_due(l: &Loop, config: &Config, now: DateTime<Utc>) -> bool {
    if !l.is_open() || l.snoozed_until.is_some_and(|s| s > now) {
        return false;
    }
    if l.urgent || l.due.is_some_and(|d| d <= now) || l.check_back_at.is_some_and(|c| c <= now) {
        return true;
    }
    let past = |since: DateTime<Utc>, min: i64| now - since >= Duration::minutes(min);
    if l.reversible_default.is_some() && past(l.created_at(), config.reversible_stale_min) {
        return true;
    }
    match l.rule.as_deref() {
        Some("permission_prompt") => past(l.created, config.permission_min),
        Some("idle_prompt") => past(l.created, config.idle_min),
        Some("orca_needs_you") => past(l.last_activity, config.orca_min),
        Some("orca_waiting") => past(l.last_activity, config.orca_wait_min),
        _ => false,
    }
}

/// Sends one wake: (agent, session, text).
pub type Sender<'a> = dyn FnMut(&str, Option<&str>, &str) -> Result<(), String> + 'a;

/// How long one wake-channel send may run before it is killed.
const SEND_TIMEOUT: StdDuration = StdDuration::from_secs(30);
/// A send claimed this long ago and never recorded (a crash) may be retried.
const LEASE_MIN: i64 = 5;

/// Run `argv` with no stdin and a time limit; stdout on exit 0.
pub fn run_command(argv: &[String], timeout: StdDuration) -> Result<String, String> {
    let (program, args) = argv.split_first().ok_or("empty command")?;
    let mut child = quiet_command(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    // Drain stdout and stderr on threads so a chatty command cannot fill
    // either pipe and block until a false timeout.
    let reader = drain(child.stdout.take().expect("piped"));
    let err_reader = drain(child.stderr.take().expect("piped"));
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break status;
        }
        if started.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{program} timed out after {}s", timeout.as_secs()));
        }
        std::thread::sleep(StdDuration::from_millis(50));
    };
    let out = reader.join().unwrap_or_default();
    if status.success() {
        return Ok(String::from_utf8_lossy(&out).into_owned());
    }
    let err = err_reader.join().unwrap_or_default();
    // Only the tail goes in the message: it ends up in loop titles and reports.
    let tail = &err[err.len().saturating_sub(STDERR_TAIL)..];
    Err(format!(
        "{program} failed: {}",
        String::from_utf8_lossy(tail).trim()
    ))
}

/// How much of a failed command's stderr is kept for its error message.
const STDERR_TAIL: usize = 2048;

fn drain(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = pipe.read_to_end(&mut out);
        out
    })
}

/// Sends through the configured wake channel: `<argv...> <json>`.
pub fn wake_sender(
    config: &Config,
) -> impl FnMut(&str, Option<&str>, &str) -> Result<(), String> + '_ {
    move |to, session, text| {
        if config.wake_channel.is_empty() {
            return Err("no wake_channel configured".into());
        }
        let mut payload = json!({ "to": to, "text": text });
        if let Some(s) = session {
            payload["session"] = json!(s);
        }
        let mut argv = config.wake_channel.clone();
        argv.push(payload.to_string());
        run_command(&argv, SEND_TIMEOUT).map(|_| ())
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

/// What a planned message is about, so its result can be recorded.
#[derive(Debug, Clone)]
pub enum What {
    /// Escalations: (loop id, stage, episode). `batch` marks the non-urgent
    /// batch to the main agent, which sets the batch clock.
    Loops {
        items: Vec<(String, String, DateTime<Utc>)>,
        batch: bool,
    },
    /// A digest wake: the trigger readings it acts on.
    Digest(Vec<(String, String)>),
    /// The morning-report wake for this local day.
    Morning(NaiveDate),
}

/// One message the engine decided to send.
#[derive(Debug, Clone)]
pub struct Planned {
    pub what: What,
    pub to: String,
    pub session: Option<String>,
    pub text: String,
}

/// One pass: Codex events, Orca sensor, expectation checks, Claude sessions that moved on,
/// digest, morning report, escalation.
///
/// Sensors, triggers and checks run before the lock is taken. The ledger lock is held only to fold in sensor results and claim sends,
/// and again to record them; the wake channel runs with the lock released. A
/// dry run reads the ledger, plans in memory and writes nothing.
pub fn tick(
    store: &Store,
    config: &Config,
    orca_run: &mut orca::Runner,
    send: &mut Sender,
    now: DateTime<Utc>,
    dry_run: bool,
) -> Result<Vec<String>, String> {
    let found = orca::poll(orca_run);
    let (readings, digest_report) = digest::read_all(config);
    let checks = expect::run_due(config, &store.read()?, now);
    let codex_events = codex::read(store.root());
    let mut codex_out = false;
    let mut prepare = |ledger: &mut Ledger| {
        let mut report = config.upgrade_warnings(ledger);
        report.extend(digest_report.iter().cloned());
        report.extend(codex_events.report.iter().cloned());
        codex::apply(ledger, config, &codex_events, now);
        codex_out = ledger.codex.iter().any(|q| q.outage.is_some());
        match &found {
            Ok(p) => report.extend(orca::apply(ledger, p, config, now)),
            Err(e) => report.push(format!("orca: {e} (nothing closed)")),
        }
        report.extend(expect::apply(ledger, config, &checks, now));
        report.extend(close_moved_on(ledger, now));
        let (mut planned, held) = plan(ledger, config, now);
        report.extend(held);
        let (wake, notes) = digest::plan(ledger, config, &readings, LEASE_MIN, now);
        report.extend(notes);
        planned.extend(wake);
        let (wake, notes) = morning::plan(ledger, config, LEASE_MIN, now, morning::local(now));
        report.extend(notes);
        planned.extend(wake);
        (planned, report)
    };
    if dry_run {
        let mut ledger = store.read()?;
        let (planned, mut report) = prepare(&mut ledger);
        for p in planned {
            let session = p.session.map(|s| format!(" #{s}")).unwrap_or_default();
            report.push(format!("would send to {}{session}:\n{}", p.to, p.text));
        }
        return Ok(report);
    }
    let (planned, mut report) = store.with(prepare)?;
    codex::settle(store.root(), &codex_events, codex_out);
    let results: Vec<Result<(), String>> = planned
        .iter()
        .map(|p| send(&p.to, p.session.as_deref(), &p.text))
        .collect();
    store.with(|ledger| {
        for (p, result) in planned.iter().zip(results) {
            record(ledger, p, result, now, &mut report);
        }
    })?;
    Ok(report)
}

fn record(
    ledger: &mut Ledger,
    p: &Planned,
    result: Result<(), String>,
    now: DateTime<Utc>,
    report: &mut Vec<String>,
) {
    let ok = result.is_ok();
    match &p.what {
        What::Loops { items, batch } => {
            for (id, stage, episode) in items {
                let Some(l) = ledger.get_mut(id) else {
                    continue;
                };
                l.sending_since = None;
                l.unconfirmed = !ok;
                if ok {
                    l.escalations.push(Escalation {
                        stage: stage.clone(),
                        episode: *episode,
                        at: now,
                        to: p.to.clone(),
                    });
                }
            }
            if ok && *batch {
                ledger.last_batch_at = Some(now);
            }
            let ids: Vec<&str> = items.iter().map(|(id, _, _)| id.as_str()).collect();
            match result {
                Ok(()) => report.push(format!("sent {} to {}", ids.join(", "), p.to)),
                Err(e) => report.push(format!("{}: {e} (will retry)", ids.join(", "))),
            }
        }
        What::Digest(readings) => {
            ledger.digest_sending_since = None;
            match result {
                Ok(()) => {
                    for (name, reading) in readings {
                        ledger.digest_seen.insert(name.clone(), reading.clone());
                    }
                    ledger.digest_sent_at = Some(now);
                    report.push(format!("sent digest wake to {}", p.to));
                }
                Err(e) => report.push(format!("digest: {e} (will retry)")),
            }
        }
        What::Morning(day) => {
            ledger.morning_sending_since = None;
            match result {
                Ok(()) => {
                    ledger.last_morning_report_date = Some(*day);
                    report.push(format!("sent morning report wake to {}", p.to));
                }
                Err(e) => report.push(format!("morning report: {e} (will retry)")),
            }
        }
    }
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

/// Decide what to send and claim each item with a lease, so a concurrent
/// tick does not send it too. Owner nudges are grouped per agent session;
/// main-agent escalations go as one urgent message and one batch.
fn plan(ledger: &mut Ledger, config: &Config, now: DateTime<Utc>) -> (Vec<Planned>, Vec<String>) {
    let quiet = config.quiet_at(now);
    let batch_open = ledger
        .last_batch_at
        .is_none_or(|t| now - t >= Duration::minutes(config.batch_min));
    let mut owners: BTreeMap<(String, Option<String>), Vec<usize>> = BTreeMap::new();
    let mut urgent = Vec::new();
    let mut batched = Vec::new();
    let mut out = Vec::new();
    for (i, l) in ledger.loops.iter().enumerate() {
        if !is_due(l, config, now)
            || l.sending_since
                .is_some_and(|s| now - s < Duration::minutes(LEASE_MIN))
        {
            continue;
        }
        let nudge = config.nudges(&l.owner) && !l.urgent && !l.waits_on_user();
        if nudge && sent(l, "owner").is_none() {
            let (agent, session) = match l.owner.split_once('#') {
                Some((a, s)) => (a.to_string(), Some(s.to_string())),
                None => (l.owner.clone(), None),
            };
            owners.entry((agent, session)).or_default().push(i);
            continue;
        }
        if sent(l, "main").is_some()
            || (nudge
                && sent(l, "owner")
                    .is_some_and(|e| now - e.at < Duration::minutes(config.owner_grace_min)))
        {
            continue;
        }
        if config.main_agent.is_empty() {
            out.push(format!("held {} (no main_agent configured)", l.id));
        } else if l.urgent {
            urgent.push(i);
        } else if quiet {
            out.push(format!("held {} (quiet hours)", l.id));
        } else if !batch_open {
            out.push(format!("held {} (next batch)", l.id));
        } else {
            batched.push(i);
        }
    }
    let mut planned = Vec::new();
    for ((agent, session), idx) in owners {
        let head = format!(
            "Attention: {} item(s) you own are past their time. Finish each and close_loop with evidence, \
or update_loop with a new check_back_at. The user hears about them in {} min if they stay open.",
            idx.len(),
            config.owner_grace_min
        );
        planned.push(claim(
            ledger, &idx, "owner", false, head, agent, session, now,
        ));
    }
    let main = |n: usize, urgent: bool| {
        format!(
            "Attention{}: {n} item(s) need the user. Close each with close_loop when handled, or remove_loop if it is wrong.",
            if urgent { " URGENT" } else { "" }
        )
    };
    let to = config.main_agent.clone();
    let session = config.main_agent_session.clone();
    if !urgent.is_empty() {
        let head = main(urgent.len(), true);
        planned.push(claim(
            ledger,
            &urgent,
            "main",
            false,
            head,
            to.clone(),
            session.clone(),
            now,
        ));
    }
    if !batched.is_empty() {
        let head = main(batched.len(), false);
        planned.push(claim(
            ledger, &batched, "main", true, head, to, session, now,
        ));
    }
    (planned, out)
}

/// Lease the items and build one message listing them.
#[allow(clippy::too_many_arguments)]
fn claim(
    ledger: &mut Ledger,
    idx: &[usize],
    stage: &str,
    batch: bool,
    head: String,
    to: String,
    session: Option<String>,
    now: DateTime<Utc>,
) -> Planned {
    let mut text = head;
    let mut items = Vec::new();
    for &i in idx {
        text.push('\n');
        let l = &mut ledger.loops[i];
        // A lease that ran out: the send may have gone out before a crash.
        l.unconfirmed |= l.sending_since.replace(now).is_some();
        items.push((l.id.clone(), stage.to_string(), l.created));
        text += &line(&ledger.loops[i], ledger, now);
    }
    Planned {
        what: What::Loops { items, batch },
        to,
        session,
        text,
    }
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

/// One item's lines in a message.
pub fn line(l: &Loop, ledger: &Ledger, now: DateTime<Utc>) -> String {
    let since = l.created.with_timezone(&Local).format("%Y-%m-%d %H:%M");
    let mut text = format!(
        "- [{}] {} (priority {}; waiting since {since}, {}; owner {}; source {})",
        l.id,
        l.title,
        priority(l, ledger, now).0,
        age(now - l.created),
        l.owner,
        if l.source.is_empty() { "-" } else { &l.source },
    );
    if let Some(g) = l
        .goal_id
        .as_deref()
        .and_then(|g| ledger.loops.iter().find(|x| x.id == g))
    {
        text += &format!("\n  Goal: {} [{}]", g.title, g.id);
        if !g.progress.is_empty() {
            text += &format!(" ({})", g.progress);
        }
    }
    if !l.expected_state.is_empty() {
        text += &format!("\n  Done when: {}", l.expected_state);
    }
    if let Some(d) = &l.reversible_default {
        text += &format!("\n  If no answer: {d} (reversible; Attention does not act on it)");
    }
    if l.unconfirmed {
        text += &format!(
            "\n  Sent before without confirmation: skip it if you already handled {}",
            l.id
        );
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse_quiet;
    use crate::ledger::tests::{t, temp_root};
    use chrono::NaiveTime;

    fn store_with(loops: Vec<Loop>) -> Store {
        let s = Store::new(temp_root("engine"));
        s.with(|l| {
            l.next = loops.len() as u64;
            l.loops = loops;
        })
        .unwrap();
        s
    }

    fn cfg() -> Config {
        Config {
            main_agent: "main".into(),
            ..Config::default()
        }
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
        tick(s, c, &mut no_orca, &mut send, now, false).unwrap();
        sent
    }

    fn item(id: &str, owner: &str, start: DateTime<Utc>) -> Loop {
        let mut l = Loop::new(id.into(), "task", &format!("title {id}"), owner, start);
        l.due = Some(start);
        l
    }

    #[test]
    fn permission_prompt_escalates_once_after_15_min() {
        let start = t("2026-12-21T02:00:00Z");
        let mut l = Loop::new("att-1".into(), "waiting-on", "proj #5: Bash", "user", start);
        l.rule = Some("permission_prompt".into());
        let s = store_with(vec![l]);
        let c = cfg();
        assert!(run(&s, &c, start + Duration::minutes(14)).is_empty());
        let sent = run(&s, &c, start + Duration::minutes(15));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "main");
        assert!(sent[0].2.contains("proj #5: Bash"));
        assert!(
            run(&s, &c, start + Duration::minutes(60)).is_empty(),
            "deduped"
        );
    }

    #[test]
    fn new_episode_escalates_again() {
        let start = t("2026-12-21T02:00:00Z");
        let mut l = Loop::new("att-1".into(), "waiting-on", "x", "user", start);
        l.rule = Some("permission_prompt".into());
        let s = store_with(vec![l]);
        let c = Config {
            batch_min: 0,
            ..cfg()
        };
        assert_eq!(run(&s, &c, start + Duration::minutes(20)).len(), 1);
        let again = start + Duration::minutes(30);
        s.with(|l| l.loops[0].created = again).unwrap();
        assert!(run(&s, &c, again + Duration::minutes(10)).is_empty());
        assert_eq!(run(&s, &c, again + Duration::minutes(15)).len(), 1);
    }

    #[test]
    fn agent_owner_first_then_main_agent_after_grace() {
        let start = t("2026-12-21T02:00:00Z");
        let mut l = Loop::new(
            "att-1".into(),
            "commitment",
            "write spec",
            "builder#5",
            start,
        );
        l.due = Some(start + Duration::minutes(30));
        let s = store_with(vec![l]);
        let c = cfg();
        assert!(run(&s, &c, start + Duration::minutes(29)).is_empty());
        let first = run(&s, &c, start + Duration::minutes(30));
        assert_eq!(
            (first[0].0.as_str(), first[0].1.as_deref()),
            ("builder", Some("5"))
        );
        assert!(run(&s, &c, start + Duration::minutes(89)).is_empty());
        let second = run(&s, &c, start + Duration::minutes(90));
        assert_eq!(second[0].0, "main");
        assert!(run(&s, &c, start + Duration::minutes(300)).is_empty());
    }

    #[test]
    fn owner_outside_owner_agents_goes_straight_to_main() {
        let start = t("2026-12-21T02:00:00Z");
        let s = store_with(vec![item("att-1", "stranger", start)]);
        let c = Config {
            owner_agents: vec!["builder".into()],
            ..cfg()
        };
        assert_eq!(run(&s, &c, start)[0].0, "main");
    }

    #[test]
    fn first_tick_batches_non_urgent_items_into_one_message() {
        let start = t("2026-12-21T02:00:00Z");
        let loops = (1..=5)
            .map(|n| item(&format!("att-{n}"), "user", start))
            .collect();
        let s = store_with(loops);
        let sent = run(&s, &cfg(), start + Duration::minutes(1));
        assert_eq!(sent.len(), 1, "one message, not five");
        assert!(sent[0].2.starts_with("Attention: 5 item(s)"));
        for n in 1..=5 {
            assert!(sent[0].2.contains(&format!("[att-{n}]")));
        }
        let ledger = s.read().unwrap();
        assert!(ledger.loops.iter().all(|l| l.escalations.len() == 1));
        assert_eq!(ledger.last_batch_at, Some(start + Duration::minutes(1)));
    }

    #[test]
    fn batch_window_holds_later_items_but_urgent_goes_at_once() {
        let start = t("2026-12-21T02:00:00Z");
        let s = store_with(vec![item("att-1", "user", start)]);
        let c = cfg();
        assert_eq!(run(&s, &c, start).len(), 1);
        s.with(|l| {
            l.loops.push(item("att-2", "user", start));
            let mut u = Loop::new("att-3".into(), "task", "fire", "builder", start);
            u.urgent = true;
            l.loops.push(u);
        })
        .unwrap();
        let sent = run(&s, &c, start + Duration::minutes(10));
        assert_eq!(sent.len(), 1, "only the urgent one, straight to main");
        assert_eq!(sent[0].0, "main");
        assert!(sent[0].2.starts_with("Attention URGENT: 1 item(s)"));
        assert!(sent[0].2.contains("[att-3]") && !sent[0].2.contains("[att-2]"));
        let later = run(&s, &c, start + Duration::minutes(30));
        assert_eq!(later.len(), 1);
        assert!(later[0].2.contains("[att-2]"));
    }

    #[test]
    fn owner_nudges_group_per_agent_session() {
        let start = t("2026-12-21T02:00:00Z");
        let s = store_with(vec![
            item("att-1", "builder#5", start),
            item("att-2", "builder#5", start),
            item("att-3", "builder#6", start),
            item("att-4", "reviewer", start),
        ]);
        let mut sent = run(&s, &cfg(), start);
        sent.sort();
        let to: Vec<(&str, Option<&str>)> = sent
            .iter()
            .map(|(a, s, _)| (a.as_str(), s.as_deref()))
            .collect();
        assert_eq!(
            to,
            [
                ("builder", Some("5")),
                ("builder", Some("6")),
                ("reviewer", None)
            ]
        );
        assert!(sent[0].2.contains("[att-1]") && sent[0].2.contains("[att-2]"));
    }

    #[test]
    fn quiet_hours_hold_main_but_not_owner_or_urgent() {
        let start = t("2026-12-21T02:00:00Z");
        let mut urgent = item("att-3", "user", start);
        urgent.urgent = true;
        let s = store_with(vec![
            item("att-1", "user", start),
            item("att-2", "builder", start),
            urgent,
        ]);
        let mut c = Config {
            quiet: parse_quiet("00:00-23:59").unwrap(),
            ..cfg()
        };
        let now = start + Duration::minutes(1);
        let local = now.with_timezone(&Local).time();
        if local >= NaiveTime::from_hms_opt(23, 59, 0).unwrap() {
            return; // the window above misses the last minute of the day
        }
        let mut sent = run(&s, &c, now);
        sent.sort();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].0, "builder");
        assert!(sent[1].2.contains("URGENT") && sent[1].2.contains("[att-3]"));
        c.quiet = None;
        let rest = run(&s, &c, now);
        assert_eq!(rest.len(), 1);
        assert!(rest[0].2.contains("[att-1]"));
    }

    #[test]
    fn reversible_default_is_due_when_stale_and_shown() {
        let start = t("2026-12-21T02:00:00Z");
        let mut l = Loop::new(
            "att-1".into(),
            "decision-needed",
            "pick a theme",
            "user",
            start,
        );
        l.reversible_default = Some("keep the current theme".into());
        let c = cfg();
        assert!(!is_due(&l, &c, start + Duration::hours(23)));
        assert!(is_due(&l, &c, start + Duration::hours(24)));
        let s = store_with(vec![l]);
        let sent = run(&s, &c, start + Duration::hours(24));
        assert!(sent[0].2.contains(
            "If no answer: keep the current theme (reversible; Attention does not act on it)"
        ));
    }

    #[test]
    fn message_names_the_goal_and_priority() {
        let start = t("2026-12-21T02:00:00Z");
        let mut g = Loop::new("att-1".into(), "goal", "ship v1", "user", start);
        g.progress = "3 of 5".into();
        let mut l = item("att-2", "user", start);
        l.goal_id = Some("att-1".into());
        let s = store_with(vec![g, l]);
        let sent = run(&s, &cfg(), start);
        assert!(sent[0].2.contains("Goal: ship v1 [att-1] (3 of 5)"));
        assert!(sent[0].2.contains("priority 120"), "{}", sent[0].2);
    }

    #[test]
    fn no_main_agent_holds_and_sends_nothing() {
        let start = t("2026-12-21T02:00:00Z");
        let s = store_with(vec![item("att-1", "user", start)]);
        let mut never = |_: &str, _: Option<&str>, _: &str| -> Result<(), String> {
            panic!("nothing to send to")
        };
        let report = tick(
            &s,
            &Config::default(),
            &mut no_orca,
            &mut never,
            start,
            false,
        )
        .unwrap();
        assert!(report.iter().any(|r| r.contains("no main_agent")));
        assert_eq!(s.read().unwrap().loops[0].sending_since, None);
    }

    #[test]
    fn snooze_and_failed_send_retry() {
        let start = t("2026-12-21T02:00:00Z");
        let mut l = Loop::new("att-1".into(), "decision-needed", "orca", "user", start);
        l.rule = Some("orca_needs_you".into());
        l.snoozed_until = Some(start + Duration::hours(10));
        let c = cfg();
        assert!(!is_due(&l, &c, start + Duration::hours(5)));
        assert!(is_due(&l, &c, start + Duration::hours(10)));
        l.snoozed_until = None;
        let s = store_with(vec![l]);
        let mut fail = |_: &str, _: Option<&str>, _: &str| Err("down".to_string());
        let report = tick(
            &s,
            &c,
            &mut no_orca,
            &mut fail,
            start + Duration::hours(5),
            false,
        )
        .unwrap();
        assert!(report.iter().any(|r| r.contains("will retry")));
        assert_eq!(
            s.read().unwrap().last_batch_at,
            None,
            "a failed batch is not counted"
        );
        assert_eq!(run(&s, &c, start + Duration::hours(5)).len(), 1);
    }

    #[test]
    fn digest_wake_is_sent_once_and_retried_on_failure() {
        let root = temp_root("digest-tick");
        let marker = root.join("marker");
        std::fs::write(&marker, "1").unwrap();
        let s = store_with(vec![]);
        let c = Config {
            triggers: vec![crate::config::Trigger {
                name: "nightly".into(),
                file: Some(marker.to_string_lossy().into()),
                ..Default::default()
            }],
            ..cfg()
        };
        let now = t("2026-12-21T02:00:00Z");
        assert!(run(&s, &c, now).is_empty(), "first reading is a baseline");
        s.with(|l| l.digest_seen.insert("nightly".into(), "0".into()))
            .unwrap();
        let mut fail = |_: &str, _: Option<&str>, _: &str| Err("down".to_string());
        tick(&s, &c, &mut no_orca, &mut fail, now, false).unwrap();
        let sent = run(&s, &c, now);
        assert_eq!(sent.len(), 1, "retried after the failure");
        assert!(sent[0].2.starts_with("Attention digest"));
        assert!(run(&s, &c, now + Duration::hours(5)).is_empty(), "deduped");
    }

    #[test]
    fn lock_is_released_while_sending() {
        let start = t("2026-12-21T02:00:00Z");
        let s = store_with(vec![item("att-1", "user", start)]);
        let c = cfg();
        let now = start + Duration::minutes(1);
        let mut slow = |_: &str, _: Option<&str>, _: &str| {
            // Another writer (a hook) gets the lock at once and its write survives.
            let began = std::time::Instant::now();
            s.with(|l| {
                let id = l.new_id();
                l.loops
                    .push(Loop::new(id, "goal", "from a hook", "user", now));
            })
            .unwrap();
            assert!(began.elapsed() < StdDuration::from_secs(1), "lock was held");
            // While this send runs, a second tick must not send it again.
            let mut again = |_: &str, _: Option<&str>, _: &str| -> Result<(), String> {
                panic!("duplicate send while the first is in flight")
            };
            tick(&s, &c, &mut no_orca, &mut again, now, false).unwrap();
            std::thread::sleep(StdDuration::from_millis(200));
            Ok(())
        };
        tick(&s, &c, &mut no_orca, &mut slow, now, false).unwrap();
        let ledger = s.read().unwrap();
        assert_eq!(ledger.loops.len(), 2, "the hook's write was not lost");
        assert_eq!(ledger.loops[0].escalations.len(), 1);
        assert_eq!(ledger.loops[0].sending_since, None);
        assert!(!s.root().join("loops.lock").exists());
    }

    #[test]
    fn a_send_never_recorded_is_retried_with_the_same_id_and_marked() {
        let start = t("2026-12-21T02:00:00Z");
        let mut l = item("att-1", "user", start);
        l.urgent = true;
        let s = store_with(vec![l]);
        // A crash after the send and before the result was saved.
        s.with(|l| plan(l, &cfg(), start)).unwrap();
        assert!(run(&s, &cfg(), start + Duration::minutes(1)).is_empty());
        let sent = run(&s, &cfg(), start + Duration::minutes(LEASE_MIN));
        assert!(sent[0].2.contains("[att-1]") && sent[0].2.contains("already handled att-1"));
        assert!(run(&s, &cfg(), start + Duration::minutes(30)).is_empty());
        assert!(!s.read().unwrap().loops[0].unconfirmed);
    }

    #[test]
    fn dry_run_changes_nothing() {
        let start = t("2026-12-21T02:00:00Z");
        let a = item("att-1", "user", start);
        let mut b = Loop::new("att-2".into(), "waiting-on", "moved", "user", start);
        let root = temp_root("dry");
        let transcript = root.join("t.jsonl");
        std::fs::write(
            &transcript,
            r#"{"type":"user","timestamp":"2026-12-21T03:00:00Z"}"#,
        )
        .unwrap();
        b.transcript = Some(transcript.to_string_lossy().into_owned());
        let s = store_with(vec![a, b]);
        let before = std::fs::read(s.root().join("loops.json")).unwrap();
        let orca = |args: &[&str]| -> Result<String, String> {
            match args[1] {
                "list" => Ok(r#"{"ok":true,"result":{"bots":[{"name":"PM"}]}}"#.into()),
                _ => Ok(r#"{"ok":true,"result":{"items":[{"number":1,"status":"needs_you","title":"x"}]}}"#.into()),
            }
        };
        let mut never = |_: &str, _: Option<&str>, _: &str| -> Result<(), String> {
            panic!("a dry run sends nothing")
        };
        let c = cfg();
        let report = tick(
            &s,
            &c,
            &mut { orca },
            &mut never,
            start + Duration::hours(5),
            true,
        )
        .unwrap();
        assert!(report.iter().any(|r| r.starts_with("opened")), "{report:?}");
        assert!(
            report.iter().any(|r| r.starts_with("closed att-2")),
            "{report:?}"
        );
        assert!(
            report
                .iter()
                .any(|r| r.starts_with("would send to main") && r.contains("[att-1]")),
            "{report:?}"
        );
        assert_eq!(std::fs::read(s.root().join("loops.json")).unwrap(), before);
    }

    #[test]
    fn tick_reports_the_missing_config_upgrade_path() {
        let start = t("2026-12-21T02:00:00Z");
        let mut legacy = Loop::new("att-1".into(), "waiting-on", "x", "owner", start);
        legacy.rule = Some("permission_prompt".into());
        let s = store_with(vec![legacy]);
        let mut never = |_: &str, _: Option<&str>, _: &str| -> Result<(), String> {
            panic!("nothing is configured to receive it")
        };
        let report = tick(
            &s,
            &Config::default(),
            &mut no_orca,
            &mut never,
            start + Duration::hours(1),
            false,
        )
        .unwrap();
        assert!(
            report.iter().any(|r| r.contains("no config.json")),
            "{report:?}"
        );
        assert!(
            report.iter().any(|r| r.contains("owned by \"owner\"")),
            "{report:?}"
        );
        // Even with user left at its default, a legacy sensor loop goes to the
        // main agent, never to an "agent" named after the old user.
        let sent = run(&s, &cfg(), start + Duration::hours(1));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "main");
    }

    fn local(s: &str) -> DateTime<Utc> {
        use chrono::TimeZone;
        let naive = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap();
        Local
            .from_local_datetime(&naive)
            .earliest()
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn morning_report_is_sent_once_per_local_day_and_survives_restarts() {
        let s = store_with(vec![]);
        let c = Config {
            morning_report_at: crate::config::parse_hhmm("07:30").unwrap(),
            ..cfg()
        };
        assert!(run(&s, &c, local("2026-12-21 07:00")).is_empty());
        // A failed send is retried on the next tick, not lost for the day.
        let mut fail = |_: &str, _: Option<&str>, _: &str| Err("down".to_string());
        let report = tick(
            &s,
            &c,
            &mut no_orca,
            &mut fail,
            local("2026-12-21 07:30"),
            false,
        )
        .unwrap();
        assert!(report
            .iter()
            .any(|r| r.contains("morning report") && r.contains("will retry")));
        let sent = run(&s, &c, local("2026-12-21 07:31"));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "main");
        assert!(sent[0]
            .2
            .starts_with("Attention morning report (2026-12-21)"));
        // Later ticks the same day, and a fresh process reading the same root,
        // send nothing more.
        assert!(run(&s, &c, local("2026-12-21 09:00")).is_empty());
        let restarted = Store::new(s.root().to_path_buf());
        assert!(run(&restarted, &c, local("2026-12-21 23:59")).is_empty());
        assert_eq!(
            restarted
                .read()
                .unwrap()
                .last_morning_report_date
                .map(|d| d.to_string()),
            Some("2026-12-21".into())
        );
        assert_eq!(run(&restarted, &c, local("2026-12-22 07:30")).len(), 1);
    }

    #[test]
    fn failing_expectation_nudges_its_owner_first_then_main_and_closes_itself() {
        let root = temp_root("expect-tick");
        let flag = root.join("healthy");
        let s = store_with(vec![]);
        let c = Config {
            expectations: vec![crate::expect::Expectation {
                id: "healthy-flag".into(),
                title: "Health flag present".into(),
                owner: "builder".into(),
                check: crate::expect::Check::FileExists {
                    path: flag.to_string_lossy().into(),
                },
                grace_min: 5,
                check_every_min: 0,
                urgent: false,
            }],
            quiet: None,
            ..cfg()
        };
        let t0 = t("2026-12-21T02:00:00Z");
        assert!(run(&s, &c, t0).is_empty(), "in grace");
        let first = run(&s, &c, t0 + Duration::minutes(5));
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].0, "builder", "the owner hears first");
        assert!(first[0].2.contains("Health flag present"));
        assert!(
            run(&s, &c, t0 + Duration::minutes(64)).is_empty(),
            "owner grace"
        );
        let second = run(&s, &c, t0 + Duration::minutes(65));
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].0, "main", "then the main agent");
        assert!(
            run(&s, &c, t0 + Duration::minutes(200)).is_empty(),
            "once per episode"
        );
        std::fs::write(&flag, "").unwrap();
        assert!(run(&s, &c, t0 + Duration::minutes(201)).is_empty());
        let ledger = s.read().unwrap();
        assert_eq!(ledger.loops.len(), 1);
        assert!(!ledger.loops[0].is_open());
        assert_eq!(
            ledger.loops[0].close_evidence.as_deref(),
            Some("expectation passed again")
        );
    }

    #[test]
    fn user_owned_or_urgent_expectation_goes_straight_to_main() {
        let missing = temp_root("expect-urgent").join("absent");
        let rule = |id: &str, owner: &str, urgent: bool| crate::expect::Expectation {
            id: id.into(),
            title: format!("rule {id}"),
            owner: owner.into(),
            check: crate::expect::Check::FileExists {
                path: missing.to_string_lossy().into(),
            },
            grace_min: 0,
            check_every_min: 0,
            urgent,
        };
        let s = store_with(vec![]);
        let c = Config {
            expectations: vec![rule("mine", "user", false), rule("fire", "builder", true)],
            quiet: None,
            ..cfg()
        };
        let mut sent = run(&s, &c, t("2026-12-21T02:00:00Z"));
        sent.sort();
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert!(sent.iter().all(|m| m.0 == "main"));
        assert!(sent
            .iter()
            .any(|m| m.2.contains("URGENT") && m.2.contains("rule fire")));
    }

    #[test]
    fn a_command_flooding_stderr_does_not_hang_until_the_timeout() {
        // ~1 MB to stderr, far past any OS pipe buffer (64 KB on Linux and
        // macOS, 4 KB-64 KB on Windows), then a failing exit.
        let argv: Vec<String> = if cfg!(windows) {
            [
                "powershell",
                "-NoProfile",
                "-Command",
                "[Console]::Error.Write('e' * 1048576); exit 3",
            ]
            .map(String::from)
            .to_vec()
        } else {
            [
                "sh",
                "-c",
                "head -c 1048576 /dev/zero | tr '\\0' e >&2; exit 3",
            ]
            .map(String::from)
            .to_vec()
        };
        let started = Instant::now();
        let err = run_command(&argv, StdDuration::from_secs(20)).unwrap_err();
        assert!(!err.contains("timed out"), "{}", &err[..err.len().min(200)]);
        assert!(err.contains("eeee") && err.len() < STDERR_TAIL + 200);
        assert!(started.elapsed() < StdDuration::from_secs(20));
        // And stdout plus stderr together, succeeding.
        let both: Vec<String> = if cfg!(windows) {
            [
                "powershell",
                "-NoProfile",
                "-Command",
                "[Console]::Error.Write('e' * 1048576); [Console]::Out.Write('ok')",
            ]
            .map(String::from)
            .to_vec()
        } else {
            [
                "sh",
                "-c",
                "head -c 1048576 /dev/zero | tr '\\0' e >&2; printf ok",
            ]
            .map(String::from)
            .to_vec()
        };
        assert_eq!(
            run_command(&both, StdDuration::from_secs(20)).unwrap(),
            "ok"
        );
    }

    #[test]
    fn wake_sender_without_a_channel_fails_loudly() {
        let c = cfg();
        let mut send = wake_sender(&c);
        assert!(send("main", None, "x")
            .unwrap_err()
            .contains("no wake_channel"));
    }
}
