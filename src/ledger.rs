//! The open-loops ledger: one JSON file, written under a lock file so hooks,
//! the sensor and the MCP server can all write it without a daemon.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use crate::codex;
use crate::expect;

pub const KINDS: [&str; 5] = [
    "goal",
    "task",
    "commitment",
    "decision-needed",
    "waiting-on",
];
pub const ORIGINS: [&str; 3] = ["stated_by_user", "inferred_by_agent", "sensor"];
const STALE_LOCK: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Escalation {
    /// `owner` (stage 1, the owning agent) or `main` (stage 2, the main agent).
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
    /// Start of the current escalation episode; sensors reset it.
    pub created: DateTime<Utc>,
    /// When the item was first made; never reset. Old records get `created`.
    #[serde(default)]
    pub created_at: Option<DateTime<Utc>>,
    /// `stated_by_user`, `inferred_by_agent` or `sensor`.
    #[serde(default = "inferred")]
    pub origin: String,
    /// The goal this item serves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_id: Option<String>,
    /// Money, legal or safety at stake.
    #[serde(default, skip_serializing_if = "is_false")]
    pub risk: bool,
    /// Escalate at once: no threshold, batching or quiet hours.
    #[serde(default, skip_serializing_if = "is_false")]
    pub urgent: bool,
    /// Goals: what measures progress, the latest reading, and when.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub progress_metric: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub progress: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_at: Option<DateTime<Utc>>,
    /// What will be assumed if nobody answers (reversible items only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reversible_default: Option<String>,
    /// Struck out by the user with `remove_loop`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub struck: bool,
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
    /// An earlier send failed or was never recorded, so it may have arrived.
    #[serde(default, skip_serializing_if = "is_false")]
    pub unconfirmed: bool,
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
            created_at: Some(now),
            origin: inferred(),
            goal_id: None,
            risk: false,
            urgent: false,
            progress_metric: String::new(),
            progress: String::new(),
            progress_at: None,
            reversible_default: None,
            struck: false,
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
            unconfirmed: false,
        }
    }

    pub fn created_at(&self) -> DateTime<Utc> {
        self.created_at.unwrap_or(self.created)
    }

    /// Sensor loops that always wait on the user, whatever `owner` says.
    pub fn waits_on_user(&self) -> bool {
        matches!(
            self.rule.as_deref(),
            Some("permission_prompt" | "idle_prompt" | "orca_needs_you")
        )
    }

    /// Whether the main agent got this episode.
    pub fn told_main(&self) -> bool {
        self.escalations
            .iter()
            .any(|e| e.stage == "main" && e.episode == self.created)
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

fn inferred() -> String {
    "inferred_by_agent".into()
}

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Ledger {
    #[serde(default)]
    pub next: u64,
    #[serde(default)]
    pub loops: Vec<Loop>,
    /// The report cursor: `new_since_last_report` shows items made after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_at: Option<DateTime<Utc>>,
    /// When the last batched (non-urgent) message went to the main agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_batch_at: Option<DateTime<Utc>>,
    /// Digest trigger name -> last reading acted on (or the first reading).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub digest_seen: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest_sent_at: Option<DateTime<Utc>>,
    /// A digest wake claimed and not yet recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest_sending_since: Option<DateTime<Utc>>,
    /// The local day the morning-report wake was last sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_morning_report_date: Option<NaiveDate>,
    /// A morning-report wake claimed and not yet recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub morning_sending_since: Option<DateTime<Utc>>,
    /// Expectation id -> when it was last checked and since when it fails.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub expectations: BTreeMap<String, expect::State>,
    /// Codex usage limits and how far Codex's logs were read.
    #[serde(default, skip_serializing_if = "is_default")]
    pub codex_usage: codex::Usage,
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
            Ok(text) => {
                let mut ledger: Ledger =
                    serde_json::from_str(&text).map_err(|e| format!("loops.json: {e}"))?;
                for l in &mut ledger.loops {
                    l.created_at.get_or_insert(l.created);
                    // Phase 1 named stage 2 after the user; it is the main agent's now.
                    for e in &mut l.escalations {
                        if e.stage != "owner" {
                            e.stage = "main".into();
                        }
                    }
                }
                Ok(ledger)
            }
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
pub fn replace(temp: &Path, target: &Path) -> Result<(), String> {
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

/// A lock file: made with create-new, removed on drop, taken over when
/// older than 30 s (only in-memory work ever holds it).
pub struct Lock(PathBuf);

impl Lock {
    pub fn take(path: PathBuf) -> Result<Lock, String> {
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
                l.loops.push(Loop::new(id, "goal", "a", "user", now));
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
                        .push(Loop::new(id, "goal", &format!("n{i}"), "user", now));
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
    fn phase_1_records_load_with_defaults() {
        let store = Store::new(temp_root("old"));
        fs::write(
            store.root().join("loops.json"),
            r#"{"next":1,"loops":[{"id":"att-1","kind":"goal","title":"a","owner":"x",
            "created":"2026-12-01T00:00:00Z","last_activity":"2026-12-01T00:00:00Z","status":"open",
            "escalations":[{"stage":"owner-name","episode":"2026-12-01T00:00:00Z","at":"2026-12-01T01:00:00Z","to":"y"}]}]}"#,
        )
        .unwrap();
        let l = &store.read().unwrap().loops[0];
        assert_eq!(l.created_at, Some(t("2026-12-01T00:00:00Z")));
        assert_eq!(l.origin, "inferred_by_agent");
        assert!(!l.risk && !l.urgent && !l.struck && l.goal_id.is_none());
        assert_eq!(l.escalations[0].stage, "main");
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
