//! MCP: JSON-RPC handling and the ledger tools.

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::config::Config;
use crate::engine;
use crate::ledger::{parse_time, Ledger, Loop, Store, KINDS, ORIGINS};
use crate::priority::{priority, ranked};

pub fn handle(store: &Store, config: &Config, msg: &Value, now: DateTime<Utc>) -> Option<Value> {
    let id = msg.get("id").cloned()?; // notifications get no reply
    let method = msg["method"].as_str().unwrap_or("");
    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": msg["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "attention", "version": env!("CARGO_PKG_VERSION") },
            "instructions": "The user's open-loops ledger: goals, tasks, commitments, decisions and waits. add_loop when the user says they will do, cancel, pay, reply to or sign up for something (kind task, origin stated_by_user, owner the user, due if mentioned), when you promise something, need a decision from the user, wait on someone, or infer a task or goal (origin inferred_by_agent); close_loop with evidence when done; remove_loop when the user says an item is wrong. new_since_last_report and mark_reported drive the daily report. Plain-code timers escalate stale items to the owner, then to the main agent."
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_list() })),
        "tools/call" => {
            let name = msg["params"]["name"].as_str().unwrap_or("");
            let args = msg["params"]["arguments"].clone();
            Ok(match call(store, config, name, &args, now) {
                Ok(text) => json!({ "content": [{ "type": "text", "text": text }] }),
                Err(text) => {
                    json!({ "content": [{ "type": "text", "text": text }], "isError": true })
                }
            })
        }
        _ => Err(json!({ "code": -32601, "message": format!("unknown method: {method}") })),
    };
    Some(match result {
        Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
        Err(e) => json!({ "jsonrpc": "2.0", "id": id, "error": e }),
    })
}

fn tool_list() -> Value {
    let time = "RFC 3339, or +30m / +2h / +1d from now.";
    let fields = json!({
        "kind": { "type": "string", "enum": KINDS },
        "title": { "type": "string" },
        "owner": { "type": "string", "description": "The user's configured name, an agent (agent or agent#session), or orca:<bot>." },
        "source": { "type": "string", "description": "Session, bot item, note or link it came from." },
        "origin": { "type": "string", "enum": ORIGINS, "description": "stated_by_user, or inferred_by_agent (default)." },
        "goal_id": { "type": ["string", "null"], "description": "The open goal this item serves; null clears it." },
        "risk": { "type": "boolean", "description": "Money, legal or safety at stake." },
        "urgent": { "type": "boolean", "description": "Escalate now, outside the batch and quiet hours." },
        "progress_metric": { "type": "string", "description": "Goals only: what measures progress." },
        "progress": { "type": "string", "description": "Goals only: the latest reading." },
        "reversible_default": { "type": ["string", "null"], "description": "What will be assumed if nobody answers. Reversible items only: refused for risk items and for money, delete or send actions. Attention never acts on it." },
        "due": { "type": "string", "description": time },
        "check_back_at": { "type": "string", "description": time },
        "expected_state": { "type": "string", "description": "What done looks like." }
    });
    let mut update = fields.clone();
    update["id"] = json!({ "type": "string" });
    update["status"] = json!({ "type": "string", "enum": ["open", "claimed"] });
    update["claim"] = json!({ "type": "boolean", "description": "Take the loop: status claimed, owner set to `owner`." });
    json!([
        { "name": "add_loop", "description": "Add an item: a goal, a task, something promised, a decision the user owes, or something waited on.",
          "inputSchema": { "type": "object", "properties": fields, "required": ["kind", "title", "owner"] } },
        { "name": "update_loop", "description": "Change an item's fields (goal progress too), or claim it.",
          "inputSchema": { "type": "object", "properties": update, "required": ["id"] } },
        { "name": "close_loop", "description": "Close an item. Evidence is required: why it is done (a PR URL, a reply, a result).",
          "inputSchema": { "type": "object", "properties": {
              "id": { "type": "string" }, "evidence": { "type": "string" } }, "required": ["id", "evidence"] } },
        { "name": "remove_loop", "description": "Strike out items the user says are wrong (often inferred ones). One call, one or many ids.",
          "inputSchema": { "type": "object", "properties": {
              "id": { "type": "string" }, "ids": { "type": "array", "items": { "type": "string" } },
              "reason": { "type": "string" } } } },
        { "name": "list_due", "description": "Open items whose timer has fired, highest priority first. all: true lists every open item.",
          "inputSchema": { "type": "object", "properties": { "all": { "type": "boolean" } } } },
        { "name": "list_goals", "description": "Open goals with their progress and their open items, highest priority first.",
          "inputSchema": { "type": "object", "properties": {} } },
        { "name": "new_since_last_report", "description": "Open items made since the last report, highest priority first, the number closed since, and as_of to pass to mark_reported.",
          "inputSchema": { "type": "object", "properties": {} } },
        { "name": "mark_reported", "description": "Move the report cursor to as_of (from new_since_last_report; default now).",
          "inputSchema": { "type": "object", "properties": { "as_of": { "type": "string" } } } }
    ])
}

