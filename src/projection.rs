//! Short-horizon pace estimates derived from stored snapshots.
//!
//! A projection answers "at the pace of the last hour, when is this allowance
//! used up?". It is an estimate from two normalized readings of the same
//! reset cycle, never a provider statement, and is reported only when the
//! allowance would run out before its known reset.

use std::collections::HashMap;

use crate::{
    domain::{LimitKind, QuotaSnapshotInput},
    storage::{Storage, StoredSnapshot},
};

/// How far back the pace is measured.
pub const LOOKBACK_MILLIS: i64 = 60 * 60 * 1_000;
/// Readings closer together than this say too little about the pace.
const MIN_SPAN_MILLIS: i64 = 5 * 60 * 1_000;
/// Smallest rise, in percentage points, treated as real consumption.
const MIN_INCREASE_PERCENT: f64 = 0.5;
/// Reset times of one cycle may differ by provider-side rounding.
const SAME_CYCLE_TOLERANCE_SECONDS: i64 = 60;

/// Projected Unix millisecond at which `current` reaches 100% used, judged
/// from `earlier`, or `None` when no meaningful, pre-reset estimate exists.
pub fn exhaustion_at_millis(
    earlier: &QuotaSnapshotInput,
    current: &QuotaSnapshotInput,
) -> Option<i64> {
    if current.limit_kind != LimitKind::Limited
        || earlier.limit_kind != LimitKind::Limited
        || current.used_percent >= 100.0
    {
        return None;
    }
    let same_cycle = match (earlier.resets_at, current.resets_at) {
        (Some(before), Some(now)) => (now - before).abs() <= SAME_CYCLE_TOLERANCE_SECONDS,
        (None, None) => true,
        _ => false,
    };
    let span = current.observed_at.checked_sub(earlier.observed_at)?;
    let increase = current.used_percent - earlier.used_percent;
    if !same_cycle || span < MIN_SPAN_MILLIS || increase < MIN_INCREASE_PERCENT {
        return None;
    }
    let remaining = 100.0 - current.used_percent;
    let millis_left = remaining / increase * span as f64;
    if !millis_left.is_finite() || millis_left > 365.0 * 86_400_000.0 {
        return None;
    }
    let exhausted_at = current.observed_at.checked_add(millis_left as i64)?;
    match current.resets_at {
        Some(reset) if exhausted_at >= reset.saturating_mul(1_000) => None,
        _ => Some(exhausted_at),
    }
}

/// Projections for the given latest snapshots, keyed by snapshot id. Storage
/// errors yield no projections: the estimate is strictly optional.
pub fn projections(storage: &Storage, latest: &[StoredSnapshot]) -> HashMap<i64, i64> {
    let Some(newest) = latest
        .iter()
        .map(|stored| stored.snapshot.as_input().observed_at)
        .max()
    else {
        return HashMap::new();
    };
    let since = newest.saturating_sub(LOOKBACK_MILLIS).max(0);
    let Ok(earliest) = storage.earliest_snapshots_since(since) else {
        return HashMap::new();
    };
    latest
        .iter()
        .filter_map(|stored| {
            let current = stored.snapshot.as_input();
            let earlier = earliest
                .iter()
                .map(|item| item.snapshot.as_input())
                .find(|row| {
                    row.provider == current.provider
                        && row.scope_key == current.scope_key
                        && row.window_kind == current.window_kind
                        && row.observed_at >= current.observed_at.saturating_sub(LOOKBACK_MILLIS)
                })?;
            exhaustion_at_millis(earlier, current).map(|at| (stored.id, at))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;
    use crate::domain::{Availability, Provider, Quality, QuotaSnapshot, WindowKind};

    const NOW: i64 = 1_700_000_000_000;

    fn row(used: f64, observed_at: i64, resets_at: Option<i64>) -> QuotaSnapshotInput {
        QuotaSnapshotInput {
            provider: Provider::Codex,
            scope_key: "primary".into(),
            window_kind: WindowKind::Rolling5h,
            limit_kind: LimitKind::Limited,
            window_duration_seconds: Some(18_000),
            used_percent: used,
            resets_at,
            observed_at,
            availability: Availability::Allowed,
            source_version: None,
            quality: Quality::Fresh,
            source_sequence: Uuid::new_v4(),
        }
    }

    #[test]
    fn steady_pace_projects_exhaustion_before_the_reset() {
        let reset = Some(NOW / 1_000 + 4 * 3_600);
        // 20 points in 30 minutes with 40 left: 60 more minutes.
        let earlier = row(40.0, NOW - 30 * 60_000, reset);
        let current = row(60.0, NOW, reset);
        assert_eq!(
            exhaustion_at_millis(&earlier, &current),
            Some(NOW + 60 * 60_000)
        );
    }

    #[test]
    fn no_projection_when_the_reset_comes_first_or_the_signal_is_weak() {
        let soon = Some(NOW / 1_000 + 600);
        assert_eq!(
            exhaustion_at_millis(&row(40.0, NOW - 30 * 60_000, soon), &row(60.0, NOW, soon)),
            None,
            "the allowance resets before it would run out"
        );
        let reset = Some(NOW / 1_000 + 4 * 3_600);
        let current = row(60.0, NOW, reset);
        assert_eq!(
            exhaustion_at_millis(&row(59.8, NOW - 30 * 60_000, reset), &current),
            None,
            "rise below the noise floor"
        );
        assert_eq!(
            exhaustion_at_millis(&row(40.0, NOW - 60_000, reset), &current),
            None,
            "readings too close together"
        );
        assert_eq!(
            exhaustion_at_millis(&row(90.0, NOW - 30 * 60_000, reset), &current),
            None,
            "usage fell"
        );
        assert_eq!(
            exhaustion_at_millis(
                &row(40.0, NOW - 30 * 60_000, Some(NOW / 1_000 - 100)),
                &current
            ),
            None,
            "the earlier reading belongs to the previous cycle"
        );
        let mut unlimited = row(0.0, NOW, reset);
        unlimited.limit_kind = LimitKind::Unlimited;
        assert_eq!(
            exhaustion_at_millis(&row(0.0, NOW - 30 * 60_000, reset), &unlimited),
            None
        );
        assert_eq!(
            exhaustion_at_millis(
                &row(80.0, NOW - 30 * 60_000, reset),
                &row(100.0, NOW, reset)
            ),
            None,
            "already exhausted"
        );
    }

    #[test]
    fn stored_history_yields_projections_per_window() {
        let temp = tempfile::tempdir().unwrap();
        let storage = Storage::open(temp.path().join("usage.sqlite3")).unwrap();
        let reset = Some(NOW / 1_000 + 4 * 3_600);
        let mut other_scope = row(10.0, NOW, reset);
        other_scope.scope_key = "secondary".into();
        let rows = [
            row(5.0, NOW - 3 * 3_600_000, reset), // outside the lookback
            row(40.0, NOW - 30 * 60_000, reset),
            row(50.0, NOW - 15 * 60_000, reset),
            row(60.0, NOW, reset),
            other_scope,
        ]
        .map(|input| QuotaSnapshot::new(input).unwrap());
        storage.insert_snapshots(&rows).unwrap();

        let latest = storage.latest_snapshots().unwrap();
        let projected = projections(&storage, &latest);
        let primary = latest
            .iter()
            .find(|stored| stored.snapshot.as_input().scope_key == "primary")
            .unwrap();
        assert_eq!(projected.get(&primary.id), Some(&(NOW + 60 * 60_000)));
        assert_eq!(projected.len(), 1, "a single reading has no pace");
    }
}
