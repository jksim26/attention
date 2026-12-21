//! The digest step: notice new material (a marker file, a log folder, a
//! command's output) and wake the main agent to read it. Attention itself
//! reads nothing but timestamps and a fingerprint.

use std::fs;
use std::path::Path;
use std::time::{Duration as StdDuration, UNIX_EPOCH};

use chrono::{DateTime, Duration, Utc};
use sha2::{Digest, Sha256};

use crate::config::{Config, Trigger};
use crate::engine::{run_command, Planned, What};
use crate::ledger::Ledger;

const MAX_ENTRIES: usize = 20_000;
const COMMAND_TIMEOUT: StdDuration = StdDuration::from_secs(30);

fn mtime_ms(path: &Path) -> Option<u128> {
    let m = fs::metadata(path).ok()?.modified().ok()?;
    Some(m.duration_since(UNIX_EPOCH).ok()?.as_millis())
}

/// The newest modified time under `dir`, walking at most `MAX_ENTRIES`.
fn newest_under(dir: &Path) -> Option<u128> {
    let mut stack = vec![dir.to_path_buf()];
    let mut seen = 0;
    let mut newest = None;
    while let Some(d) = stack.pop() {
        for entry in fs::read_dir(&d).into_iter().flatten().flatten() {
            seen += 1;
            if seen > MAX_ENTRIES {
                return newest;
            }
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push(path),
                Ok(t) if t.is_file() => newest = newest.max(mtime_ms(&path)),
                _ => {}
            }
        }
    }
    newest
}

