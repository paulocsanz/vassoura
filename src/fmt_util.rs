use std::time::SystemTime;

pub const GIB: u64 = 1024 * 1024 * 1024;

pub fn human(bytes: u64) -> String {
    humansize::format_size(bytes, humansize::BINARY)
}

/// Human-readable byte size for cleanup reports: base-1024 units
/// (`B`, `KB`, `MB`, `GB`) with exactly 1 decimal place for values
/// >= 1024 (`1536` -> `"1.5 KB"`, `GIB` -> `"1.0 GB"`); values below
/// 1024 render as a whole number + `" B"` (`500` -> `"500 B"`).
///
/// Kept alongside [`human`] (humansize, `KiB`, 2 decimals) for legacy
/// CLI output stability; new reporting surfaces should prefer this.
pub fn fmt_bytes(bytes: u64) -> String {
    const UNIT: f64 = 1024.0;
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut idx = 0;
    let mut scaled = bytes as f64;
    while idx < UNITS.len() - 1 && scaled >= UNIT {
        scaled /= UNIT;
        idx += 1;
    }
    if idx == 0 {
        return format!("{bytes} B");
    }
    // Single rounding point: round once to tenths, then format with one
    // decimal so the explicit zero is preserved (`1.0 GB`, not `1 GB`).
    let tenths = (scaled * 10.0).round() / 10.0;
    format!("{tenths:.1} {}", UNITS[idx])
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

/// Human-readable byte size for cleanup reports: base-1024 units
/// (`B`, `KB`, `MB`, `GB`) with exactly 1 decimal place for values
/// >= 1024 (`1536` -> `"1.5 KB"`, `GIB` -> `"1.0 GB"`); values below
/// 1024 render as a whole number + `" B"` (`500` -> `"500 B"`).
///
/// Kept alongside [`human`] (humansize, `KiB`, 2 decimals) for legacy
/// CLI output stability; new reporting surfaces should prefer this.
pub fn fmt_bytes(bytes: u64) -> String {
    const UNIT: f64 = 1024.0;
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut idx = 0;
    let mut scaled = bytes as f64;
    while idx < UNITS.len() - 1 && scaled >= UNIT {
        scaled /= UNIT;
        idx += 1;
    }
    if idx == 0 {
        return format!("{bytes} B");
    }
    // Single rounding point: round once to tenths, and promote if rounding pushes
    // 1023.9x up to 1024.0 before the final unit (e.g. "1024.0 KB" -> "1.0 MB").
    let mut tenths = (scaled * 10.0).round() / 10.0;
    if tenths >= UNIT && idx < UNITS.len() - 1 {
        tenths = 1.0;
        idx += 1;
    }
    format!("{tenths:.1} {}", UNITS[idx])
}

/// Parses a human-written size string into bytes, using binary (base-1024)
/// units — the inverse of [`human`].
///
/// Accepted suffixes (case-insensitive, optional whitespace between number
/// and unit): `B` (1024^0), `KB` (1024^1), `MB` (1024^2), `GB` (1024^3).
///
/// Returns `None` for anything else — never panics:
///
/// | Input            | Result | Why                                    |
/// |------------------|--------|----------------------------------------|
/// | `"10 B"`, `"10B"`| `Some(10)` | happy path, space optional         |
/// | `"1 kb"`, `"2  MB"` | `Some(...)` | case + arbitrary spacing tolerated |
/// | `""`, `"   "`    | `None` | empty / whitespace-only                 |
/// | `"abc"`, `"B"`   | `None` | leading non-digit                       |
/// | `"-5 B"`, `"+1 KB"` | `None` | sign is not an ASCII digit          |
/// | `"42"`           | `None` | missing unit (ambiguous)                |
/// | `"1.5 GB"`       | `None` | decimals out of scope                   |
/// | `"1 TB"`, `"1 KiB"` | `None` | unsupported suffix                   |
/// | `"12 34 B"`      | `None` | second run of digits is not a unit      |
/// | `"99999999999999999999 B"` | `None` | does not fit `u64`           |
/// | `18446744073709551615 KB` | `None` | `checked_mul` overflow        |
/// | `"18446744073709551615 B"` | `Some(u64::MAX)` | exactly at the limit |
///
/// Pure and deterministic: no clock, no I/O, no global state.
pub fn parse_size_unit(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let digits_end = s.find(|c: char| !c.is_ascii_digit())?;
    // No unit at all ("42") is ambiguous: the card requires an explicit suffix.
    let (digits, unit) = s.split_at(digits_end);
    let n: u64 = digits.parse().ok()?;
    let mult: u64 = match unit.trim().to_ascii_uppercase().as_str() {
        "B" => 1,
        "KB" => 1024,
        "MB" => 1024 * 1024,
        "GB" => 1024 * 1024 * 1024,
        _ => return None,
    };
    n.checked_mul(mult)
}
#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn test_p0_1_parse_size_unit_happy() {
        // The four literal examples from the card.
        assert_eq!(parse_size_unit("10 B"), Some(10));
        assert_eq!(parse_size_unit("1 KB"), Some(1024));
        assert_eq!(parse_size_unit("2 MB"), Some(2 * 1024 * 1024));
        assert_eq!(parse_size_unit("1 GB"), Some(1024 * 1024 * 1024));
        // Format tolerance: no space, lowercase, double space, zero.
        assert_eq!(parse_size_unit("512B"), Some(512));
        assert_eq!(parse_size_unit("1 kb"), Some(1024));
        assert_eq!(parse_size_unit("2  MB"), Some(2 * 1024 * 1024));
        assert_eq!(parse_size_unit("0 B"), Some(0));
    }

    #[test]
    fn test_p0_2_parse_size_unit_invalid_returns_none() {
        for bad in [
            "",           // empty
            "   ",        // whitespace only
            "abc",        // leading text
            "-5 B",       // negative
            "+1 KB",      // explicit sign
            "1.5 GB",     // decimal (out of scope)
            "1 TB",       // unit above GB
            "1 KiB",      // IEC binary suffix not supported
            "B",          // unit without a number
            "42",         // number without a unit (ambiguous)
            "12 34 B",    // digit run is not a unit
        ] {
            assert_eq!(parse_size_unit(bad), None, "expected None for {bad:?}");
        }
    }

    #[test]
    fn test_p0_3_parse_size_unit_overflow_and_purity() {
        // Multiplication overflow (mult = 1024^3 wraps u64::MAX).
        assert_eq!(parse_size_unit("18446744073709551615 KB"), None);
        // Parse overflow: the digit run does not fit u64 at all.
        assert_eq!(parse_size_unit("99999999999999999999 B"), None);
        // Exact boundary with mult = 1 is valid.
        assert_eq!(parse_size_unit("18446744073709551615 B"), Some(u64::MAX));
        // Purity/determinism: same input, same output, twice.
        let a = parse_size_unit("2 MB");
        let b = parse_size_unit("2 MB");
        assert_eq!(a, b);
        assert_eq!(a, Some(2 * 1024 * 1024));
        // Neighbors untouched: constants and formatters still hold.
        assert_eq!(GIB, 1_073_741_824);
        assert_eq!(human(1024 * 1024 * 1024), "1 GiB");
    }

    /// P0-1: happy path across all units (B, KB, MB, GB), 1 decimal place.
    #[test]
    fn test_p0_fmt_bytes_happy_path_all_units() {
        assert_eq!(fmt_bytes(500), "500 B");
        assert_eq!(fmt_bytes(1536), "1.5 KB");
        assert_eq!(fmt_bytes(1_572_864), "1.5 MB"); // 1.5 * 1024 * 1024
        assert_eq!(fmt_bytes(1_073_741_824), "1.0 GB"); // explicit zero
    }

    /// P0-2: zero and exact unit boundaries (base 1024).
    #[test]
    fn test_p0_fmt_bytes_zero_and_exact_boundaries() {
        assert_eq!(fmt_bytes(0), "0 B");
        assert_eq!(fmt_bytes(1023), "1023 B");
        assert_eq!(fmt_bytes(1024), "1.0 KB");
        assert_eq!(fmt_bytes(1024 * 1024), "1.0 MB");
        assert_eq!(fmt_bytes(1024 * 1024 * 1024), "1.0 GB");
        // Deterministic: same input, same output.
        assert_eq!(fmt_bytes(999_999), fmt_bytes(999_999));
    }

    /// P0-3: no regression on legacy `human` (CLI output stability) +
    /// rounding of 1 decimal place and large values without panic.
    #[test]
    fn test_p0_fmt_bytes_no_regression_on_human_and_large_values() {
        // Legacy contract locked: humansize BINARY, 2 decimals, KiB suffix.
        assert_eq!(human(1536), "1.50 KiB");
        // GIB constant (fmt_util.rs) still renders as exact GB boundary.
        assert_eq!(fmt_bytes(GIB), "1.0 GB");
        // Single rounding point: 1_610_612 B = 1.5353... MB -> "1.5 MB".
        assert_eq!(fmt_bytes(1_610_612), "1.5 MB");
        // Half-tenth boundary must not double-round upward: 1.545 MB -> "1.5 MB".
        assert_eq!(fmt_bytes(1_620_000), "1.5 MB");
        // Rounding at 1023.96+ promotes to 1.0 of the next unit instead of "1024.0".
        assert_eq!(fmt_bytes(1_048_550), "1.0 MB");
        assert_eq!(fmt_bytes(1_073_700_000), "1.0 GB");
        // u64::MAX renders without panic (deterministic, no overflow).
        let big = fmt_bytes(u64::MAX);
        assert_eq!(big, fmt_bytes(u64::MAX));
        assert!(big.ends_with(" GB"));
    }
}
