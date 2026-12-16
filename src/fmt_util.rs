use std::time::SystemTime;

pub const GIB: u64 = 1024 * 1024 * 1024;

pub fn human(bytes: u64) -> String {
    humansize::format_size(bytes, humansize::BINARY)
}

/// Age in days from `t` to `now`. A future mtime counts as 0
/// (conservative: "too new to evict").
pub fn age_days(now: SystemTime, t: SystemTime) -> f64 {
    now.duration_since(t).map(|d| d.as_secs_f64() / 86400.0).unwrap_or(0.0)
}

pub fn now_iso() -> String {
    jiff::Timestamp::now().to_string()
}

/// Format an age in days as compact human text: whole hours under one day
/// (`"12h"`), whole days at or above it (`"3d"`). Negative or non-finite
/// values (NaN, ±inf) collapse to `"0h"`.
///
/// Contract (floor-locked, never rounds up):
/// - `0.5` -> `"12h"`, `0.999` -> `"23h"` (no `"24h"` leak below one day)
/// - `1.0` -> `"1d"` (exact boundary), `3.7` -> `"3d"`
/// - `-2.0`, `f64::NAN` -> `"0h"`
///
/// The `is_finite` guard runs before any comparison because `NAN` compares
/// `false` against every bound and would otherwise fall through to the day
/// branch as `"NaNd"`. `age_days` (above) never produces NaN/inf or negative
/// values, so the degenerate arm is purely defensive; absurd magnitudes (e.g.
/// `1e300`) saturate the `u64` cast instead of panicking.
pub fn format_age_days(days: f64) -> String {
    if !days.is_finite() || days < 0.0 {
        return "0h".to_string();
    }
    if days < 1.0 {
        return format!("{}h", (days * 24.0).floor() as u64);
    }
    format!("{}d", days.floor() as u64)
}

#[cfg(test)]
mod tests {
    use super::format_age_days;

    // p0-1 — happy path under one day: whole hours, floor-locked so the
    // 1-day edge never leaks "24h".
    #[test]
    fn test_p0_format_age_days_hours_below_one_day() {
        assert_eq!(format_age_days(0.5), "12h");
        assert_eq!(format_age_days(0.25), "6h");
        assert_eq!(format_age_days(0.0), "0h");
        assert_eq!(format_age_days(0.999), "23h");
    }

    // p0-2 — one day and above: whole days, floor (never rounds up);
    // exact boundary 1.0 -> "1d".
    #[test]
    fn test_p0_format_age_days_days_at_or_above_one() {
        assert_eq!(format_age_days(1.0), "1d");
        assert_eq!(format_age_days(3.7), "3d");
        assert_eq!(format_age_days(1.999), "1d");
        assert_eq!(format_age_days(40.0), "40d");
    }

    // p0-3 — degenerate inputs: negative, NaN and infinities collapse to
    // "0h" (NaN compares false against every bound, hence the is_finite guard).
    #[test]
    fn test_p0_format_age_days_degenerate_inputs() {
        assert_eq!(format_age_days(-2.0), "0h");
        assert_eq!(format_age_days(-0.001), "0h");
        assert_eq!(format_age_days(f64::NAN), "0h");
        assert_eq!(format_age_days(f64::INFINITY), "0h");
        assert_eq!(format_age_days(f64::NEG_INFINITY), "0h");
    }
}
