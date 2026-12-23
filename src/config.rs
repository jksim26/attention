//! Runtime configuration: `<root>/config.json`, then the environment. Who the
//! user is and which agents play which role live here, never in code.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, NaiveTime, Utc};
use serde::{Deserialize, Serialize};

use crate::expect::{self, Expectation};
use crate::ledger::Ledger;

/// One digest trigger: exactly one of `file`, `dir`, `command`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trigger {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
pub struct Config {
    /// The name the human goes by in `owner`.
    pub user: String,
    /// The agent that speaks to the user and digests new material.
    pub main_agent: String,
    pub main_agent_session: Option<String>,
    /// Agents that may get a stage-1 nudge; empty means any agent owner.
    pub owner_agents: Vec<String>,
    pub memory_source: String,
    /// `<argv...> <json>` sends one wake; empty sends nothing.
    pub wake_channel: Vec<String>,
    /// Local start and end of quiet hours; `None` is never quiet.
    pub quiet: Option<(NaiveTime, NaiveTime)>,
    /// Line prefixes that mean a Claude turn asks the user something.
    pub ask_prefixes: Vec<String>,
    pub permission_min: i64,
    pub idle_min: i64,
    pub orca_min: i64,
    pub orca_wait_min: i64,
    pub owner_grace_min: i64,
    pub batch_min: i64,
    pub reversible_stale_min: i64,
    pub triggers: Vec<Trigger>,
    pub digest_min_interval_min: i64,
    /// Public HTTPS address of `/oauth/mcp`; `None` keeps the door shut.
    pub oauth_resource: Option<String>,
    pub oauth_redirect_prefixes: Vec<String>,
    /// Local time of the daily morning-report wake; `None` is off.
    pub morning_report_at: Option<NaiveTime>,
    /// Plain-code expectation checks (`expect.rs`).
    pub expectations: Vec<Expectation>,
    /// Codex homes whose session logs are read for usage limits; empty is off.
    pub codex_homes: Vec<PathBuf>,
    pub orca: String,
    /// lucid-dream's store, read only, for Claude session numbers.
    pub lucid_root: Option<PathBuf>,
    /// Whether `<root>/config.json` existed when this was loaded.
    pub from_file: bool,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            user: "user".into(),
            main_agent: String::new(),
            main_agent_session: None,
            owner_agents: Vec::new(),
            memory_source: String::new(),
            wake_channel: Vec::new(),
            quiet: None,
            ask_prefixes: Vec::new(),
            permission_min: 15,
            idle_min: 120,
            orca_min: 240,
            orca_wait_min: 24 * 60,
            owner_grace_min: 60,
            batch_min: 30,
            reversible_stale_min: 24 * 60,
            triggers: Vec::new(),
            digest_min_interval_min: 60,
            oauth_resource: None,
            oauth_redirect_prefixes: vec![
                "https://chatgpt.com/connector_platform_oauth_redirect".into(),
                "https://chatgpt.com/connector/oauth/".into(),
            ],
            morning_report_at: None,
            expectations: Vec::new(),
            codex_homes: Vec::new(),
            orca: "orca".into(),
            lucid_root: None,
            from_file: false,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Thresholds {
    permission_min: Option<i64>,
    idle_min: Option<i64>,
    orca_min: Option<i64>,
    orca_wait_min: Option<i64>,
    owner_grace_min: Option<i64>,
    batch_min: Option<i64>,
    reversible_stale_min: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DigestFile {
    #[serde(default)]
    triggers: Vec<Trigger>,
    min_interval_min: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct OAuthFile {
    resource: Option<String>,
    redirect_prefixes: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    user: Option<String>,
    main_agent: Option<String>,
    main_agent_session: Option<String>,
    owner_agents: Option<Vec<String>>,
    memory_source: Option<String>,
    wake_channel: Option<Vec<String>>,
    quiet_hours: Option<String>,
    ask_prefixes: Option<Vec<String>>,
    #[serde(default)]
    thresholds: Thresholds,
    #[serde(default)]
    digest: DigestFile,
    #[serde(default)]
    oauth: OAuthFile,
    morning_report_at: Option<String>,
    #[serde(default)]
    expectations: Vec<Expectation>,
    #[serde(default)]
    codex_homes: Vec<PathBuf>,
}

impl Config {
    /// Defaults, then `<root>/config.json`, then the environment.
    pub fn load(root: &Path) -> Result<Config, String> {
        let path = root.join("config.json");
        let (text, from_file) = match std::fs::read_to_string(&path) {
            Ok(t) => (t, true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => ("{}".into(), false),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let mut c = Config::from_json(text.trim_start_matches('\u{feff}'))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        c.from_file = from_file;
        c.apply_env(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))?;
        Ok(c)
    }

    pub fn from_json(text: &str) -> Result<Config, String> {
        let f: File = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let d = Config::default();
        let t = f.thresholds;
        for tr in &f.digest.triggers {
            let set = [tr.file.is_some(), tr.dir.is_some(), tr.command.is_some()];
            if tr.name.trim().is_empty() || set.iter().filter(|s| **s).count() != 1 {
                return Err(format!(
                    "digest trigger {:?} needs a name and exactly one of file, dir, command",
                    tr.name
                ));
            }
            if tr.command.as_ref().is_some_and(Vec::is_empty) {
                return Err(format!("digest trigger {}: empty command", tr.name));
            }
        }
        expect::validate(&f.expectations)?;
        if let Some(h) = f.codex_homes.iter().find(|h| !h.is_absolute()) {
            return Err(format!(
                "codex_homes: {} is not an absolute path",
                h.display()
            ));
        }
        let morning_report_at = match f.morning_report_at.as_deref() {
            Some(t) => parse_hhmm(t)?,
            None => None,
        };
        let c = Config {
            user: f.user.filter(|u| !u.trim().is_empty()).unwrap_or(d.user),
            main_agent: f.main_agent.unwrap_or(d.main_agent),
            main_agent_session: f.main_agent_session.filter(|s| !s.is_empty()),
            owner_agents: f.owner_agents.unwrap_or_default(),
            memory_source: f.memory_source.unwrap_or_default(),
            wake_channel: f.wake_channel.unwrap_or_default(),
            quiet: parse_quiet(f.quiet_hours.as_deref().unwrap_or("23:00-08:00"))?,
            ask_prefixes: f.ask_prefixes.unwrap_or_default(),
            permission_min: t.permission_min.unwrap_or(d.permission_min),
            idle_min: t.idle_min.unwrap_or(d.idle_min),
            orca_min: t.orca_min.unwrap_or(d.orca_min),
            orca_wait_min: t.orca_wait_min.unwrap_or(d.orca_wait_min),
            owner_grace_min: t.owner_grace_min.unwrap_or(d.owner_grace_min),
            batch_min: t.batch_min.unwrap_or(d.batch_min),
            reversible_stale_min: t.reversible_stale_min.unwrap_or(d.reversible_stale_min),
            triggers: f.digest.triggers,
            digest_min_interval_min: f
                .digest
                .min_interval_min
                .unwrap_or(d.digest_min_interval_min),
            oauth_resource: f.oauth.resource.filter(|r| !r.is_empty()),
            oauth_redirect_prefixes: f
                .oauth
                .redirect_prefixes
                .unwrap_or(d.oauth_redirect_prefixes),
            morning_report_at,
            expectations: f.expectations,
            codex_homes: f.codex_homes,
            orca: d.orca,
            lucid_root: None,
            from_file: false,
        };
        Ok(c)
    }

    /// The Phase 1 environment variables override the file.
    fn apply_env(&mut self, env: impl Fn(&str) -> Option<String>) -> Result<(), String> {
        let mins = |k: &str, field: &mut i64| -> Result<(), String> {
            if let Some(v) = env(k) {
                *field = v
                    .trim()
                    .parse()
                    .map_err(|_| format!("{k} must be minutes"))?;
            }
            Ok(())
        };
        mins("ATTENTION_PERMISSION_MIN", &mut self.permission_min)?;
        mins("ATTENTION_IDLE_MIN", &mut self.idle_min)?;
        mins("ATTENTION_ORCA_MIN", &mut self.orca_min)?;
        mins("ATTENTION_ORCA_WAIT_MIN", &mut self.orca_wait_min)?;
        mins("ATTENTION_OWNER_GRACE_MIN", &mut self.owner_grace_min)?;
        if let Some(q) = env("ATTENTION_QUIET") {
            self.quiet = parse_quiet(&q)?;
        }
        if let Some(o) = env("ATTENTION_ORCA") {
            self.orca = o;
        }
        self.lucid_root = env("LUCID_ROOT").map(PathBuf::from);
        Ok(())
    }

    /// Problems an upgraded ledger would hit silently with this config: no
    /// config file beside existing loops, or sensor loops (always made for
    /// the user) owned by a name other than `user`, which means the user's
    /// name changed and those loops would now look agent-owned.
    pub fn upgrade_warnings(&self, ledger: &Ledger) -> Vec<String> {
        let mut out = Vec::new();
        if !self.from_file && !ledger.loops.is_empty() {
            out.push(format!(
                "warning: no config.json beside an existing ledger: user is \"{}\", no main_agent, \
no wake_channel and no ask_prefixes, so nothing reaches the user. Write <root>/config.json (see docs/phase-2-spec.md).",
                self.user
            ));
        }
        let mut names: Vec<&str> = ledger
            .loops
            .iter()
            .filter(|l| l.is_open() && l.waits_on_user() && l.owner != self.user)
            .map(|l| l.owner.as_str())
            .collect();
        names.sort_unstable();
        names.dedup();
        for name in names {
            out.push(format!(
                "warning: open sensor loops are owned by \"{name}\" but user is \"{}\"; \
set \"user\": \"{name}\" in config.json or they are treated as agent-owned.",
                self.user
            ));
        }
        out
    }

    pub fn quiet_at(&self, now: DateTime<Utc>) -> bool {
        self.quiet
            .is_some_and(|(a, b)| in_window(now.with_timezone(&Local).time(), a, b))
    }

    /// Whether `owner` is an agent that gets a stage-1 nudge.
    pub fn nudges(&self, owner: &str) -> bool {
        if owner == self.user || owner.starts_with("orca:") {
            return false;
        }
        let agent = owner.split_once('#').map_or(owner, |(a, _)| a);
        self.owner_agents.is_empty() || self.owner_agents.iter().any(|a| a == agent)
    }

    /// What `attention config` prints.
    pub fn describe(&self) -> String {
        let quiet = self.quiet.map_or("off".to_string(), |(a, b)| {
            format!("{}-{}", a.format("%H:%M"), b.format("%H:%M"))
        });
        serde_json::to_string_pretty(&serde_json::json!({
            "user": self.user,
            "main_agent": self.main_agent,
            "main_agent_session": self.main_agent_session,
            "owner_agents": self.owner_agents,
            "memory_source": self.memory_source,
            "wake_channel": self.wake_channel,
            "quiet_hours": quiet,
            "ask_prefixes": self.ask_prefixes,
            "thresholds": {
                "permission_min": self.permission_min, "idle_min": self.idle_min,
                "orca_min": self.orca_min, "orca_wait_min": self.orca_wait_min,
                "owner_grace_min": self.owner_grace_min, "batch_min": self.batch_min,
                "reversible_stale_min": self.reversible_stale_min,
            },
            "digest": { "triggers": self.triggers, "min_interval_min": self.digest_min_interval_min },
            "oauth": { "resource": self.oauth_resource, "redirect_prefixes": self.oauth_redirect_prefixes },
            "morning_report_at": self.morning_report_at.map(|t| t.format("%H:%M").to_string()),
            "expectations": self.expectations,
            "codex_homes": self.codex_homes,
        }))
        .unwrap_or_default()
    }
}

pub fn parse_quiet(text: &str) -> Result<Option<(NaiveTime, NaiveTime)>, String> {
    if text.trim() == "off" {
        return Ok(None);
    }
    let bad = || format!("quiet hours must be HH:MM-HH:MM or off, not {text}");
    let (a, b) = text.trim().split_once('-').ok_or_else(bad)?;
    let p = |s: &str| NaiveTime::parse_from_str(s.trim(), "%H:%M").map_err(|_| bad());
    Ok(Some((p(a)?, p(b)?)))
}

/// `HH:MM`, or `off`; `None` is off.
pub fn parse_hhmm(text: &str) -> Result<Option<NaiveTime>, String> {
    if text.trim() == "off" {
        return Ok(None);
    }
    NaiveTime::parse_from_str(text.trim(), "%H:%M")
        .map(Some)
        .map_err(|_| format!("morning_report_at must be HH:MM or off, not {text}"))
}

/// Whether `t` is in [start, end), wrapping past midnight.
pub fn in_window(t: NaiveTime, start: NaiveTime, end: NaiveTime) -> bool {
    if start <= end {
        start <= t && t < end
    } else {
        t >= start || t < end
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::tests::temp_root;

    #[test]
    fn empty_file_is_generic_defaults() {
        let c = Config::from_json("{}").unwrap();
        assert_eq!(c.user, "user");
        assert!(c.main_agent.is_empty() && c.wake_channel.is_empty());
        assert!(c.owner_agents.is_empty() && c.ask_prefixes.is_empty());
        assert_eq!(c.quiet, parse_quiet("23:00-08:00").unwrap());
        assert_eq!((c.batch_min, c.digest_min_interval_min), (30, 60));
        assert_eq!(c.oauth_resource, None);
    }

    #[test]
    fn roles_thresholds_and_triggers_load() {
        let c = Config::from_json(
            r#"{"user":"pat","main_agent":"voice","main_agent_session":"3",
            "owner_agents":["builder"],"wake_channel":["notify","send"],"quiet_hours":"off",
            "ask_prefixes":["ASK:"],"thresholds":{"batch_min":5,"idle_min":30},
            "digest":{"triggers":[{"name":"nightly","file":"/tmp/m"},{"name":"c","command":["x"]}],"min_interval_min":10},
            "oauth":{"resource":"https://h.example/oauth/mcp"}}"#,
        )
        .unwrap();
        assert_eq!((c.user.as_str(), c.main_agent.as_str()), ("pat", "voice"));
        assert_eq!(c.main_agent_session.as_deref(), Some("3"));
        assert_eq!(c.quiet, None);
        assert_eq!((c.batch_min, c.idle_min, c.permission_min), (5, 30, 15));
        assert_eq!(c.triggers.len(), 2);
        assert_eq!(c.digest_min_interval_min, 10);
        assert_eq!(c.oauth_redirect_prefixes.len(), 2);
        assert!(c.nudges("builder#4") && !c.nudges("other") && !c.nudges("pat"));
        assert!(!c.nudges("orca:bot"));
    }

    #[test]
    fn typos_and_bad_triggers_are_errors() {
        assert!(Config::from_json(r#"{"main_agnet":"x"}"#).is_err());
        assert!(Config::from_json(r#"{"thresholds":{"batch":5}}"#).is_err());
        assert!(Config::from_json(
            r#"{"digest":{"triggers":[{"name":"a","file":"f","dir":"d"}]}}"#
        )
        .is_err());
        assert!(Config::from_json(r#"{"digest":{"triggers":[{"name":"","file":"f"}]}}"#).is_err());
        assert!(
            Config::from_json(r#"{"digest":{"triggers":[{"name":"a","command":[]}]}}"#).is_err()
        );
        assert!(Config::from_json(r#"{"quiet_hours":"late"}"#).is_err());
    }

    #[test]
    fn env_overrides_file_and_missing_file_is_fine() {
        let root = temp_root("config");
        let c = Config::load(&root).unwrap();
        assert_eq!(c.user, "user");
        std::fs::write(
            root.join("config.json"),
            "\u{feff}{\"thresholds\":{\"idle_min\":30}}",
        )
        .unwrap();
        let mut c = Config::load(&root).unwrap();
        assert_eq!(c.idle_min, 30);
        c.apply_env(|k| (k == "ATTENTION_IDLE_MIN").then(|| "7".to_string()))
            .unwrap();
        assert_eq!(c.idle_min, 7);
        assert!(c
            .apply_env(|k| (k == "ATTENTION_IDLE_MIN").then(|| "x".to_string()))
            .is_err());
    }

    #[test]
    fn missing_config_beside_a_phase_1_ledger_warns() {
        use crate::ledger::Loop;
        let root = temp_root("upgrade");
        let c = Config::load(&root).unwrap();
        assert!(!c.from_file);
        let mut ledger = Ledger::default();
        assert!(
            c.upgrade_warnings(&ledger).is_empty(),
            "fresh install: quiet"
        );
        let now = chrono::Utc::now();
        let mut legacy = Loop::new("att-1".into(), "waiting-on", "x", "owner", now);
        legacy.rule = Some("idle_prompt".into());
        ledger.loops.push(legacy);
        let w = c.upgrade_warnings(&ledger);
        assert_eq!(w.len(), 2, "{w:?}");
        assert!(w[0].contains("no config.json"));
        assert!(w[1].contains("\"owner\"") && w[1].contains("\"user\""));
        // With a config naming the legacy owner, no warning.
        std::fs::write(root.join("config.json"), r#"{"user":"owner"}"#).unwrap();
        let c = Config::load(&root).unwrap();
        assert!(c.from_file && c.upgrade_warnings(&ledger).is_empty());
        // Agent-owned loops without a sensor rule never warn.
        ledger.loops[0].rule = None;
        ledger.loops[0].owner = "builder".into();
        assert!(c.upgrade_warnings(&ledger).is_empty());
    }

    #[test]
    fn morning_report_at_is_hhmm_off_or_null() {
        assert_eq!(Config::from_json("{}").unwrap().morning_report_at, None);
        let c = Config::from_json(r#"{"morning_report_at":"07:30"}"#).unwrap();
        assert_eq!(c.morning_report_at, NaiveTime::from_hms_opt(7, 30, 0));
        assert!(c.describe().contains("\"morning_report_at\": \"07:30\""));
        for off in [
            r#"{"morning_report_at":null}"#,
            r#"{"morning_report_at":"off"}"#,
        ] {
            assert_eq!(Config::from_json(off).unwrap().morning_report_at, None);
        }
        for bad in [
            r#"{"morning_report_at":"7am"}"#,
            r#"{"morning_report_at":"25:00"}"#,
        ] {
            assert!(Config::from_json(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn owner_agents_empty_means_any_agent() {
        let c = Config::default();
        assert!(c.nudges("anyone#2") && !c.nudges("user") && !c.nudges("orca:b"));
    }

    #[test]
    fn quiet_window_wraps_midnight() {
        let (a, b) = parse_quiet("23:00-08:00").unwrap().unwrap();
        let at = |s| NaiveTime::parse_from_str(s, "%H:%M").unwrap();
        assert!(in_window(at("23:30"), a, b) && in_window(at("07:59"), a, b));
        assert!(!in_window(at("08:00"), a, b) && !in_window(at("12:00"), a, b));
        assert_eq!(parse_quiet("off").unwrap(), None);
        assert!(parse_quiet("late").is_err());
    }
}
