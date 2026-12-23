//! Sensor 2a: Claude Code `Notification` and `Stop` hooks, and `setup`,
//! which installs them without touching anyone else's hooks.

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};

use crate::config::Config;
use crate::ledger::{Ledger, Loop, Store};

const TAIL: u64 = 512 * 1024;

/// The last `TAIL` bytes of a transcript, as JSON lines (first, cut line dropped).
pub fn tail_lines(path: &str) -> Vec<Value> {
    let Ok(mut f) = fs::File::open(path) else {
        return Vec::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(TAIL);
    if f.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    let _ = f.read_to_end(&mut bytes);
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = text.lines().collect();
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    lines
        .iter()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// Text of the last assistant entry that has any.
pub fn last_assistant_text(path: &str) -> String {
    for v in tail_lines(path).iter().rev() {
        if v["type"] != "assistant" {
            continue;
        }
        let text: Vec<&str> = v["message"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect();
        if !text.is_empty() {
            return text.join("\n");
        }
    }
    String::new()
}

/// What the message asks the user for, if anything: its lines starting with
/// one of `prefixes` (configured `ask_prefixes`), or a last line ending in a
/// question mark.
pub fn asks_user(text: &str, prefixes: &[String]) -> Option<String> {
    let marked: Vec<&str> = text
        .lines()
        .filter_map(|l| {
            let l = l.trim();
            prefixes.iter().find_map(|p| l.strip_prefix(p.as_str()))
        })
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let found = if !marked.is_empty() {
        marked.join("; ")
    } else {
        let last = text.lines().map(str::trim).rfind(|l| !l.is_empty())?;
        last.ends_with('?').then(|| last.to_string())?
    };
    Some(found.chars().take(200).collect())
}

/// Whether the session wrote a user or assistant entry after `since`.
pub fn moved_on(path: &str, since: DateTime<Utc>) -> bool {
    tail_lines(path).iter().any(|v| {
        (v["type"] == "user" || v["type"] == "assistant")
            && v["timestamp"]
                .as_str()
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                .is_some_and(|t| t.with_timezone(&Utc) > since + Duration::seconds(1))
    })
}

/// The lucid-dream session number, read from its presence file.
pub fn session_number(lucid_root: Option<&Path>, session_id: &str) -> Option<u64> {
    let dir = lucid_root?.join(".lucid").join("presence").join("claude");
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(stem) = name
            .strip_prefix("id-")
            .and_then(|n| n.strip_suffix(".json"))
        else {
            continue;
        };
        if stem.len() >= 8 && session_id.starts_with(stem) {
            let v: Value = serde_json::from_str(&fs::read_to_string(entry.path()).ok()?).ok()?;
            return v["number"].as_u64();
        }
    }
    None
}

fn label(config: &Config, input: &Value) -> (String, String) {
    let sid = input["session_id"].as_str().unwrap_or("").to_string();
    let project = input["cwd"]
        .as_str()
        .map(|c| c.trim_end_matches(['/', '\\']))
        .and_then(|c| c.rsplit(['/', '\\']).next())
        .filter(|p| !p.is_empty())
        .unwrap_or("claude")
        .to_string();
    let who = match session_number(config.lucid_root.as_deref(), &sid) {
        Some(n) => format!("#{n}"),
        None => sid.chars().take(8).collect(),
    };
    (sid, format!("{project} {who}"))
}

/// Open or refresh the loop for `key`; `what` is (kind, rule, title).
fn upsert(
    ledger: &mut Ledger,
    key: &str,
    (kind, rule, title): (&str, &str, String),
    input: &Value,
    owner: &str,
    new_episode: bool,
    now: DateTime<Utc>,
) -> String {
    if ledger.by_key(key).is_none() {
        let id = ledger.new_id();
        let mut l = Loop::new(id, kind, "", owner, now);
        l.key = Some(key.into());
        l.origin = "sensor".into();
        ledger.loops.push(l);
    } else if new_episode {
        ledger.by_key(key).unwrap().created = now;
    }
    let l = ledger.by_key(key).unwrap();
    l.title = title;
    l.rule = Some(rule.into());
    l.source = format!("claude:{}", input["session_id"].as_str().unwrap_or(""));
    l.transcript = input["transcript_path"].as_str().map(String::from);
    l.last_activity = now;
    l.id.clone()
}

/// `attention hook notification`.
pub fn on_notification(
    store: &Store,
    config: &Config,
    input: &Value,
    now: DateTime<Utc>,
) -> Result<(), String> {
    let message = input["message"].as_str().unwrap_or("").trim().to_string();
    let kind = match input["notification_type"].as_str() {
        Some(k) => k.to_string(),
        None if message.contains("permission") => "permission_prompt".into(),
        None if message.contains("waiting for your input") => "idle_prompt".into(),
        None => return Ok(()),
    };
    let (sid, who) = label(config, input);
    if sid.is_empty() {
        return Ok(());
    }
    match kind.as_str() {
        "permission_prompt" => {
            let what = if message.is_empty() {
                "a permission prompt".to_string()
            } else {
                message
            };
            store.with(|l| {
                let what = ("waiting-on", "permission_prompt", format!("{who}: {what}"));
                upsert(
                    l,
                    &format!("claude:perm:{sid}"),
                    what,
                    input,
                    &config.user,
                    true,
                    now,
                )
            })?;
        }
        "idle_prompt" => {
            // Sent after every finished turn: only a turn that asks the user counts.
            let transcript = input["transcript_path"].as_str().unwrap_or("");
            let Some(ask) = asks_user(&last_assistant_text(transcript), &config.ask_prefixes)
            else {
                return Ok(());
            };
            store.with(|l| {
                let what = ("decision-needed", "idle_prompt", format!("{who}: {ask}"));
                upsert(
                    l,
                    &format!("claude:idle:{sid}"),
                    what,
                    input,
                    &config.user,
                    false,
                    now,
                )
            })?;
        }
        _ => {}
    }
    Ok(())
}

/// `attention hook stop`: the turn ended, so a permission prompt is over.
/// The turn's last message decides the idle loop: still asking the user keeps it
/// (a different question starts a new episode), anything else closes it.
pub fn on_stop(
    store: &Store,
    config: &Config,
    input: &Value,
    now: DateTime<Utc>,
) -> Result<(), String> {
    let (sid, who) = label(config, input);
    if sid.is_empty() {
        return Ok(());
    }
    let transcript = input["transcript_path"].as_str().unwrap_or("");
    let ask = asks_user(&last_assistant_text(transcript), &config.ask_prefixes);
    store.with(|ledger| {
        if let Some(l) = ledger.by_key(&format!("claude:perm:{sid}")) {
            l.close("turn ended", now);
        }
        let key = format!("claude:idle:{sid}");
        match ask {
            Some(ask) => {
                let title = format!("{who}: {ask}");
                let changed = ledger.by_key(&key).is_some_and(|l| l.title != title);
                let what = ("decision-needed", "idle_prompt", title);
                upsert(ledger, &key, what, input, &config.user, changed, now);
            }
            None => {
                if let Some(l) = ledger.by_key(&key) {
                    l.close("turn ended with nothing for the user", now);
                }
            }
        }
    })
}

/// A hook entry `setup` installs; it runs `attention hook <verb>`.
pub struct Hook {
    pub event: &'static str,
    pub matcher: Option<&'static str>,
    pub verb: &'static str,
    /// Seconds before the agent gives up on it.
    pub timeout: u64,
}

pub const HOOKS: &[Hook] = &[
    Hook {
        event: "Notification",
        matcher: Some("permission_prompt"),
        verb: "notification",
        timeout: 5,
    },
    Hook {
        event: "Notification",
        matcher: Some("idle_prompt"),
        verb: "notification",
        timeout: 5,
    },
    Hook {
        event: "Stop",
        matcher: None,
        verb: "stop",
        timeout: 5,
    },
];

fn is_ours(command: &str, verb: &str) -> bool {
    command.contains("attention")
        && command
            .split_once(" hook ")
            .is_some_and(|(_, rest)| rest.split(' ').next() == Some(verb))
}

/// Add Attention's hooks to a settings value; idempotent. Returns what changed.
/// `options` (such as ` --root DIR`) ends every command.
pub fn install(settings: &mut Value, hooks: &[Hook], exe: &str, options: &str) -> Vec<String> {
    let mut changes = Vec::new();
    if !settings.is_object() {
        *settings = json!({});
    }
    if !settings["hooks"].is_object() {
        settings["hooks"] = json!({});
    }
    for hook in hooks {
        let (event, matcher) = (hook.event, hook.matcher);
        let command = format!("{exe} hook {}{options}", hook.verb);
        let groups = &mut settings["hooks"][event];
        if !groups.is_array() {
            *groups = json!([]);
        }
        let groups = groups.as_array_mut().unwrap();
        let mut found = false;
        for g in groups.iter_mut() {
            if g["matcher"].as_str().filter(|m| !m.is_empty()) != matcher {
                continue;
            }
            for h in g["hooks"].as_array_mut().into_iter().flatten() {
                let Some(c) = h["command"].as_str() else {
                    continue;
                };
                if is_ours(c, hook.verb) {
                    found = true;
                    if c != command {
                        h["command"] = json!(command);
                        changes.push(format!("updated {event} {}", matcher.unwrap_or("*")));
                    }
                }
            }
        }
        if !found {
            let entry = json!({ "type": "command", "command": command, "timeout": hook.timeout });
            let group = match matcher {
                Some(m) => json!({ "matcher": m, "hooks": [entry] }),
                None => json!({ "hooks": [entry] }),
            };
            groups.push(group);
            changes.push(format!("added {event} {}", matcher.unwrap_or("*")));
        }
    }
    changes
}

pub fn settings_path() -> Option<PathBuf> {
    settings_under(std::env::var_os("USERPROFILE"), std::env::var_os("HOME"))
}

/// `<home>/.claude/settings.json`: `USERPROFILE` on Windows, `HOME` elsewhere
/// (macOS and Linux have no `USERPROFILE`); an empty value is ignored.
fn settings_under(
    profile: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    let home = profile
        .filter(|p| !p.is_empty())
        .or(home.filter(|h| !h.is_empty()))?;
    Some(PathBuf::from(home).join(".claude").join("settings.json"))
}

/// `attention setup [--codex] [--plan] [--settings FILE] [--root DIR]`.
pub fn setup(
    path: &Path,
    hooks: &[Hook],
    exe: &str,
    options: &str,
    plan: bool,
) -> Result<String, String> {
    let original = match fs::read_to_string(path) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let mut settings: Value = match &original {
        Some(t) => serde_json::from_str(t.trim_start_matches('\u{feff}'))
            .map_err(|e| format!("{} is not valid JSON: {e}", path.display()))?,
        None => json!({}),
    };
    let changes = install(&mut settings, hooks, exe, options);
    if changes.is_empty() {
        return Ok(format!("{}: hooks already installed", path.display()));
    }
    let text = serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())? + "\n";
    if plan {
        return Ok(format!(
            "would change {}: {}\n{text}",
            path.display(),
            changes.join(", ")
        ));
    }
    if let Some(t) = &original {
        fs::write(path.with_extension("json.attention-bak"), t).map_err(|e| e.to_string())?;
    } else if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    fs::write(path, text).map_err(|e| e.to_string())?;
    Ok(format!("{}: {}", path.display(), changes.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::tests::{t, temp_root};

    fn transcript(dir: &Path, lines: &[Value]) -> String {
        let p = dir.join("t.jsonl");
        let text: Vec<String> = lines.iter().map(Value::to_string).collect();
        fs::write(&p, text.join("\n") + "\n").unwrap();
        p.to_string_lossy().into_owned()
    }

    fn said(text: &str, at: &str) -> Value {
        json!({ "type": "assistant", "timestamp": at,
            "message": { "content": [{ "type": "text", "text": text }] } })
    }

    fn ask_config() -> Config {
        Config {
            ask_prefixes: vec!["ASK:".into()],
            ..Config::default()
        }
    }

    #[test]
    fn asks_user_filters_ordinary_turns() {
        let p = ask_config().ask_prefixes;
        assert_eq!(asks_user("Done. Tests pass.", &p), None);
        assert_eq!(asks_user("Merge it?\n", &p), Some("Merge it?".into()));
        assert_eq!(
            asks_user(
                "PR open.\nASK: approve merge\nASK: pick a vendor\nNOTE: x",
                &p
            ),
            Some("approve merge; pick a vendor".into())
        );
        assert_eq!(asks_user("Is it? Yes. All done.", &p), None);
        assert_eq!(
            asks_user("PR open.\nASK: approve merge", &[]),
            None,
            "no prefixes configured"
        );
    }

    #[test]
    fn permission_then_stop() {
        let root = temp_root("claude");
        let store = Store::new(root.clone());
        let mut config = Config::default();
        let lucid = root.join("lucid");
        let presence = lucid.join(".lucid/presence/claude");
        fs::create_dir_all(&presence).unwrap();
        fs::write(
            presence.join("id-abcdef12-3456-7890-abcd-ef1234567.json"),
            r#"{"number":5}"#,
        )
        .unwrap();
        config.lucid_root = Some(lucid);
        let now = t("2026-12-21T02:00:00Z");
        let input = json!({ "session_id": "abcdef12-3456-7890-abcd-ef12345678901", "cwd": "D:\\work\\proj",
            "notification_type": "permission_prompt", "message": "Claude needs your permission to use Bash" });
        on_notification(&store, &config, &input, now).unwrap();
        on_notification(&store, &config, &input, now + Duration::minutes(3)).unwrap();
        let l = store.read().unwrap().loops;
        assert_eq!(l.len(), 1, "one loop per session");
        assert_eq!(
            l[0].title,
            "proj #5: Claude needs your permission to use Bash"
        );
        assert_eq!(
            l[0].created,
            now + Duration::minutes(3),
            "each prompt is a new episode"
        );
        on_stop(&store, &config, &input, now + Duration::minutes(4)).unwrap();
        assert_eq!(
            store.read().unwrap().loops[0].close_evidence.as_deref(),
            Some("turn ended")
        );
    }

    #[test]
    fn idle_prompt_only_when_the_user_is_asked() {
        let root = temp_root("idle");
        let store = Store::new(root.clone());
        let config = ask_config();
        let now = t("2026-12-21T02:00:00Z");
        let plain = transcript(&root, &[said("All tests pass.", "2026-12-21T01:59:00Z")]);
        let input = |path: &str| {
            json!({ "session_id": "s1234567", "cwd": "/home/someone/attention",
            "notification_type": "idle_prompt", "transcript_path": path,
            "message": "Claude is waiting for your input" })
        };
        on_notification(&store, &config, &input(&plain), now).unwrap();
        assert!(store.read().unwrap().loops.is_empty());

        let asking = transcript(
            &root,
            &[said("PR up.\nASK: approve merge", "2026-12-21T01:59:00Z")],
        );
        on_notification(&store, &config, &input(&asking), now).unwrap();
        let l = &store.read().unwrap().loops[0];
        assert_eq!(l.title, "attention s1234567: approve merge");
        assert_eq!(l.rule.as_deref(), Some("idle_prompt"));
        assert!(!moved_on(&asking, now));
        let replied = transcript(
            &root,
            &[
                said("PR up.\nASK: approve merge", "2026-12-21T01:59:00Z"),
                json!({ "type": "user", "timestamp": "2026-12-21T02:30:00Z", "message": { "content": "yes" } }),
            ],
        );
        assert!(moved_on(&replied, now));
    }

    #[test]
    fn install_is_idempotent_and_keeps_other_hooks() {
        let mut s = json!({ "model": "sonnet", "hooks": {
            "Stop": [{ "hooks": [{ "type": "command", "command": "C:/tools/other-tool.exe hook stop" }] }],
            "Notification": [{ "matcher": "", "hooks": [{ "type": "command", "command": "beep" }] }] } });
        let first = install(&mut s, HOOKS, "C:/bin/attention.exe", "");
        assert_eq!(first.len(), 3);
        assert!(install(&mut s, HOOKS, "C:/bin/attention.exe", "").is_empty());
        assert_eq!(s["hooks"]["Stop"].as_array().unwrap().len(), 2);
        assert_eq!(s["hooks"]["Notification"].as_array().unwrap().len(), 3);
        assert_eq!(
            s["hooks"]["Stop"][0]["hooks"][0]["command"],
            "C:/tools/other-tool.exe hook stop"
        );
        assert_eq!(s.as_object().unwrap().keys().next().unwrap(), "model");
        let moved = install(&mut s, HOOKS, "D:/new/attention.exe", "");
        assert_eq!(moved.len(), 3);
        assert!(moved.iter().all(|c| c.starts_with("updated")));
    }

    #[test]
    fn setup_writes_backup_and_plan_writes_nothing() {
        let root = temp_root("setup");
        let path = root.join("settings.json");
        fs::write(&path, "\u{feff}{\"theme\": \"dark\"}").unwrap();
        let plan = setup(&path, HOOKS, "attention", "", true).unwrap();
        assert!(plan.starts_with("would change"));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "\u{feff}{\"theme\": \"dark\"}"
        );
        setup(&path, HOOKS, "attention", "", false).unwrap();
        assert!(root.join("settings.json.attention-bak").exists());
        assert!(setup(&path, HOOKS, "attention", "", false)
            .unwrap()
            .ends_with("already installed"));
    }

    #[test]
    fn posix_home_and_exe_paths() {
        let p = settings_under(None, Some("/Users/pat".into())).unwrap();
        let parts: Vec<String> = p.iter().map(|c| c.to_string_lossy().into_owned()).collect();
        assert_eq!(parts[parts.len() - 2..], [".claude", "settings.json"]);
        assert!(p.starts_with("/Users/pat"));
        let empty = settings_under(Some("".into()), Some("/home/pat".into())).unwrap();
        assert!(empty.starts_with("/home/pat"));
        assert_eq!(settings_under(None, None), None);
        // A fresh macOS or Linux home: no ~/.claude yet, a POSIX exe path.
        let root = temp_root("posix");
        let path = root.join("home").join(".claude").join("settings.json");
        let exe = "/Users/pat/.cargo/bin/attention";
        setup(&path, HOOKS, exe, "", false).unwrap();
        let s: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            s["hooks"]["Stop"][0]["hooks"][0]["command"],
            format!("{exe} hook stop")
        );
        assert_eq!(
            s["hooks"]["Notification"][0]["hooks"][0]["command"],
            format!("{exe} hook notification")
        );
        assert!(setup(&path, HOOKS, exe, "", false)
            .unwrap()
            .ends_with("already installed"));
        // Moving the binary (e.g. to /usr/local/bin) updates in place.
        let mut v = s.clone();
        let moved = install(&mut v, HOOKS, "/usr/local/bin/attention", "");
        assert!(moved.len() == 3 && moved.iter().all(|c| c.starts_with("updated")));
    }

    #[test]
    fn stop_keeps_a_loop_that_still_asks_and_closes_one_that_does_not() {
        let root = temp_root("stop");
        let store = Store::new(root.clone());
        let config = ask_config();
        let now = t("2026-12-21T02:00:00Z");
        let input = |path: &str| {
            json!({ "session_id": "s7654321", "cwd": "/w/attention",
            "notification_type": "idle_prompt", "transcript_path": path })
        };
        let asking = transcript(&root, &[said("ASK: approve merge", "2026-12-21T01:59:00Z")]);
        on_notification(&store, &config, &input(&asking), now).unwrap();
        let first = store.read().unwrap().loops[0].clone();

        // Stop on a turn that still asks the same thing: kept, same episode.
        on_stop(&store, &config, &input(&asking), now + Duration::minutes(5)).unwrap();
        let kept = store.read().unwrap().loops[0].clone();
        assert!(kept.is_open());
        assert_eq!(kept.created, first.created);
        assert_eq!(kept.last_activity, now + Duration::minutes(5));

        // Stop on a turn that asks something new: kept, new episode.
        let other = transcript(&root, &[said("Which vendor?", "2026-12-21T02:09:00Z")]);
        on_stop(&store, &config, &input(&other), now + Duration::minutes(10)).unwrap();
        let l = store.read().unwrap().loops[0].clone();
        assert!(l.is_open() && l.title.ends_with("Which vendor?"));
        assert_eq!(l.created, now + Duration::minutes(10));

        // Stop on a turn with no question: closed.
        let done = transcript(&root, &[said("Merged. All green.", "2026-12-21T02:19:00Z")]);
        on_stop(&store, &config, &input(&done), now + Duration::minutes(20)).unwrap();
        let l = store.read().unwrap().loops[0].clone();
        assert_eq!(
            l.close_evidence.as_deref(),
            Some("turn ended with nothing for the user")
        );
        assert_eq!(store.read().unwrap().loops.len(), 1);
    }
}