fn text(args: &Value, key: &str) -> Option<String> {
    args[key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn time(args: &Value, key: &str, now: DateTime<Utc>) -> Result<Option<DateTime<Utc>>, String> {
    text(args, key).map(|t| parse_time(&t, now)).transpose()
}

fn flag(args: &Value, key: &str) -> Result<Option<bool>, String> {
    match &args[key] {
        Value::Null => Ok(None),
        Value::Bool(b) => Ok(Some(*b)),
        _ => Err(format!("{key} must be true or false")),
    }
}

/// Words that mark an action that must never be a default: money, deleting
/// or sending. Matched as whole words; any `$` counts too.
const NOT_REVERSIBLE: &[&str] = &[
    "pay",
    "pays",
    "paid",
    "paying",
    "payment",
    "buy",
    "buys",
    "bought",
    "sell",
    "sells",
    "sold",
    "purchase",
    "transfer",
    "wire",
    "money",
    "refund",
    "delete",
    "deletes",
    "deleted",
    "deleting",
    "remove",
    "removes",
    "removed",
    "removing",
    "send",
    "sends",
    "sent",
    "sending",
    "email",
    "emailed",
    "post",
    "posted",
    "publish",
    "published",
];

fn reversible(text: &str) -> bool {
    let lower = text.to_lowercase();
    !lower.contains('$')
        && !lower
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| NOT_REVERSIBLE.contains(&w))
}

/// Copy the given fields onto `l` and check the result against the ledger.
fn apply(l: &mut Loop, args: &Value, ledger: &Ledger, now: DateTime<Utc>) -> Result<(), String> {
    for (key, field) in [
        ("kind", &mut l.kind),
        ("title", &mut l.title),
        ("owner", &mut l.owner),
        ("source", &mut l.source),
        ("expected_state", &mut l.expected_state),
        ("origin", &mut l.origin),
        ("progress_metric", &mut l.progress_metric),
    ] {
        if let Some(v) = text(args, key) {
            *field = v;
        }
    }
    if let Some(p) = text(args, "progress") {
        if p != l.progress {
            l.progress = p;
            l.progress_at = Some(now);
        }
    }
    for (key, field) in [
        ("goal_id", &mut l.goal_id),
        ("reversible_default", &mut l.reversible_default),
    ] {
        match &args[key] {
            Value::Null if args.get(key).is_some() => *field = None,
            Value::String(s) if s.trim().is_empty() => *field = None,
            Value::String(s) => *field = Some(s.trim().to_string()),
            _ => {}
        }
    }
    if let Some(b) = flag(args, "risk")? {
        l.risk = b;
    }
    if let Some(b) = flag(args, "urgent")? {
        l.urgent = b;
    }
    if let Some(d) = time(args, "due", now)? {
        l.due = Some(d);
    }
    if let Some(c) = time(args, "check_back_at", now)? {
        l.check_back_at = Some(c);
    }
    if !KINDS.contains(&l.kind.as_str()) {
        return Err(format!("kind must be one of {}", KINDS.join(", ")));
    }
    if !ORIGINS.contains(&l.origin.as_str()) {
        return Err(format!("origin must be one of {}", ORIGINS.join(", ")));
    }
    if l.kind == "goal" {
        if l.goal_id.is_some() {
            return Err("a goal cannot serve another goal".into());
        }
    } else if !l.progress_metric.is_empty() || !l.progress.is_empty() {
        return Err("progress_metric and progress are for goals".into());
    }
    if let Some(g) = &l.goal_id {
        let open_goal = ledger
            .loops
            .iter()
            .any(|x| &x.id == g && x.kind == "goal" && x.is_open());
        if !open_goal {
            return Err(format!("goal_id {g} is not an open goal"));
        }
    }
    if let Some(d) = &l.reversible_default {
        if l.risk {
            return Err("no reversible_default on a risk item: it needs the user".into());
        }
        if !reversible(d) {
            return Err("reversible_default may not involve money, deleting or sending".into());
        }
    }
    Ok(())
}

/// A goal may not end while open items still serve it, unless those items
/// end in the same call (`ids` lists every item being ended).
fn refuse_open_children(ledger: &Ledger, ids: &[String]) -> Result<(), String> {
    for id in ids {
        let children: Vec<&str> = ledger
            .loops
            .iter()
            .filter(|l| l.is_open() && l.goal_id.as_deref() == Some(id) && !ids.contains(&l.id))
            .map(|l| l.id.as_str())
            .collect();
        if !children.is_empty() {
            return Err(format!(
                "{id} still has open items: {}. Close, remove or relink them (update_loop goal_id null) first, or remove them in the same call",
                children.join(", ")
            ));
        }
    }
    Ok(())
}

/// An item as a tool shows it: its fields plus its computed priority.
fn view(l: &Loop, ledger: &Ledger, now: DateTime<Utc>) -> Value {
    let (score, why) = priority(l, ledger, now);
    let mut v = serde_json::to_value(l).unwrap_or_default();
    v["priority"] = json!(score);
    v["priority_reasons"] = json!(why);
    v
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

pub fn call(
    store: &Store,
    config: &Config,
    name: &str,
    args: &Value,
    now: DateTime<Utc>,
) -> Result<String, String> {
    match name {
        "add_loop" => {
            let kind = text(args, "kind").ok_or("kind is required")?;
            let title = text(args, "title").ok_or("title is required")?;
            let owner = text(args, "owner").ok_or("owner is required")?;
            store.with(|ledger| {
                let mut l = Loop::new(String::new(), &kind, &title, &owner, now);
                apply(&mut l, args, ledger, now)?;
                l.id = ledger.new_id();
                ledger.loops.push(l.clone());
                Ok(pretty(&view(&l, ledger, now)))
            })?
        }
        "update_loop" => {
            let id = text(args, "id").ok_or("id is required")?;
            if let Some(status) = text(args, "status") {
                if status != "open" && status != "claimed" {
                    return Err("status must be open or claimed; use close_loop to close".into());
                }
            }
            store.with(|ledger| {
                let at = ledger
                    .loops
                    .iter()
                    .position(|l| l.id == id)
                    .ok_or(format!("no loop {id}"))?;
                if !ledger.loops[at].is_open() {
                    return Err(format!("{id} is closed"));
                }
                let mut l = ledger.loops[at].clone();
                apply(&mut l, args, ledger, now)?;
                if l.goal_id.as_deref() == Some(id.as_str()) {
                    return Err("an item cannot serve itself".into());
                }
                if l.kind != "goal"
                    && ledger
                        .loops
                        .iter()
                        .any(|x| x.is_open() && x.goal_id.as_deref() == Some(id.as_str()))
                {
                    return Err(format!("{id} has items linked to it; it must stay a goal"));
                }
                if let Some(status) = text(args, "status") {
                    l.status = status;
                }
                if args["claim"] == true {
                    l.status = "claimed".into();
                }
                l.last_activity = now;
                ledger.loops[at] = l;
                Ok(pretty(&view(&ledger.loops[at], ledger, now)))
            })?
        }
        "close_loop" => {
            let id = text(args, "id").ok_or("id is required")?;
            let evidence = text(args, "evidence").ok_or("evidence is required to close a loop")?;
            store.with(|ledger| {
                let open = ledger.loops.iter().find(|l| l.id == id).map(Loop::is_open);
                match open {
                    None => return Err(format!("no loop {id}")),
                    Some(false) => return Err(format!("{id} is already closed")),
                    Some(true) => {}
                }
                refuse_open_children(ledger, std::slice::from_ref(&id))?;
                let l = ledger.get_mut(&id).expect("checked");
                l.close(&evidence, now);
                Ok(pretty(&serde_json::to_value(&*l).unwrap_or_default()))
            })?
        }
        "remove_loop" => {
            let mut ids: Vec<String> = args["ids"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| {
                    v.as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                })
                .collect();
            ids.extend(text(args, "id"));
            ids.dedup();
            if ids.is_empty() {
                return Err("id or ids is required".into());
            }
            let evidence = match text(args, "reason") {
                Some(r) => format!("struck out by the user: {r}"),
                None => "struck out by the user".into(),
            };
            store.with(|ledger| {
                let bad: Vec<&str> = ids
                    .iter()
                    .filter(|id| !ledger.loops.iter().any(|l| &l.id == *id && l.is_open()))
                    .map(String::as_str)
                    .collect();
                if !bad.is_empty() {
                    return Err(format!("not open, nothing struck: {}", bad.join(", ")));
                }
                refuse_open_children(ledger, &ids)?;
                for id in &ids {
                    let l = ledger.get_mut(id).expect("checked");
                    l.close(&evidence, now);
                    l.struck = true;
                }
                Ok(format!("struck {}", ids.join(", ")))
            })?
        }
        "list_due" => {
            let all = args["all"] == true;
            let ledger = store.read()?;
            let shown: Vec<Value> = ranked(
                &ledger,
                |l| l.is_open() && (all || engine::is_due(l, config, now)),
                now,
            )
            .into_iter()
            .map(|(l, _, _)| view(l, &ledger, now))
            .collect();
            Ok(pretty(&json!(shown)))
        }
        "list_goals" => {
            let ledger = store.read()?;
            let goals: Vec<Value> = ledger
                .loops
                .iter()
                .filter(|g| g.kind == "goal" && g.is_open())
                .map(|g| {
                    let items: Vec<Value> = ranked(
                        &ledger,
                        |l| l.is_open() && l.goal_id.as_deref() == Some(g.id.as_str()),
                        now,
                    )
                    .into_iter()
                    .map(|(l, _, _)| view(l, &ledger, now))
                    .collect();
                    let mut v = view(g, &ledger, now);
                    v["items"] = json!(items);
                    v
                })
                .collect();
            Ok(pretty(&json!(goals)))
        }
        "new_since_last_report" => {
            let ledger = store.read()?;
            let since = ledger.reported_at;
            let after = |t: DateTime<Utc>| since.is_none_or(|s| t > s);
            let new: Vec<Value> = ranked(&ledger, |l| l.is_open() && after(l.created_at()), now)
                .into_iter()
                .map(|(l, _, _)| view(l, &ledger, now))
                .collect();
            let closed = ledger
                .loops
                .iter()
                .filter(|l| !l.is_open() && after(l.last_activity))
                .count();
            Ok(pretty(&json!({
                "as_of": now,
                "since": since,
                "new": new,
                "closed_since": closed,
            })))
        }
        "mark_reported" => {
            let as_of = time(args, "as_of", now)?.unwrap_or(now);
            if as_of > now {
                return Err("as_of is in the future".into());
            }
            store.with(|ledger| {
                ledger.reported_at = Some(as_of);
            })?;
            Ok(format!("reported up to {}", as_of.to_rfc3339()))
        }
        _ => Err(format!("unknown tool: {name}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::tests::{t, temp_root};

    fn setup() -> (Store, Config) {
        (Store::new(temp_root("tools")), Config::default())
    }

    fn ok(s: &Store, c: &Config, tool: &str, args: Value, now: DateTime<Utc>) -> Value {
        let out = call(s, c, tool, &args, now).unwrap();
        serde_json::from_str(&out).unwrap_or(Value::String(out))
    }

    fn err(s: &Store, c: &Config, tool: &str, args: Value, now: DateTime<Utc>) -> String {
        call(s, c, tool, &args, now).unwrap_err()
    }

    #[test]
    fn add_claim_close_with_evidence() {
        let (s, c) = setup();
        let now = t("2026-12-21T00:00:00Z");
        let made = ok(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "commitment", "title": "ship spec", "owner": "builder#5", "due": "+1h" }),
            now,
        );
        assert_eq!(made["id"], "att-1");
        assert_eq!(made["origin"], "inferred_by_agent");
        assert_eq!(made["created_at"], made["created"]);
        ok(
            &s,
            &c,
            "update_loop",
            json!({ "id": "att-1", "claim": true, "owner": "reviewer" }),
            now,
        );
        let l = s.read().unwrap().loops[0].clone();
        assert_eq!(
            (l.status.as_str(), l.owner.as_str()),
            ("claimed", "reviewer")
        );
        err(&s, &c, "close_loop", json!({ "id": "att-1" }), now);
        err(
            &s,
            &c,
            "close_loop",
            json!({ "id": "att-1", "evidence": "  " }),
            now,
        );
        ok(
            &s,
            &c,
            "close_loop",
            json!({ "id": "att-1", "evidence": "PR #1" }),
            now,
        );
        let l = s.read().unwrap().loops[0].clone();
        assert_eq!(l.close_evidence.as_deref(), Some("PR #1"));
        err(
            &s,
            &c,
            "update_loop",
            json!({ "id": "att-1", "title": "x" }),
            now,
        );
    }

    #[test]
    fn rejects_bad_kind_status_origin_and_flags() {
        let (s, c) = setup();
        let now = Utc::now();
        err(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "todo", "title": "a", "owner": "user" }),
            now,
        );
        err(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "task", "title": "a", "owner": "user", "origin": "guessed" }),
            now,
        );
        err(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "task", "title": "a", "owner": "user", "risk": "yes" }),
            now,
        );
        ok(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "goal", "title": "a", "owner": "user" }),
            now,
        );
        err(
            &s,
            &c,
            "update_loop",
            json!({ "id": "att-1", "status": "closed" }),
            now,
        );
        assert_eq!(s.read().unwrap().next, 1, "a refused add uses no id");
    }

    #[test]
    fn goals_and_tasks_link_and_progress_is_tracked() {
        let (s, c) = setup();
        let now = t("2026-12-21T00:00:00Z");
        let g = ok(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "goal", "title": "run a 10k", "owner": "user",
            "origin": "stated_by_user", "progress_metric": "longest run (km)", "progress": "3" }),
            now,
        );
        assert_eq!(g["origin"], "stated_by_user");
        assert_eq!(g["progress_at"], json!(now));
        ok(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "task", "title": "buy shoes", "owner": "user",
            "goal_id": "att-1", "due": "+2h" }),
            now,
        );
        ok(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "task", "title": "stretch", "owner": "user",
            "goal_id": "att-1" }),
            now,
        );
        ok(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "task", "title": "unrelated", "owner": "user" }),
            now,
        );
        // Bad links.
        err(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "task", "title": "x", "owner": "user", "goal_id": "att-9" }),
            now,
        );
        err(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "task", "title": "x", "owner": "user", "goal_id": "att-4" }),
            now,
        );
        err(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "goal", "title": "x", "owner": "user", "goal_id": "att-1" }),
            now,
        );
        err(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "task", "title": "x", "owner": "user", "progress": "1" }),
            now,
        );
        err(
            &s,
            &c,
            "update_loop",
            json!({ "id": "att-1", "kind": "task" }),
            now,
        );

        let later = now + chrono::Duration::hours(1);
        ok(
            &s,
            &c,
            "update_loop",
            json!({ "id": "att-1", "progress": "5" }),
            later,
        );
        let goals = ok(&s, &c, "list_goals", json!({}), later);
        assert_eq!(goals.as_array().unwrap().len(), 1);
        assert_eq!(goals[0]["progress"], "5");
        assert_eq!(goals[0]["progress_at"], json!(later));
        let items = goals[0]["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["title"], "buy shoes", "due soon ranks first");
        assert_eq!(items[0]["priority"], 80);
        // Unlinking with null.
        ok(
            &s,
            &c,
            "update_loop",
            json!({ "id": "att-3", "goal_id": null }),
            later,
        );
        assert_eq!(s.read().unwrap().loops[2].goal_id, None);
    }

    #[test]
    fn remove_loop_strikes_one_or_many_in_one_call() {
        let (s, c) = setup();
        let now = t("2026-12-21T00:00:00Z");
        for n in 0..3 {
            ok(
                &s,
                &c,
                "add_loop",
                json!({ "kind": "task", "title": format!("guess {n}"), "owner": "user" }),
                now,
            );
        }
        assert!(err(&s, &c, "remove_loop", json!({}), now).contains("required"));
        assert!(err(
            &s,
            &c,
            "remove_loop",
            json!({ "ids": ["att-1", "att-9"] }),
            now
        )
        .contains("att-9"));
        assert!(
            s.read().unwrap().loops.iter().all(Loop::is_open),
            "all or nothing"
        );
        let out = call(
            &s,
            &c,
            "remove_loop",
            &json!({ "ids": ["att-1", "att-2"], "reason": "never said that" }),
            now,
        )
        .unwrap();
        assert_eq!(out, "struck att-1, att-2");
        ok(&s, &c, "remove_loop", json!({ "id": "att-3" }), now);
        let ledger = s.read().unwrap();
        assert!(ledger.loops.iter().all(|l| l.struck && !l.is_open()));
        assert_eq!(
            ledger.loops[0].close_evidence.as_deref(),
            Some("struck out by the user: never said that")
        );
        assert_eq!(
            ledger.loops[2].close_evidence.as_deref(),
            Some("struck out by the user")
        );
    }

    #[test]
    fn a_goal_with_open_items_cannot_be_closed_or_removed() {
        let (s, c) = setup();
        let now = t("2026-12-21T00:00:00Z");
        ok(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "goal", "title": "g", "owner": "user" }),
            now,
        );
        ok(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "task", "title": "a", "owner": "user", "goal_id": "att-1" }),
            now,
        );
        ok(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "task", "title": "b", "owner": "user", "goal_id": "att-1" }),
            now,
        );
        let e = err(
            &s,
            &c,
            "close_loop",
            json!({ "id": "att-1", "evidence": "done" }),
            now,
        );
        assert!(e.contains("att-2, att-3"), "{e}");
        let e = err(&s, &c, "remove_loop", json!({ "id": "att-1" }), now);
        assert!(e.contains("att-2, att-3"), "{e}");
        let e = err(
            &s,
            &c,
            "remove_loop",
            json!({ "ids": ["att-1", "att-2"] }),
            now,
        );
        assert!(e.contains("att-3") && !e.contains("att-2,"), "{e}");
        assert!(
            s.read().unwrap().loops.iter().all(Loop::is_open),
            "nothing changed"
        );
        // Ending the children first, or in the same call, lets the goal end.
        ok(
            &s,
            &c,
            "close_loop",
            json!({ "id": "att-2", "evidence": "done" }),
            now,
        );
        ok(
            &s,
            &c,
            "update_loop",
            json!({ "id": "att-3", "goal_id": null }),
            now,
        );
        ok(
            &s,
            &c,
            "close_loop",
            json!({ "id": "att-1", "evidence": "done" }),
            now,
        );
        ok(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "goal", "title": "g2", "owner": "user" }),
            now,
        );
        ok(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "task", "title": "c", "owner": "user", "goal_id": "att-4" }),
            now,
        );
        ok(
            &s,
            &c,
            "remove_loop",
            json!({ "ids": ["att-4", "att-5"] }),
            now,
        );
        let ledger = s.read().unwrap();
        assert!(ledger
            .loops
            .iter()
            .filter(|l| l.id != "att-3")
            .all(|l| !l.is_open()));
    }

    #[test]
    fn report_cursor_shows_only_new_items() {
        let (s, c) = setup();
        let day1 = t("2026-12-21T00:00:00Z");
        ok(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "task", "title": "old", "owner": "user" }),
            day1,
        );
        ok(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "task", "title": "gone", "owner": "user" }),
            day1,
        );
        let first = ok(&s, &c, "new_since_last_report", json!({}), day1);
        assert_eq!(first["new"].as_array().unwrap().len(), 2);
        assert_eq!(first["since"], Value::Null);
        // An item made between the report and mark_reported waits for the next one.
        let between = day1 + chrono::Duration::minutes(1);
        ok(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "task", "title": "between", "owner": "user" }),
            between,
        );
        ok(
            &s,
            &c,
            "mark_reported",
            json!({ "as_of": first["as_of"] }),
            between,
        );
        let day2 = day1 + chrono::Duration::days(1);
        ok(
            &s,
            &c,
            "close_loop",
            json!({ "id": "att-2", "evidence": "done" }),
            day2,
        );
        ok(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "task", "title": "risky", "owner": "user", "risk": true }),
            day2,
        );
        let second = ok(&s, &c, "new_since_last_report", json!({}), day2);
        let titles: Vec<&str> = second["new"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["title"].as_str().unwrap())
            .collect();
        assert_eq!(titles, ["risky", "between"], "by priority");
        assert_eq!(second["closed_since"], 1);
        err(&s, &c, "mark_reported", json!({ "as_of": "+1h" }), day2);
        ok(&s, &c, "mark_reported", json!({}), day2);
        let third = ok(&s, &c, "new_since_last_report", json!({}), day2);
        assert!(third["new"].as_array().unwrap().is_empty());
    }

    #[test]
    fn reversible_default_refuses_risk_money_deletes_and_sends() {
        let (s, c) = setup();
        let now = Utc::now();
        let add = |extra: Value| {
            let mut a = json!({ "kind": "decision-needed", "title": "x", "owner": "user" });
            for (k, v) in extra.as_object().unwrap() {
                a[k] = v.clone();
            }
            call(&s, &c, "add_loop", &a, now)
        };
        assert!(add(json!({ "reversible_default": "keep the draft layout" })).is_ok());
        assert!(
            add(json!({ "reversible_default": "use the default theme", "risk": true })).is_err()
        );
        for bad in [
            "pay the invoice",
            "Delete the old branch",
            "send the email",
            "spend $20",
            "sell half",
        ] {
            assert!(add(json!({ "reversible_default": bad })).is_err(), "{bad}");
        }
        assert!(
            add(json!({ "reversible_default": "postpone to Monday" })).is_ok(),
            "whole words only"
        );
        ok(
            &s,
            &c,
            "update_loop",
            json!({ "id": "att-1", "reversible_default": null }),
            now,
        );
        assert_eq!(s.read().unwrap().loops[0].reversible_default, None);
    }

    #[test]
    fn list_due_is_ranked_and_shows_priority() {
        let (s, c) = setup();
        let now = t("2026-12-21T00:00:00Z");
        ok(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "task", "title": "later", "owner": "user", "due": "+2h" }),
            now,
        );
        ok(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "task", "title": "soon", "owner": "user", "check_back_at": "+10m" }),
            now,
        );
        ok(
            &s,
            &c,
            "add_loop",
            json!({ "kind": "task", "title": "fire", "owner": "user", "urgent": true }),
            now,
        );
        let later = now + chrono::Duration::minutes(30);
        let due = ok(&s, &c, "list_due", json!({}), later);
        let titles: Vec<&str> = due
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["title"].as_str().unwrap())
            .collect();
        assert_eq!(titles, ["fire", "soon"]);
        assert_eq!(due[0]["priority"], 80);
        assert_eq!(due[0]["priority_reasons"][0], "+80 urgent");
        let all = ok(&s, &c, "list_due", json!({ "all": true }), later);
        assert_eq!(all.as_array().unwrap().len(), 3);
    }

    #[test]
    fn json_rpc_shapes() {
        let (s, c) = setup();
        let now = Utc::now();
        let init = handle(
            &s,
            &c,
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
            now,
        )
        .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "attention");
        assert!(handle(
            &s,
            &c,
            &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            now
        )
        .is_none());
        let list = handle(
            &s,
            &c,
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
            now,
        )
        .unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 8);
        let bad = handle(
            &s,
            &c,
            &json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "close_loop", "arguments": { "id": "att-9", "evidence": "x" } } }),
            now,
        )
        .unwrap();
        assert_eq!(bad["result"]["isError"], true);
    }
}
