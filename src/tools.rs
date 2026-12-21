//! MCP: JSON-RPC handling and the four loop tools.

use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::engine::{self, Config};
use crate::ledger::{parse_time, Loop, Store, KINDS};

pub fn handle(store: &Store, config: &Config, msg: &Value, now: DateTime<Utc>) -> Option<Value> {
    let id = msg.get("id").cloned()?; // notifications get no reply
    let method = msg["method"].as_str().unwrap_or("");
    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": msg["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "attention", "version": env!("CARGO_PKG_VERSION") },
            "instructions": "JK's open-loops ledger. add_loop when you promise something, need a decision from JK, or wait on someone; close_loop with evidence when done. Plain-code timers escalate stale loops to the owner, then to JK."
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
    let fields = json!({
        "kind": { "type": "string", "enum": KINDS },
        "title": { "type": "string" },
        "owner": { "type": "string", "description": "jk, an agent (claude, codex, grok, duet), an agent session (claude#5), or orca:<bot>" },
        "source": { "type": "string", "description": "Session, bot item or link it came from." },
        "due": { "type": "string", "description": "RFC 3339, or +30m / +2h / +1d from now." },
        "check_back_at": { "type": "string", "description": "RFC 3339, or +30m / +2h / +1d from now." },
        "expected_state": { "type": "string", "description": "What done looks like." }
    });
    let mut update = fields.clone();
    update["id"] = json!({ "type": "string" });
    update["status"] = json!({ "type": "string", "enum": ["open", "claimed"] });
    update["claim"] = json!({ "type": "boolean", "description": "Take the loop: status claimed, owner set to `owner`." });
    json!([
        { "name": "add_loop", "description": "Open a loop: something promised, a decision JK owes, something waited on, or a goal.",
          "inputSchema": { "type": "object", "properties": fields, "required": ["kind", "title", "owner"] } },
        { "name": "update_loop", "description": "Change a loop's fields, or claim it.",
          "inputSchema": { "type": "object", "properties": update, "required": ["id"] } },
        { "name": "close_loop", "description": "Close a loop. Evidence is required: why it is done (a PR URL, a reply, a result).",
          "inputSchema": { "type": "object", "properties": {
              "id": { "type": "string" }, "evidence": { "type": "string" } }, "required": ["id", "evidence"] } },
        { "name": "list_due", "description": "Open loops whose timer has fired (past due, past check-back, or stale past their rule's threshold). all: true lists every open loop.",
          "inputSchema": { "type": "object", "properties": { "all": { "type": "boolean" } } } }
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
            if !KINDS.contains(&kind.as_str()) {
                return Err(format!("kind must be one of {}", KINDS.join(", ")));
            }
            let title = text(args, "title").ok_or("title is required")?;
            let owner = text(args, "owner").ok_or("owner is required")?;
            let due = time(args, "due", now)?;
            let check_back_at = time(args, "check_back_at", now)?;
            let made = store.with(|ledger| {
                let mut l = Loop::new(ledger.new_id(), &kind, &title, &owner, now);
                l.source = text(args, "source").unwrap_or_default();
                l.expected_state = text(args, "expected_state").unwrap_or_default();
                l.due = due;
                l.check_back_at = check_back_at;
                ledger.loops.push(l.clone());
                l
            })?;
            Ok(to_json(&made))
        }
        "update_loop" => {
            let id = text(args, "id").ok_or("id is required")?;
            let due = time(args, "due", now)?;
            let check_back_at = time(args, "check_back_at", now)?;
            if let Some(kind) = text(args, "kind") {
                if !KINDS.contains(&kind.as_str()) {
                    return Err(format!("kind must be one of {}", KINDS.join(", ")));
                }
            }
            if let Some(status) = text(args, "status") {
                if status != "open" && status != "claimed" {
                    return Err("status must be open or claimed; use close_loop to close".into());
                }
            }
            store.with(|ledger| {
                let l = ledger.get_mut(&id).ok_or(format!("no loop {id}"))?;
                if !l.is_open() {
                    return Err(format!("{id} is closed"));
                }
                for (key, field) in [
                    ("kind", &mut l.kind),
                    ("title", &mut l.title),
                    ("owner", &mut l.owner),
                    ("source", &mut l.source),
                    ("expected_state", &mut l.expected_state),
                    ("status", &mut l.status),
                ] {
                    if let Some(v) = text(args, key) {
                        *field = v;
                    }
                }
                if args["claim"] == true {
                    l.status = "claimed".into();
                }
                if due.is_some() {
                    l.due = due;
                }
                if check_back_at.is_some() {
                    l.check_back_at = check_back_at;
                }
                l.last_activity = now;
                Ok(to_json(l))
            })?
        }
        "close_loop" => {
            let id = text(args, "id").ok_or("id is required")?;
            let evidence = text(args, "evidence").ok_or("evidence is required to close a loop")?;
            store.with(|ledger| {
                let l = ledger.get_mut(&id).ok_or(format!("no loop {id}"))?;
                if !l.is_open() {
                    return Err(format!("{id} is already closed"));
                }
                l.close(&evidence, now);
                Ok(to_json(l))
            })?
        }
        "list_due" => {
            let all = args["all"] == true;
            let ledger = store.read()?;
            let shown: Vec<&Loop> = ledger
                .loops
                .iter()
                .filter(|l| l.is_open() && (all || engine::is_due(l, config, now)))
                .collect();
            Ok(serde_json::to_string_pretty(&shown).unwrap_or_default())
        }
        _ => Err(format!("unknown tool: {name}")),
    }
}

