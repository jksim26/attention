//! The morning report wake: once per local calendar day, at or after
//! `morning_report_at`, ask the main agent to brief the user. Plain code; the
//! day sent is kept in `loops.json` so a restart never sends it twice.

use chrono::{DateTime, Duration, Local, NaiveDate, NaiveDateTime, Utc};

use crate::config::Config;
use crate::engine::{Planned, What};
use crate::ledger::Ledger;

pub fn text(day: NaiveDate) -> String {
    format!(
        "Attention morning report ({day}). Call new_since_last_report, then brief the user: the new goals and \
tasks it lists, and the top-priority open items (list_due with all: true). Then call mark_reported with the \
as_of that new_since_last_report returned."
    )
}

/// Decide whether today's wake is due, and claim it. `local` is `now` in
/// local time; it is a parameter so tests do not depend on the time zone.
pub fn plan(
    ledger: &mut Ledger,
    config: &Config,
    lease_min: i64,
    now: DateTime<Utc>,
    local: NaiveDateTime,
) -> (Option<Planned>, Vec<String>) {
    let Some(at) = config.morning_report_at else {
        return (None, Vec::new());
    };
    let day = local.date();
    if local.time() < at || ledger.last_morning_report_date.is_some_and(|d| d >= day) {
        return (None, Vec::new());
    }
    if config.main_agent.is_empty() {
        return (
            None,
            vec!["morning report due but no main_agent configured".into()],
        );
    }
    if ledger
        .morning_sending_since
        .is_some_and(|s| now - s < Duration::minutes(lease_min))
    {
        return (None, Vec::new());
    }
    ledger.morning_sending_since = Some(now);
    let planned = Planned {
        what: What::Morning(day),
        to: config.main_agent.clone(),
        session: config.main_agent_session.clone(),
        text: text(day),
    };
    (Some(planned), Vec::new())
}

pub fn local(now: DateTime<Utc>) -> NaiveDateTime {
    now.with_timezone(&Local).naive_local()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse_hhmm;
    use crate::ledger::tests::t;

    fn cfg(at: &str) -> Config {
        Config {
            main_agent: "main".into(),
            morning_report_at: parse_hhmm(at).unwrap(),
            ..Config::default()
        }
    }

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap()
    }

    #[test]
    fn due_at_or_after_the_time_once_per_day() {
        let c = cfg("07:30");
        let now = t("2026-12-21T00:00:00Z");
        let mut ledger = Ledger::default();
        assert!(plan(&mut ledger, &c, 5, now, at("2026-12-21 07:29"))
            .0
            .is_none());
        let (p, _) = plan(&mut ledger, &c, 5, now, at("2026-12-21 07:30"));
        let p = p.unwrap();
        assert_eq!(p.to, "main");
        assert!(p.text.contains("new_since_last_report") && p.text.contains("mark_reported"));
        assert!(matches!(p.what, What::Morning(d) if d.to_string() == "2026-12-21"));
        // Claimed: a second tick inside the lease does not plan it again.
        assert!(plan(&mut ledger, &c, 5, now, at("2026-12-21 07:31"))
            .0
            .is_none());
        // Recorded as sent: nothing more today, even after the lease.
        ledger.last_morning_report_date = Some(at("2026-12-21 07:30").date());
        ledger.morning_sending_since = None;
        let later = now + Duration::hours(10);
        assert!(plan(&mut ledger, &c, 5, later, at("2026-12-21 23:59"))
            .0
            .is_none());
        // Next day.
        assert!(plan(&mut ledger, &c, 5, later, at("2026-12-22 07:30"))
            .0
            .is_some());
    }

    #[test]
    fn off_or_no_main_agent_sends_nothing() {
        let mut ledger = Ledger::default();
        let now = t("2026-12-21T00:00:00Z");
        let off = Config {
            main_agent: "main".into(),
            ..Config::default()
        };
        assert_eq!(off.morning_report_at, None);
        let (p, r) = plan(&mut ledger, &off, 5, now, at("2026-12-21 12:00"));
        assert!(p.is_none() && r.is_empty());
        let mut c = cfg("07:30");
        c.main_agent.clear();
        let (p, r) = plan(&mut ledger, &c, 5, now, at("2026-12-21 12:00"));
        assert!(p.is_none() && r[0].contains("no main_agent"));
        assert_eq!(ledger.morning_sending_since, None);
    }

    #[test]
    fn an_expired_lease_is_retried() {
        let c = cfg("07:30");
        let now = t("2026-12-21T00:00:00Z");
        let mut ledger = Ledger::default();
        assert!(plan(&mut ledger, &c, 5, now, at("2026-12-21 08:00"))
            .0
            .is_some());
        let later = now + Duration::minutes(5);
        assert!(plan(&mut ledger, &c, 5, later, at("2026-12-21 08:05"))
            .0
            .is_some());
    }
}