/// A trigger's current reading; `None` when there is nothing to read yet.
pub fn read(trigger: &Trigger) -> Result<Option<String>, String> {
    if let Some(file) = &trigger.file {
        return Ok(mtime_ms(Path::new(file)).map(|m| m.to_string()));
    }
    if let Some(dir) = &trigger.dir {
        return Ok(newest_under(Path::new(dir)).map(|m| m.to_string()));
    }
    let argv = trigger.command.as_deref().unwrap_or_default();
    let out = run_command(argv, COMMAND_TIMEOUT)?;
    let out = out.trim();
    Ok((!out.is_empty()).then(|| {
        Sha256::digest(out.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }))
}

/// Every trigger's reading; a failed one is reported and left out.
pub fn read_all(config: &Config) -> (Vec<(String, String)>, Vec<String>) {
    let mut readings = Vec::new();
    let mut report = Vec::new();
    for t in &config.triggers {
        match read(t) {
            Ok(Some(r)) => readings.push((t.name.clone(), r)),
            Ok(None) => {}
            Err(e) => report.push(format!("digest {}: {e}", t.name)),
        }
    }
    (readings, report)
}

/// Decide whether to wake the main agent, and claim the wake.
pub fn plan(
    ledger: &mut Ledger,
    config: &Config,
    readings: &[(String, String)],
    lease_min: i64,
    now: DateTime<Utc>,
) -> (Option<Planned>, Vec<String>) {
    let mut report = Vec::new();
    let mut fresh = Vec::new();
    for (name, reading) in readings {
        match ledger.digest_seen.get(name) {
            None => {
                ledger.digest_seen.insert(name.clone(), reading.clone());
                report.push(format!("digest {name}: first reading recorded"));
            }
            Some(seen) if seen != reading => fresh.push((name.clone(), reading.clone())),
            Some(_) => {}
        }
    }
    if fresh.is_empty() {
        return (None, report);
    }
    let names: Vec<&str> = fresh.iter().map(|(n, _)| n.as_str()).collect();
    if config.main_agent.is_empty() {
        report.push(format!(
            "digest: new material ({}) but no main_agent configured",
            names.join(", ")
        ));
        return (None, report);
    }
    if ledger
        .digest_sending_since
        .is_some_and(|s| now - s < Duration::minutes(lease_min))
    {
        return (None, report);
    }
    if let Some(at) = ledger.digest_sent_at {
        let next = at + Duration::minutes(config.digest_min_interval_min);
        if now < next {
            report.push(format!(
                "digest held until {} (min interval)",
                next.format("%H:%M UTC")
            ));
            return (None, report);
        }
    }
    ledger.digest_sending_since = Some(now);
    let source = if config.memory_source.is_empty() {
        "your memory sources".to_string()
    } else {
        config.memory_source.clone()
    };
    let text = format!(
        "Attention digest: new material ({}).\nRead {source} and record new goals and tasks with add_loop \
(origin inferred_by_agent, source naming where you read it). Update goal progress with update_loop. \
Do this silently: do not message the user.",
        names.join(", ")
    );
    let planned = Planned {
        what: What::Digest(fresh),
        to: config.main_agent.clone(),
        session: config.main_agent_session.clone(),
        text,
    };
    (Some(planned), report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::tests::{t, temp_root};

    fn config() -> Config {
        Config {
            main_agent: "main".into(),
            memory_source: "the notes folder".into(),
            ..Config::default()
        }
    }

    fn r(name: &str, v: &str) -> (String, String) {
        (name.into(), v.into())
    }

    #[test]
    fn first_reading_is_a_baseline_then_changes_wake_once() {
        let c = config();
        let now = t("2026-12-21T00:00:00Z");
        let mut ledger = Ledger::default();
        let (p, report) = plan(&mut ledger, &c, &[r("dream", "1")], 5, now);
        assert!(p.is_none() && report[0].contains("first reading"));
        assert!(plan(&mut ledger, &c, &[r("dream", "1")], 5, now)
            .0
            .is_none());
        let (p, _) = plan(&mut ledger, &c, &[r("dream", "2")], 5, now);
        let p = p.unwrap();
        assert_eq!(p.to, "main");
        assert!(p.text.contains("dream") && p.text.contains("the notes folder"));
        // Claimed: a second tick in the lease does not plan it again.
        assert!(plan(&mut ledger, &c, &[r("dream", "2")], 5, now)
            .0
            .is_none());
    }

    #[test]
    fn min_interval_and_missing_main_agent_hold_the_wake() {
        let now = t("2026-12-21T00:00:00Z");
        let mut ledger = Ledger::default();
        ledger.digest_seen.insert("logs".into(), "1".into());
        ledger.digest_sent_at = Some(now - Duration::minutes(10));
        let (p, report) = plan(&mut ledger, &config(), &[r("logs", "2")], 5, now);
        assert!(p.is_none() && report[0].contains("held"));
        let (p, _) = plan(
            &mut ledger,
            &config(),
            &[r("logs", "2")],
            5,
            now + Duration::minutes(50),
        );
        assert!(p.is_some());
        let mut ledger = Ledger::default();
        ledger.digest_seen.insert("logs".into(), "1".into());
        let (p, report) = plan(&mut ledger, &Config::default(), &[r("logs", "2")], 5, now);
        assert!(p.is_none() && report[0].contains("no main_agent"));
    }

    #[test]
    fn readings_follow_files_folders_and_commands() {
        let root = temp_root("digest");
        let marker = root.join("marker");
        let file = Trigger {
            name: "m".into(),
            file: Some(marker.to_string_lossy().into()),
            ..Trigger::default()
        };
        assert_eq!(read(&file).unwrap(), None);
        fs::write(&marker, "x").unwrap();
        assert!(read(&file).unwrap().is_some());

        let logs = root.join("logs");
        fs::create_dir_all(logs.join("2026-12-21")).unwrap();
        let dir = Trigger {
            name: "d".into(),
            dir: Some(logs.to_string_lossy().into()),
            ..Trigger::default()
        };
        assert_eq!(read(&dir).unwrap(), None);
        fs::write(logs.join("2026-12-21").join("a.md"), "x").unwrap();
        let first = read(&dir).unwrap().unwrap();
        std::thread::sleep(StdDuration::from_millis(20));
        fs::write(logs.join("2026-12-21").join("b.md"), "y").unwrap();
        assert!(read(&dir).unwrap().unwrap() >= first);

        let (echo, missing) = if cfg!(windows) {
            (
                vec!["cmd".to_string(), "/C".into(), "echo hi".into()],
                vec!["cmd".to_string(), "/C".into(), "exit 3".into()],
            )
        } else {
            (
                vec!["sh".to_string(), "-c".into(), "echo hi".into()],
                vec!["sh".to_string(), "-c".into(), "exit 3".into()],
            )
        };
        let cmd = |argv| Trigger {
            name: "c".into(),
            command: Some(argv),
            ..Trigger::default()
        };
        let a = read(&cmd(echo.clone())).unwrap().unwrap();
        assert_eq!(
            a,
            read(&cmd(echo)).unwrap().unwrap(),
            "same output, same reading"
        );
        assert!(read(&cmd(missing)).is_err());
    }
}