fn to_json(l: &Loop) -> String {
    serde_json::to_string_pretty(l).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::tests::{t, temp_root};

    fn setup() -> (Store, Config) {
        (Store::new(temp_root("tools")), Config::default())
    }

    #[test]
    fn add_claim_close_with_evidence() {
        let (s, c) = setup();
        let now = t("2026-12-21T00:00:00Z");
        let made = call(
            &s,
            &c,
            "add_loop",
            &json!({ "kind": "commitment", "title": "ship spec",
            "owner": "claude#5", "due": "+1h" }),
            now,
        )
        .unwrap();
        assert!(made.contains("\"att-1\""));
        call(
            &s,
            &c,
            "update_loop",
            &json!({ "id": "att-1", "claim": true, "owner": "codex" }),
            now,
        )
        .unwrap();
        let l = s.read().unwrap().loops[0].clone();
        assert_eq!((l.status.as_str(), l.owner.as_str()), ("claimed", "codex"));
        assert!(call(&s, &c, "close_loop", &json!({ "id": "att-1" }), now).is_err());
        assert!(call(
            &s,
            &c,
            "close_loop",
            &json!({ "id": "att-1", "evidence": "  " }),
            now
        )
        .is_err());
        call(
            &s,
            &c,
            "close_loop",
            &json!({ "id": "att-1", "evidence": "PR #1" }),
            now,
        )
        .unwrap();
        let l = s.read().unwrap().loops[0].clone();
        assert_eq!(l.close_evidence.as_deref(), Some("PR #1"));
        assert!(call(
            &s,
            &c,
            "update_loop",
            &json!({ "id": "att-1", "title": "x" }),
            now
        )
        .is_err());
    }

    #[test]
    fn rejects_bad_kind_and_status() {
        let (s, c) = setup();
        let now = Utc::now();
        assert!(call(
            &s,
            &c,
            "add_loop",
            &json!({ "kind": "todo", "title": "a", "owner": "jk" }),
            now
        )
        .is_err());
        call(
            &s,
            &c,
            "add_loop",
            &json!({ "kind": "goal", "title": "a", "owner": "jk" }),
            now,
        )
        .unwrap();
        assert!(call(
            &s,
            &c,
            "update_loop",
            &json!({ "id": "att-1", "status": "closed" }),
            now
        )
        .is_err());
    }

    #[test]
    fn list_due_shows_only_fired_timers() {
        let (s, c) = setup();
        let now = t("2026-12-21T00:00:00Z");
        call(
            &s,
            &c,
            "add_loop",
            &json!({ "kind": "goal", "title": "later", "owner": "jk", "due": "+2h" }),
            now,
        )
        .unwrap();
        call(
            &s,
            &c,
            "add_loop",
            &json!({ "kind": "goal", "title": "soon", "owner": "jk", "check_back_at": "+10m" }),
            now,
        )
        .unwrap();
        let later = now + chrono::Duration::minutes(30);
        let due = call(&s, &c, "list_due", &json!({}), later).unwrap();
        assert!(due.contains("soon") && !due.contains("later"));
        let all = call(&s, &c, "list_due", &json!({ "all": true }), later).unwrap();
        assert!(all.contains("later"));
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
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 4);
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
