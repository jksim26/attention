//! Computed priority: plain arithmetic over deadline, urgency, risk, goal
//! linkage and wait age. Goals are the frame, not the queue: they score 0.

use chrono::{DateTime, Duration, Utc};

use crate::ledger::{Ledger, Loop};

/// The score and why, highest first when sorted.
pub fn priority(l: &Loop, ledger: &Ledger, now: DateTime<Utc>) -> (i64, Vec<String>) {
    let mut score = 0;
    let mut why = Vec::new();
    if l.kind == "goal" {
        return (0, why);
    }
    let mut add = |points: i64, reason: &str| {
        score += points;
        why.push(format!("+{points} {reason}"));
    };
    if let Some(due) = l.due {
        let left = due - now;
        if left <= Duration::zero() {
            add(100, "past due");
        } else if left <= Duration::hours(24) {
            add(60, "due within 24 h");
        } else if left <= Duration::hours(72) {
            add(30, "due within 72 h");
        } else if left <= Duration::days(7) {
            add(10, "due within 7 d");
        }
    }
    if l.urgent {
        add(80, "urgent");
    }
    if l.risk {
        add(50, "money/risk");
    }
    let linked = l.goal_id.as_deref().is_some_and(|g| {
        ledger
            .loops
            .iter()
            .any(|x| x.id == g && x.kind == "goal" && x.is_open())
    });
    if linked {
        add(20, "serves an open goal");
    }
    let days = (now - l.created_at()).num_days().clamp(0, 20);
    if days > 0 {
        add(days * 2, &format!("waiting {days} d"));
    }
    (score, why)
}

/// Open items in priority order (score, then oldest first).
pub fn ranked(
    ledger: &Ledger,
    keep: impl Fn(&Loop) -> bool,
    now: DateTime<Utc>,
) -> Vec<(&Loop, i64, Vec<String>)> {
    let mut out: Vec<_> = ledger
        .loops
        .iter()
        .filter(|l| keep(l))
        .map(|l| {
            let (s, why) = priority(l, ledger, now);
            (l, s, why)
        })
        .collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.created_at().cmp(&b.0.created_at())));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::tests::t;

    fn item(id: &str, kind: &str) -> Loop {
        Loop::new(id.into(), kind, id, "user", t("2026-12-21T00:00:00Z"))
    }

    #[test]
    fn each_factor_adds_its_points() {
        let now = t("2026-12-21T00:00:00Z");
        let mut ledger = Ledger::default();
        ledger.loops.push(item("g", "goal"));
        let mut l = item("a", "task");
        assert_eq!(priority(&l, &ledger, now).0, 0);
        l.due = Some(now - Duration::minutes(1));
        assert_eq!(priority(&l, &ledger, now).0, 100);
        l.due = Some(now + Duration::hours(10));
        assert_eq!(priority(&l, &ledger, now).0, 60);
        l.due = Some(now + Duration::hours(48));
        assert_eq!(priority(&l, &ledger, now).0, 30);
        l.due = Some(now + Duration::days(6));
        assert_eq!(priority(&l, &ledger, now).0, 10);
        l.due = Some(now + Duration::days(30));
        assert_eq!(priority(&l, &ledger, now).0, 0);
        l.due = None;
        l.urgent = true;
        l.risk = true;
        l.goal_id = Some("g".into());
        let (s, why) = priority(&l, &ledger, now);
        assert_eq!(s, 150);
        assert_eq!(why.len(), 3);
        // Age: 2 a day, at most 40.
        assert_eq!(priority(&l, &ledger, now + Duration::days(3)).0, 156);
        assert_eq!(priority(&l, &ledger, now + Duration::days(90)).0, 190);
        // A closed or missing goal links nothing.
        ledger.loops[0].close("done", now);
        assert_eq!(priority(&l, &ledger, now).0, 130);
        l.goal_id = Some("nope".into());
        assert_eq!(priority(&l, &ledger, now).0, 130);
    }

    #[test]
    fn goals_score_zero_and_ranking_breaks_ties_by_age() {
        let now = t("2026-12-25T00:00:00Z");
        let mut ledger = Ledger::default();
        let mut g = item("g", "goal");
        g.urgent = true;
        let mut older = item("older", "task");
        older.created_at = Some(t("2026-12-24T12:00:00Z"));
        let mut newer = item("newer", "task");
        newer.created_at = Some(t("2026-12-24T18:00:00Z"));
        let mut hot = item("hot", "task");
        hot.risk = true;
        hot.created_at = Some(now);
        ledger.loops = vec![g, newer, older, hot];
        assert_eq!(priority(&ledger.loops[0], &ledger, now).0, 0);
        let order: Vec<&str> = ranked(&ledger, |l| l.kind != "goal", now)
            .iter()
            .map(|(l, _, _)| l.id.as_str())
            .collect();
        assert_eq!(order, ["hot", "older", "newer"]);
    }
}
