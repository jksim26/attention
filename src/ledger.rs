//! The open-loops ledger: one JSON file, written under a lock file so hooks,
//! the sensor and the MCP server can all write it without a daemon.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const KINDS: [&str; 4] = ["commitment", "decision-needed", "waiting-on", "goal"];
const STALE_LOCK: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Escalation {
    /// `owner` or `jk`.
    pub stage: String,
    /// The loop episode (its `created`) this send belongs to.
    pub episode: DateTime<Utc>,
    pub at: DateTime<Utc>,
    pub to: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Loop {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub owner: String,
    #[serde(default)]
    pub source: String,
    pub created: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due: Option<DateTime<Utc>>,
    #[serde(default)]
    pub expected_state: String,
    pub last_activity: DateTime<Utc>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close_evidence: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_back_at: Option<DateTime<Utc>>,
    /// Which timer applies: `permission_prompt`, `idle_prompt`, `orca_needs_you`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    /// A sensor's dedupe key, e.g. `claude:perm:<session>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Claude transcript path, to see whether the session moved on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
    /// Orca `snoozedUntil`: never escalated before this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snoozed_until: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub escalations: Vec<Escalation>,
    /// A send claimed for this loop and not yet recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sending_since: Option<DateTime<Utc>>,
}

impl Loop {
    pub fn new(id: String, kind: &str, title: &str, owner: &str, now: DateTime<Utc>) -> Loop {
        Loop {
            id,
            kind: kind.into(),
            title: title.into(),
            owner: owner.into(),
            source: String::new(),
            created: now,
            due: None,
            expected_state: String::new(),
            last_activity: now,
            status: "open".into(),
            close_evidence: None,
            check_back_at: None,
            rule: None,
            key: None,
            transcript: None,
            snoozed_until: None,
            escalations: Vec::new(),
            sending_since: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.status != "closed"
    }

    pub fn close(&mut self, evidence: &str, now: DateTime<Utc>) {
        self.status = "closed".into();
        self.close_evidence = Some(evidence.into());
        self.last_activity = now;
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Ledger {
    #[serde(default)]
    pub next: u64,
    #[serde(default)]
    pub loops: Vec<Loop>,
}

impl Ledger {
    pub fn new_id(&mut self) -> String {
        self.next += 1;
        format!("att-{}", self.next)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut Loop> {
        self.loops.iter_mut().find(|l| l.id == id)
    }

    /// The open loop a sensor keyed, if any.
    pub fn by_key(&mut self, key: &str) -> Option<&mut Loop> {
        self.loops
            .iter_mut()
            .find(|l| l.is_open() && l.key.as_deref() == Some(key))
    }
}

pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn new(root: PathBuf) -> Store {
        Store { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn file(&self) -> PathBuf {
        self.root.join("loops.json")
    }

    pub fn read(&self) -> Result<Ledger, String> {
        match fs::read_to_string(self.file()) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| format!("loops.json: {e}")),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Ledger::default()),
            Err(e) => Err(format!("loops.json: {e}")),
        }
    }

    /// Read, change and write the ledger under the lock.
    pub fn with<T>(&self, change: impl FnOnce(&mut Ledger) -> T) -> Result<T, String> {
        fs::create_dir_all(&self.root).map_err(|e| e.to_string())?;
        let _lock = Lock::take(self.root.join("loops.lock"))?;
        let mut ledger = self.read()?;
        let out = change(&mut ledger);
        let temp = self.root.join("loops.json.tmp");
        let text = serde_json::to_string_pretty(&ledger).map_err(|e| e.to_string())?;
        fs::write(&temp, text).map_err(|e| e.to_string())?;
        replace(&temp, &self.file())?;
        Ok(out)
    }
}

/// Atomically put `temp` in place of `target`, which may exist. Rust's
/// `fs::rename` replaces an existing file on every platform (on Windows it is
/// `MoveFileExW` with `MOVEFILE_REPLACE_EXISTING`); a reader or a virus
/// scanner holding the target open for a moment can still make Windows
/// refuse, so that case is retried briefly.
fn replace(temp: &Path, target: &Path) -> Result<(), String> {
    let mut tries = 0;
    loop {
        match fs::rename(temp, target) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == ErrorKind::PermissionDenied && tries < 40 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(format!("{}: {e}", target.display())),
        }
    }
}

struct Lock(PathBuf);

impl Lock {
    fn take(path: PathBuf) -> Result<Lock, String> {
        let started = SystemTime::now();
        loop {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(_) => return Ok(Lock(path)),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    let age = fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|m| m.elapsed().ok());
                    if age.is_some_and(|a| a > STALE_LOCK) {
                        let _ = fs::remove_file(&path);
                        continue;
                    }
                    if started.elapsed().unwrap_or_default() > Duration::from_secs(10) {
                        return Err(format!("{} is held", path.display()));
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(e) => return Err(format!("{}: {e}", path.display())),
            }
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// RFC 3339, or `+30m`, `+2h`, `+1d` from now.
pub fn parse_time(text: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>, String> {
    if let Some(rel) = text.strip_prefix('+') {
        let (n, unit) = rel.split_at(rel.len().saturating_sub(1));
        let n: i64 = n.parse().map_err(|_| format!("bad time: {text}"))?;
        let mins = match unit {
            "m" => n,
            "h" => n * 60,
            "d" => n * 60 * 24,
            _ => return Err(format!("bad time: {text}")),
        };
        return Ok(now + chrono::Duration::minutes(mins));
    }
    DateTime::parse_from_rfc3339(text)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|_| format!("bad time (RFC 3339 or +30m/+2h/+1d): {text}"))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn temp_root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "attention-test-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    pub fn t(s: &str) -> DateTime<Utc> {
        parse_time(s, Utc::now()).unwrap()
    }

    #[test]
    fn round_trips_and_numbers_ids() {
        let store = Store::new(temp_root("ledger"));
        let now = t("2026-12-21T00:00:00Z");
        store
            .with(|l| {
                let id = l.new_id();
                l.loops.push(Loop::new(id, "goal", "a", "jk", now));
            })
            .unwrap();
        let id = store.with(|l| l.new_id()).unwrap();
        assert_eq!(id, "att-2");
        let ledger = store.read().unwrap();
        assert_eq!(ledger.loops[0].id, "att-1");
        assert!(!store.root().join("loops.lock").exists());
    }

    #[test]
    fn many_writes_replace_an_existing_file() {
        let store = Store::new(temp_root("overwrite"));
        let now = t("2026-12-21T00:00:00Z");
        for i in 0..50 {
            store
                .with(|l| {
                    let id = l.new_id();
                    l.loops
                        .push(Loop::new(id, "goal", &format!("n{i}"), "jk", now));
                })
                .unwrap();
            // A reader holding the file open must not block the next write.
            let _held = fs::File::open(store.root().join("loops.json")).unwrap();
        }
        let ledger = store.read().unwrap();
        assert_eq!(ledger.loops.len(), 50);
        assert_eq!(ledger.loops[49].title, "n49");
        assert!(!store.root().join("loops.json.tmp").exists());
    }

    #[test]
    fn relative_times() {
        let now = t("2026-12-21T00:00:00Z");
        assert_eq!(parse_time("+90m", now).unwrap(), t("2026-12-21T01:30:00Z"));
        assert_eq!(parse_time("+1d", now).unwrap(), t("2026-12-22T00:00:00Z"));
        assert!(parse_time("+5x", now).is_err());
        assert!(parse_time("tomorrow", now).is_err());
    }
}
