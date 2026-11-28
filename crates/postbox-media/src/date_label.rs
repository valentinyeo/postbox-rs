//! Human-readable labels for timeline date dividers.
//!
//! Slack and WhatsApp both send an ISO day (`2026-11-28`). A reader should never see that raw
//! string, so the day is turned into `Today · Nov 28`, `Yesterday · Nov 27`, `Nov 26` for the rest
//! of the week, and `Wed, Nov 25` (plus the year once it differs) for older days.

use crate::age::{days_from_civil, parse_civil_date};

/// Three-letter month labels, indexed from January.
pub const MONTH_LABELS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Three-letter weekday labels, indexed by `days_since_epoch.rem_euclid(7)` offset from Thursday.
pub const WEEKDAY_LABELS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

/// Days in a single calendar day.
const SECONDS_PER_DAY: i64 = 86_400;
/// 1970-01-01 was a Thursday, so a day counter maps to a weekday with this offset.
const THURSDAY_INDEX: i64 = 4;
/// Days back from today that still show a bare `Nov 26` instead of a weekday.
const BARE_MONTH_LABEL_DAYS: i64 = 6;

/// Weekday label for a day counted from the Unix epoch (`Thu` for `1970-01-01`).
pub fn weekday_label(days_since_epoch: i64) -> &'static str {
    let index = (days_since_epoch + THURSDAY_INDEX).rem_euclid(7) as usize;
    WEEKDAY_LABELS[index]
}

/// Formats an ISO day prefix (`2026-11-28`, or a full timestamp) relative to `now_unix`.
///
/// Unparseable input is returned unchanged so an odd server format still shows something.
pub fn format_date_label(day: &str, now_unix: i64) -> String {
    let Some((year, month, day_of_month)) = parse_civil_date(day) else {
        return day.to_owned();
    };
    let month_index = (month - 1) as usize;
    let Some(month_label) = MONTH_LABELS.get(month_index) else {
        return day.to_owned();
    };
    let day_label = format!("{month_label} {day_of_month}");
    let days = days_from_civil(year, month, day_of_month);
    let today = now_unix.div_euclid(SECONDS_PER_DAY);
    match today - days {
        0 => format!("Today \u{00B7} {day_label}"),
        1 => format!("Yesterday \u{00B7} {day_label}"),
        age if (2..=BARE_MONTH_LABEL_DAYS).contains(&age) => day_label,
        _ if year == civil_year(now_unix) => {
            format!("{}, {day_label}", weekday_label(days))
        }
        _ => format!("{day_label}, {year}"),
    }
}

/// Calendar year of `now_unix`, used to decide whether a label needs its year.
fn civil_year(now_unix: i64) -> i64 {
    let days = now_unix.div_euclid(SECONDS_PER_DAY);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    yoe + era * 400 + i64::from(month <= 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-11-28T12:00:00Z.
    const NOW: i64 = 1_795_867_200;

    #[test]
    fn today_and_yesterday_carry_their_name() {
        assert_eq!(
            format_date_label("2026-11-28", NOW),
            "Today \u{00B7} Nov 28"
        );
        assert_eq!(
            format_date_label("2026-11-27", NOW),
            "Yesterday \u{00B7} Nov 27"
        );
        assert_eq!(
            format_date_label("2026-11-28T09:12:00Z", NOW),
            "Today \u{00B7} Nov 28"
        );
    }

    #[test]
    fn the_rest_of_this_week_stays_a_bare_month_day() {
        assert_eq!(format_date_label("2026-11-26", NOW), "Nov 26");
        assert_eq!(format_date_label("2026-11-22", NOW), "Nov 22");
    }

    #[test]
    fn older_days_gain_a_weekday_and_a_new_year_gains_the_year() {
        assert_eq!(format_date_label("2026-11-21", NOW), "Sat, Nov 21");
        // Just over a week back names its weekday, and a day only hours old still says Today.
        assert_eq!(format_date_label("2026-11-20", NOW), "Fri, Nov 20");
        assert_eq!(
            format_date_label("2026-11-28", NOW + 86_400),
            "Yesterday \u{00B7} Nov 28"
        );
        assert_eq!(format_date_label("2025-01-15", NOW), "Jan 15, 2025");
        assert_eq!(weekday_label(0), "Thu");
    }

    #[test]
    fn raw_iso_days_never_reach_the_screen() {
        for day in [
            "2026-11-28",
            "2026-11-27",
            "2026-11-26",
            "2026-11-21",
            "2025-01-15",
        ] {
            let label = format_date_label(day, NOW);
            assert!(!label.contains('-'), "{label} still looks like an ISO date");
        }
    }

    #[test]
    fn unparseable_input_is_returned_unchanged() {
        assert_eq!(format_date_label("Unknown date", NOW), "Unknown date");
        assert_eq!(format_date_label("2026-13-01", NOW), "2026-13-01");
    }
}
