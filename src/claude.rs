//! Sensor 2a: Claude Code `Notification` and `Stop` hooks, and `setup`,
//! which installs them without touching anyone else's hooks.

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};

use crate::config::Config;
use crate::ledger::{replace, Ledger, Loop, Store};
use crate::shell;

const TAIL: u64 = 512 * 1024;

/// The last `TAIL` bytes of a transcript, as JSON lines (first, cut line dropped).
fn tail_lines(path: &str) -> Vec<Value> {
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
struct Hook {
    event: &'static str,
    matcher: Option<&'static str>,
    verb: &'static str,
    /// Seconds before the agent gives up on it.
    timeout: u64,
}

const HOOKS: &[Hook] = &[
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

/// Whether `command` is `<path>/attention hook <verb> [--root DIR]`, exactly.
fn is_ours(command: &str, verb: &str) -> bool {
    let Some(words) = shell::words(command) else {
        return false;
    };
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let ([exe, "hook", v] | [exe, "hook", v, "--root", _]) = words[..] else {
        return false;
    };
    let name = exe.rsplit(['/', '\\']).next().unwrap_or(exe);
    v == verb && (name == "attention" || name.eq_ignore_ascii_case("attention.exe"))
}

/// Add Attention's hooks to a settings value; idempotent. Returns what changed,
/// or an error when the value is not laid out as hook settings are.
/// `options` (such as ` --root DIR`) ends every command.
pub fn install(settings: &mut Value, exe: &str, options: &str) -> Result<Vec<String>, String> {
    let mut changes = Vec::new();
    let all = settings
        .as_object_mut()
        .ok_or("the top level is not an object")?
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or("\"hooks\" is not an object")?;
    for hook in HOOKS {
        let (event, matcher) = (hook.event, hook.matcher);
        let command = format!("{exe} hook {}{options}", hook.verb);
        let groups = all
            .entry(event)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or(format!("hooks.{event} is not a list"))?;
        let mut found = false;
        for g in groups.iter_mut() {
            let ours = g["matcher"].as_str().filter(|m| !m.is_empty()) == matcher;
            let entries = g
                .get_mut("hooks")
                .and_then(Value::as_array_mut)
                .ok_or(format!("a hooks.{event} entry has no \"hooks\" list"))?;
            for h in entries.iter_mut().filter(|_| ours) {
                if !h["command"].as_str().is_some_and(|c| is_ours(c, hook.verb)) {
                    continue;
                }
                found = true;
                // Everything setup manages, so an older entry is brought up to
                // date; the user's own additions stay.
                let managed =
                    json!({ "type": "command", "command": command, "timeout": hook.timeout });
                let was = h.clone();
                for (key, value) in managed.as_object().expect("an object") {
                    h[key] = value.clone();
                }
                h.as_object_mut().expect("has a command").remove("async");
                if *h != was {
                    changes.push(format!("updated {event} {}", matcher.unwrap_or("*")));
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
    Ok(changes)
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

/// `attention setup [--plan] [--settings FILE] [--root DIR]`.
pub fn setup(path: &Path, exe: &str, options: &str, plan: bool) -> Result<String, String> {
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
    let changes = install(&mut settings, exe, options)
        .map_err(|e| format!("{}: {e}; nothing changed", path.display()))?;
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
    let failed = |e: std::io::Error| format!("{}: {e}", path.display());
    // Through a symlink, so a linked settings file stays linked.
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let temp = target.with_extension("json.attention-tmp");
    if original.is_none() {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(failed)?;
        }
    }
    fs::write(&temp, text).map_err(failed)?;
    if original.is_some() {
        let permissions = fs::metadata(&target).map_err(failed)?.permissions();
        fs::set_permissions(&temp, permissions).map_err(failed)?;
        fs::copy(&target, free_backup(&target)).map_err(failed)?;
    }
    replace(&temp, &target)?;
    Ok(format!("{}: {}", path.display(), changes.join(", ")))
}

/// `<file>.attention-bak`, or the first free `.attention-bak.N`: an earlier
/// backup is never overwritten.
fn free_backup(path: &Path) -> PathBuf {
    let numbered = (1..).map(|n| path.with_extension(format!("json.attention-bak.{n}")));
    std::iter::once(path.with_extension("json.attention-bak"))
        .chain(numbered)
        .find(|p| !p.exists())
        .expect("endless")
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
        let first = install(&mut s, "C:/bin/attention.exe", "").unwrap();
        assert_eq!(first.len(), 3);
        assert!(install(&mut s, "C:/bin/attention.exe", "")
            .unwrap()
            .is_empty());
        assert_eq!(s["hooks"]["Stop"].as_array().unwrap().len(), 2);
        assert_eq!(s["hooks"]["Notification"].as_array().unwrap().len(), 3);
        assert_eq!(
            s["hooks"]["Stop"][0]["hooks"][0]["command"],
            "C:/tools/other-tool.exe hook stop"
        );
        assert_eq!(s.as_object().unwrap().keys().next().unwrap(), "model");
        let moved = install(&mut s, "D:/new/attention.exe", "").unwrap();
        assert_eq!(moved.len(), 3);
        assert!(moved.iter().all(|c| c.starts_with("updated")));
    }

    #[test]
    fn install_leaves_commands_that_only_look_like_ours() {
        let theirs = [
            "attention-metrics hook stop",
            "/opt/attention/run hook stop",
            "attention hook stop --verbose",
            "echo attention hook stop",
            "attention hook stop && beep",
        ];
        let entries: Vec<Value> = theirs
            .iter()
            .map(|c| json!({ "hooks": [{ "type": "command", "command": c }] }))
            .collect();
        let mut s = json!({ "hooks": { "Stop": entries } });
        install(&mut s, "/bin/attention", "").unwrap();
        for (i, c) in theirs.iter().enumerate() {
            assert_eq!(s["hooks"]["Stop"][i]["hooks"][0]["command"], *c);
        }
        // Ours in any earlier spelling is updated, not doubled.
        for old in [
            "C:\\bin\\attention.exe hook stop",
            "\"C:/a b/attention.exe\" hook stop --root \"/x y\"",
            "'/a b/attention' hook stop",
        ] {
            let mut s = json!({ "hooks": { "Stop": [{ "hooks": [{ "command": old }] }] } });
            install(&mut s, "/bin/attention", " --root /r").unwrap();
            assert_eq!(s["hooks"]["Stop"].as_array().unwrap().len(), 1);
            let command = &s["hooks"]["Stop"][0]["hooks"][0]["command"];
            assert_eq!(command, "/bin/attention hook stop --root /r");
        }
        // Timeout and execution mode too; the user's own keys stay.
        let old = json!({ "type": "command", "command": "attention hook stop",
            "timeout": 15, "async": true, "statusMessage": "mine" });
        let mut s = json!({ "hooks": { "Stop": [{ "hooks": [old] }] } });
        let changed = install(&mut s, "attention", "").unwrap();
        assert!(changed.contains(&"updated Stop *".to_string()));
        assert_eq!(
            s["hooks"]["Stop"][0]["hooks"][0],
            json!({ "type": "command", "command": "attention hook stop",
                "timeout": 5, "statusMessage": "mine" })
        );
        assert!(install(&mut s, "attention", "").unwrap().is_empty());
    }

    #[test]
    fn setup_refuses_an_unexpected_layout_and_keeps_every_backup() {
        let root = temp_root("layout");
        let path = root.join("hooks.json");
        for text in [
            "[]",
            r#"{"hooks": []}"#,
            r#"{"hooks": {"Stop": {}}}"#,
            r#"{"hooks": {"Stop": ["beep"]}}"#,
            r#"{"hooks": {"Stop": [{"hooks": "beep"}]}}"#,
            "{ not json",
        ] {
            fs::write(&path, text).unwrap();
            assert!(setup(&path, "attention", "", false).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
            assert_eq!(fs::read_dir(&root).unwrap().count(), 1, "nothing else");
        }
        fs::write(&path, r#"{"first": 1}"#).unwrap();
        setup(&path, "attention", "", false).unwrap();
        let second = fs::read_to_string(&path).unwrap();
        setup(&path, "/new/attention", "", false).unwrap();
        let read = |name: &str| fs::read_to_string(root.join(name)).unwrap();
        assert_eq!(read("hooks.json.attention-bak"), r#"{"first": 1}"#);
        assert_eq!(read("hooks.json.attention-bak.1"), second);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 3, "no temp file left");
    }

    #[test]
    fn setup_writes_backup_and_plan_writes_nothing() {
        let root = temp_root("setup");
        let path = root.join("settings.json");
        fs::write(&path, "\u{feff}{\"theme\": \"dark\"}").unwrap();
        let plan = setup(&path, "attention", "", true).unwrap();
        assert!(plan.starts_with("would change"));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "\u{feff}{\"theme\": \"dark\"}"
        );
        setup(&path, "attention", "", false).unwrap();
        assert!(root.join("settings.json.attention-bak").exists());
        assert!(setup(&path, "attention", "", false)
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
        setup(&path, exe, "", false).unwrap();
        let s: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            s["hooks"]["Stop"][0]["hooks"][0]["command"],
            format!("{exe} hook stop")
        );
        assert_eq!(
            s["hooks"]["Notification"][0]["hooks"][0]["command"],
            format!("{exe} hook notification")
        );
        assert!(setup(&path, exe, "", false)
            .unwrap()
            .ends_with("already installed"));
        // Moving the binary (e.g. to /usr/local/bin) updates in place.
        let mut v = s.clone();
        let moved = install(&mut v, "/usr/local/bin/attention", "").unwrap();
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
