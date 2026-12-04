//! PORU-59: hibernate one chat or a whole workspace until a wake time.
//!
//! Everything here is pure local-time calendar math. Callers pass `now_unix` and the OS offset
//! from UTC, so presets, parsing and labels are testable without a clock or a tz database.
//! The offset is taken at `now`, so a wake time across a DST change can land an hour off.

use crate::{ChatKey, Provider};

const MINUTE_SECS: i64 = 60;
const HOUR_SECS: i64 = 3_600;
const DAY_SECS: i64 = 86_400;
const WEEK_SECS: i64 = 7 * DAY_SECS;
/// Longest typed duration accepted, so a typo cannot hibernate a chat for decades.
const MAX_RELATIVE_SECS: i64 = 366 * DAY_SECS;

const MORNING: i64 = 9 * HOUR_SECS;
const AFTERNOON: i64 = 14 * HOUR_SECS;
const EVENING: i64 = 18 * HOUR_SECS;
const NIGHT: i64 = 20 * HOUR_SECS;

const MONDAY: i64 = 0;
const FRIDAY: i64 = 4;
const SATURDAY: i64 = 5;

const WEEKDAY_SHORT: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const MONTH_SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// What a hibernation silences: one chat, or every chat of one connected account.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum HibernateTarget {
    Chat(ChatKey),
    Workspace {
        provider: Provider,
        /// Hub account id, such as the Slack team id.
        account: String,
    },
}

impl HibernateTarget {
    /// Primary key of the `hibernations` row for this target.
    pub fn storage_key(&self) -> String {
        match self {
            Self::Chat(key) => {
                let provider = key.provider.as_str();
                format!("chat:{provider}:{}:{}", key.account, key.id)
            }
            Self::Workspace { provider, account } => {
                format!("workspace:{}:{account}", provider.as_str())
            }
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Chat(_) => "chat",
            Self::Workspace { .. } => "workspace",
        }
    }

    pub fn provider(&self) -> Provider {
        match self {
            Self::Chat(key) => key.provider,
            Self::Workspace { provider, .. } => *provider,
        }
    }

    pub fn account(&self) -> &str {
        match self {
            Self::Chat(key) => &key.account,
            Self::Workspace { account, .. } => account,
        }
    }

    /// The chat id of a chat target, empty for a workspace.
    pub fn chat_id(&self) -> &str {
        match self {
            Self::Chat(key) => &key.id,
            Self::Workspace { .. } => "",
        }
    }

    /// Rebuilds a target from its stored columns; `None` for an unknown kind.
    pub fn from_parts(
        kind: &str,
        provider: Provider,
        account: &str,
        chat_id: &str,
    ) -> Option<Self> {
        match kind {
            "chat" => Some(Self::Chat(ChatKey::new(provider, account, chat_id))),
            "workspace" => Some(Self::Workspace {
                provider,
                account: account.to_owned(),
            }),
            _ => None,
        }
    }

    /// True when this target silences `chat`: the chat itself, or its whole account.
    pub fn matches_chat(&self, chat: &ChatKey) -> bool {
        match self {
            Self::Chat(key) => key == chat,
            Self::Workspace { provider, account } => {
                chat.provider == *provider && chat.account == *account
            }
        }
    }

    /// True only for a workspace target on this exact account.
    pub fn matches_account(&self, provider: Provider, account: &str) -> bool {
        match self {
            Self::Chat(_) => false,
            Self::Workspace {
                provider: own_provider,
                account: own_account,
            } => *own_provider == provider && own_account == account,
        }
    }
}

/// One stored hibernation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HibernateRule {
    pub target: HibernateTarget,
    pub wake_at_unix: i64,
    pub created_at_unix: i64,
    /// What the user called the target, such as `Engineering` or `innebyferal.slack.com`.
    pub label: String,
}

impl HibernateRule {
    /// A rule silences its target until `wake_at_unix`, then wakes on its own.
    pub fn is_active(&self, now_unix: i64) -> bool {
        now_unix < self.wake_at_unix
    }
}

/// One ready-made wake time offered by the `Ctrl+K` hibernate picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HibernatePreset {
    pub id: &'static str,
    pub label: String,
    pub subtitle: String,
    pub wake_at_unix: i64,
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Hinnant's `days_from_civil`).
pub fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `(year, month, day)` for days since 1970-01-01 (Hinnant's `civil_from_days`).
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month as u32, day as u32)
}

/// Day of the week for days since 1970-01-01, from `0` (Monday) to `6` (Sunday).
pub fn weekday_from_days(days: i64) -> i64 {
    (days + 3).rem_euclid(7)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    let leap = year.rem_euclid(4) == 0 && (year.rem_euclid(100) != 0 || year.rem_euclid(400) == 0);
    match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// `unix` split into local days since the epoch and local seconds into that day.
fn local_day_and_secs(unix: i64, tz_offset_secs: i32) -> (i64, i64) {
    let local = unix + i64::from(tz_offset_secs);
    (local.div_euclid(DAY_SECS), local.rem_euclid(DAY_SECS))
}

/// The UTC instant of local second `secs_of_day` on local day `days`.
fn local_instant(days: i64, secs_of_day: i64, tz_offset_secs: i32) -> i64 {
    days * DAY_SECS + secs_of_day - i64::from(tz_offset_secs)
}

/// First instant strictly after `now_unix` on `weekday` at local second `secs_of_day`.
fn next_weekday_at(now_unix: i64, tz_offset_secs: i32, weekday: i64, secs_of_day: i64) -> i64 {
    let (today, _) = local_day_and_secs(now_unix, tz_offset_secs);
    let ahead = (weekday - weekday_from_days(today)).rem_euclid(7);
    let candidate = local_instant(today + ahead, secs_of_day, tz_offset_secs);
    if candidate > now_unix {
        candidate
    } else {
        candidate + WEEK_SECS
    }
}

/// Today at local second `secs_of_day` when that is still ahead, otherwise tomorrow.
fn next_clock_at(now_unix: i64, tz_offset_secs: i32, secs_of_day: i64) -> i64 {
    let (today, _) = local_day_and_secs(now_unix, tz_offset_secs);
    let candidate = local_instant(today, secs_of_day, tz_offset_secs);
    if candidate > now_unix {
        candidate
    } else {
        candidate + DAY_SECS
    }
}

/// The picker's ready-made wake times, best guess first.
///
/// From Friday noon through Sunday, "Monday morning" moves to the top: that is when a
/// workspace usually needs to come back. Two presets that land on the same instant keep
/// only the first.
pub fn hibernate_presets(now_unix: i64, tz_offset_secs: i32) -> Vec<HibernatePreset> {
    let tz = i64::from(tz_offset_secs);
    let (today, secs) = local_day_and_secs(now_unix, tz_offset_secs);
    let hour = secs / HOUR_SECS;
    let weekday = weekday_from_days(today);
    let at = |days: i64, secs_of_day: i64| local_instant(days, secs_of_day, tz_offset_secs);

    let mut picks: Vec<(&'static str, &'static str, i64)> = Vec::with_capacity(6);
    if hour < 21 {
        let later_local = now_unix + tz + 3 * HOUR_SECS;
        let past_hour = later_local.rem_euclid(HOUR_SECS);
        let round_up = (HOUR_SECS - past_hour).rem_euclid(HOUR_SECS);
        let later = later_local + round_up - tz;
        picks.push(("later_today", "Later today", later));
    }
    if hour < 17 {
        picks.push(("this_evening", "This evening", at(today, EVENING)));
    }
    let tomorrow = at(today + 1, MORNING);
    picks.push(("tomorrow_morning", "Tomorrow morning", tomorrow));
    if weekday < SATURDAY {
        let saturday = at(today + SATURDAY - weekday, MORNING);
        picks.push(("this_weekend", "This weekend", saturday));
    }
    let monday = next_weekday_at(now_unix, tz_offset_secs, MONDAY, MORNING);
    let monday_pick = ("monday_morning", "Monday morning", monday);
    if (weekday == FRIDAY && hour >= 12) || weekday >= SATURDAY {
        picks.insert(0, monday_pick);
    } else {
        picks.push(monday_pick);
    }
    picks.push(("next_week", "Next week", at(today + 7, MORNING)));

    let mut presets: Vec<HibernatePreset> = Vec::with_capacity(picks.len());
    for (id, label, wake_at_unix) in picks {
        if presets.iter().any(|p| p.wake_at_unix == wake_at_unix) {
            continue;
        }
        presets.push(HibernatePreset {
            id,
            label: label.to_owned(),
            subtitle: format_wake_time(wake_at_unix, now_unix, tz_offset_secs),
            wake_at_unix,
        });
    }
    presets
}

/// Short wake label: `Today 18:00`, `Tomorrow 09:00`, `Mon 09:00` or `14 Dec 09:00`.
pub fn format_wake_time(wake_at_unix: i64, now_unix: i64, tz_offset_secs: i32) -> String {
    let (today, _) = local_day_and_secs(now_unix, tz_offset_secs);
    let (wake_day, wake_secs) = local_day_and_secs(wake_at_unix, tz_offset_secs);
    let hour = wake_secs / HOUR_SECS;
    let minute = (wake_secs % HOUR_SECS) / MINUTE_SECS;
    let clock = format!("{hour:02}:{minute:02}");
    match wake_day - today {
        0 => format!("Today {clock}"),
        1 => format!("Tomorrow {clock}"),
        2..=6 => {
            let name = WEEKDAY_SHORT[weekday_from_days(wake_day) as usize];
            format!("{name} {clock}")
        }
        _ => {
            let (_, month, day) = civil_from_days(wake_day);
            let month_name = MONTH_SHORT[(month - 1) as usize];
            format!("{day} {month_name} {clock}")
        }
    }
}

/// Parses a typed wake time into a Unix instant strictly after `now_unix`.
///
/// Understands durations (`30m`, `in 3 hours`, `1w`), weekdays with an optional time
/// (`mon`, `monday morning`, `fri 18:00`), named times (`tomorrow 8:30`, `tonight`,
/// `weekend`, `next week`), clock times (`6pm`, `9:30`) and ISO dates (`2026-12-14 17:45`).
pub fn parse_hibernate_time(input: &str, now_unix: i64, tz_offset_secs: i32) -> Option<i64> {
    let lowered = input.trim().to_ascii_lowercase();
    let mut words: Vec<&str> = lowered.split_whitespace().collect();
    if let Some(first) = words.first()
        && matches!(*first, "until" | "till" | "til")
    {
        words.remove(0);
    }
    let wake = parse_words(&words, now_unix, tz_offset_secs)?;
    (wake > now_unix).then_some(wake)
}

fn parse_words(words: &[&str], now_unix: i64, tz_offset_secs: i32) -> Option<i64> {
    let (first, rest) = words.split_first()?;
    let (today, _) = local_day_and_secs(now_unix, tz_offset_secs);
    let at = |days: i64, secs_of_day: i64| local_instant(days, secs_of_day, tz_offset_secs);
    match (*first, rest) {
        ("in", _) => Some(now_unix + parse_relative(&rest.concat())?),
        ("tomorrow", _) => Some(at(today + 1, time_of_day(rest)?)),
        ("today", [_, ..]) => Some(at(today, time_of_day(rest)?)),
        ("tonight", []) => Some(at(today, NIGHT)),
        ("weekend", []) | ("this", ["weekend"]) => {
            let saturday = next_weekday_at(now_unix, tz_offset_secs, SATURDAY, MORNING);
            Some(saturday)
        }
        ("next", ["week"]) => Some(at(today + 7 - weekday_from_days(today), MORNING)),
        ("next", [day, tail @ ..]) => {
            let weekday = weekday_index(day)?;
            let secs_of_day = time_of_day(tail)?;
            let wake = next_weekday_at(now_unix, tz_offset_secs, weekday, secs_of_day);
            Some(wake)
        }
        (word, _) => {
            if let Some(weekday) = weekday_index(word) {
                let secs_of_day = time_of_day(rest)?;
                let wake = next_weekday_at(now_unix, tz_offset_secs, weekday, secs_of_day);
                return Some(wake);
            }
            if let Some(days) = parse_iso_date(word) {
                return Some(at(days, time_of_day(rest)?));
            }
            let joined = words.concat();
            if let Some(secs) = parse_relative(&joined) {
                return Some(now_unix + secs);
            }
            let secs_of_day = parse_clock(&joined, false)?;
            Some(next_clock_at(now_unix, tz_offset_secs, secs_of_day))
        }
    }
}

fn weekday_index(word: &str) -> Option<i64> {
    let index = match word {
        "mon" | "monday" => 0,
        "tue" | "tues" | "tuesday" => 1,
        "wed" | "weds" | "wednesday" => 2,
        "thu" | "thur" | "thurs" | "thursday" => 3,
        "fri" | "friday" => 4,
        "sat" | "saturday" => 5,
        "sun" | "sunday" => 6,
        _ => return None,
    };
    Some(index)
}

/// Local seconds into the day for the words after a day word. No words means the morning.
fn time_of_day(words: &[&str]) -> Option<i64> {
    let words = match words {
        ["at", tail @ ..] => tail,
        _ => words,
    };
    match words {
        [] | ["morning"] => Some(MORNING),
        ["afternoon"] => Some(AFTERNOON),
        ["evening"] => Some(EVENING),
        ["night"] => Some(NIGHT),
        _ => parse_clock(&words.concat(), true),
    }
}

/// Parses `18:00`, `9:30`, `6pm`, `9:30am` or `12am` into local seconds into the day.
/// A bare hour (`8`) only counts after a day word, where it cannot be a duration.
fn parse_clock(text: &str, allow_bare_hour: bool) -> Option<i64> {
    let (digits, meridiem) = if let Some(head) = text.strip_suffix("am") {
        (head, Some(false))
    } else if let Some(head) = text.strip_suffix("pm") {
        (head, Some(true))
    } else {
        (text, None)
    };
    let (hour_text, minute_text) = match digits.split_once(':') {
        Some((hour, minute)) => (hour, Some(minute)),
        None => (digits, None),
    };
    if meridiem.is_none() && minute_text.is_none() && !allow_bare_hour {
        return None;
    }
    let hour = parse_number(hour_text, 2)?;
    let minute = match minute_text {
        Some(text) if text.len() == 2 => parse_number(text, 2)?,
        Some(_) => return None,
        None => 0,
    };
    if minute > 59 {
        return None;
    }
    let hour = match meridiem {
        Some(pm) => {
            if !(1..=12).contains(&hour) {
                return None;
            }
            let base = hour % 12;
            if pm { base + 12 } else { base }
        }
        None if hour <= 23 => hour,
        None => return None,
    };
    Some(hour * HOUR_SECS + minute * MINUTE_SECS)
}

/// ASCII digits only, at most `max_len` of them.
fn parse_number(text: &str, max_len: usize) -> Option<i64> {
    if text.is_empty() || text.len() > max_len || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// `30m`, `2h`, `3hours`, `2d` or `1w` (spaces already removed) into seconds.
fn parse_relative(text: &str) -> Option<i64> {
    let split = text.find(|c: char| !c.is_ascii_digit())?;
    let (amount, unit) = text.split_at(split);
    let amount = parse_number(amount, 4)?;
    let unit_secs = match unit {
        "m" | "min" | "mins" | "minute" | "minutes" => MINUTE_SECS,
        "h" | "hr" | "hrs" | "hour" | "hours" => HOUR_SECS,
        "d" | "day" | "days" => DAY_SECS,
        "w" | "wk" | "wks" | "week" | "weeks" => WEEK_SECS,
        _ => return None,
    };
    let secs = amount.checked_mul(unit_secs)?;
    (1..=MAX_RELATIVE_SECS).contains(&secs).then_some(secs)
}

/// `YYYY-MM-DD` into local days since the epoch.
fn parse_iso_date(word: &str) -> Option<i64> {
    let mut parts = word.split('-');
    let year = parse_number(parts.next()?, 4)?;
    let month = parse_number(parts.next()?, 2)?;
    let day = parse_number(parts.next()?, 2)?;
    if parts.next().is_some() || year < 1970 || !(1..=12).contains(&month) {
        return None;
    }
    let (month, day) = (month as u32, day as u32);
    if day == 0 || day > days_in_month(year, month) {
        return None;
    }
    Some(days_from_civil(year, month, day))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Friday 2026-12-04 00:00 UTC.
    const FRI: i64 = 1_796_342_400;

    /// UTC instant `days` after Friday 2026-12-04 at `hour:minute`.
    fn at(days: i64, hour: i64, minute: i64) -> i64 {
        FRI + days * DAY_SECS + hour * HOUR_SECS + minute * MINUTE_SECS
    }

    fn ids(presets: &[HibernatePreset]) -> Vec<&'static str> {
        presets.iter().map(|p| p.id).collect()
    }

    fn parse(input: &str, now: i64) -> Option<i64> {
        parse_hibernate_time(input, now, 0)
    }

    #[test]
    fn hinnant_round_trips_dates_and_weekdays() {
        let days = FRI / DAY_SECS;
        assert_eq!(days_from_civil(2026, 12, 4), days);
        assert_eq!(civil_from_days(days), (2026, 12, 4));
        assert_eq!(weekday_from_days(days), FRIDAY);
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(weekday_from_days(0), 3, "1970-01-01 was a Thursday");
        let leap = days_from_civil(2024, 2, 29);
        assert_eq!(civil_from_days(leap), (2024, 2, 29));
        assert_eq!(civil_from_days(leap + 1), (2024, 3, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
    }

    #[test]
    fn midweek_presets_keep_their_natural_order() {
        let wednesday = at(-2, 10, 0);
        let presets = hibernate_presets(wednesday, 0);
        assert_eq!(
            ids(&presets),
            [
                "later_today",
                "this_evening",
                "tomorrow_morning",
                "this_weekend",
                "monday_morning",
                "next_week",
            ]
        );
        let wakes: Vec<i64> = presets.iter().map(|p| p.wake_at_unix).collect();
        assert_eq!(
            wakes,
            [
                at(-2, 13, 0),
                at(-2, 18, 0),
                at(-1, 9, 0),
                at(1, 9, 0),
                at(3, 9, 0),
                at(5, 9, 0),
            ]
        );
        assert_eq!(presets[0].subtitle, "Today 13:00");
        assert_eq!(presets[4].subtitle, "Mon 09:00");
        assert_eq!(presets[5].subtitle, "9 Dec 09:00");
    }

    #[test]
    fn friday_afternoon_promotes_monday_morning_to_the_top() {
        let presets = hibernate_presets(at(0, 15, 0), 0);
        assert_eq!(presets[0].id, "monday_morning");
        assert_eq!(presets[0].label, "Monday morning");
        assert_eq!(presets[0].wake_at_unix, at(3, 9, 0));
        assert_eq!(presets[0].subtitle, "Mon 09:00");
        // Later today and this evening both land on 18:00; Saturday 09:00 twice too.
        assert_eq!(
            ids(&presets),
            [
                "monday_morning",
                "later_today",
                "tomorrow_morning",
                "next_week",
            ]
        );

        let noon = hibernate_presets(at(0, 12, 0), 0);
        assert_eq!(noon[0].id, "monday_morning");
        let before_noon = hibernate_presets(at(0, 11, 59), 0);
        assert_eq!(before_noon[0].id, "later_today");
        let friday_morning = hibernate_presets(at(0, 11, 0), 0);
        assert_eq!(friday_morning[0].id, "later_today");
        assert!(ids(&friday_morning).contains(&"monday_morning"));
    }

    #[test]
    fn the_weekend_promotes_monday_and_drops_this_weekend() {
        for now in [at(1, 10, 0), at(2, 10, 0), at(2, 22, 30)] {
            let presets = hibernate_presets(now, 0);
            assert_eq!(presets[0].id, "monday_morning", "at {now}");
            assert_eq!(presets[0].wake_at_unix, at(3, 9, 0));
            assert!(!ids(&presets).contains(&"this_weekend"));
        }
        // On Sunday, tomorrow morning is Monday morning, so it is listed once.
        let sunday = hibernate_presets(at(2, 10, 0), 0);
        assert!(!ids(&sunday).contains(&"tomorrow_morning"));
        // Late Sunday evening has no "later today".
        let late = hibernate_presets(at(2, 22, 30), 0);
        assert!(!ids(&late).contains(&"later_today"));
    }

    #[test]
    fn presets_follow_the_local_day_not_the_utc_day() {
        // UTC is already Saturday 02:00, but local time is Friday 20:00.
        let tz = -6 * 3_600;
        let presets = hibernate_presets(at(1, 2, 0), tz);
        assert_eq!(presets[0].id, "monday_morning");
        assert_eq!(presets[0].wake_at_unix, at(3, 15, 0), "Mon 09:00 local");
        assert_eq!(presets[0].subtitle, "Mon 09:00");
        let later = presets.iter().find(|p| p.id == "later_today").unwrap();
        assert_eq!(later.subtitle, "Today 23:00");
        // Half-hour zones round to the next local whole hour.
        let india = hibernate_presets(at(-2, 4, 50), 5 * 3_600 + 1_800);
        assert_eq!(india[0].id, "later_today");
        assert_eq!(india[0].subtitle, "Today 14:00");
    }

    #[test]
    fn later_today_rounds_up_and_disappears_after_nine() {
        let presets = hibernate_presets(at(-2, 10, 20), 0);
        assert_eq!(presets[0].wake_at_unix, at(-2, 14, 0));
        let evening = hibernate_presets(at(-2, 21, 0), 0);
        assert!(!ids(&evening).contains(&"later_today"));
        assert!(!ids(&evening).contains(&"this_evening"));
    }

    #[test]
    fn parses_durations() {
        let now = at(-2, 10, 0);
        assert_eq!(parse("30m", now), Some(now + 1_800));
        assert_eq!(parse("2h", now), Some(now + 7_200));
        assert_eq!(parse("4h", now), Some(now + 4 * HOUR_SECS));
        assert_eq!(parse("in 4h", now), Some(now + 4 * 3_600));
        assert_eq!(parse("in 3 hours", now), Some(now + 3 * 3_600));
        assert_eq!(parse("45 min", now), Some(now + 45 * 60));
        assert_eq!(parse("2d", now), Some(now + 2 * DAY_SECS));
        assert_eq!(parse("1w", now), Some(now + WEEK_SECS));
        assert_eq!(parse("0m", now), None);
        assert_eq!(parse("9999w", now), None);
    }

    #[test]
    fn parses_weekdays_with_optional_times() {
        let now = at(-2, 10, 0);
        assert_eq!(parse("mon", now), Some(at(3, 9, 0)));
        assert_eq!(parse("Mon 9:00", now), Some(at(3, 9, 0)));
        assert_eq!(parse("Monday", now), Some(at(3, 9, 0)));
        assert_eq!(parse("monday morning", now), Some(at(3, 9, 0)));
        assert_eq!(parse("mon 9am", now), Some(at(3, 9, 0)));
        assert_eq!(parse("mon 09:30", now), Some(at(3, 9, 30)));
        assert_eq!(parse("next monday", now), Some(at(3, 9, 0)));
        assert_eq!(parse("tue 14:00", now), Some(at(4, 14, 0)));
        assert_eq!(parse("fri 18:00", now), Some(at(0, 18, 0)));
        assert_eq!(parse("sat", now), Some(at(1, 9, 0)));
        assert_eq!(parse("sun", now), Some(at(2, 9, 0)));
        // Today's weekday: later today when still ahead, otherwise next week.
        assert_eq!(parse("wed 11:00", now), Some(at(-2, 11, 0)));
        assert_eq!(parse("wed 9am", now), Some(at(5, 9, 0)));
        assert_eq!(parse("mon 25:00", now), None);
    }

    #[test]
    fn parses_named_times() {
        let now = at(-2, 10, 0);
        assert_eq!(parse("tomorrow", now), Some(at(-1, 9, 0)));
        assert_eq!(parse("tomorrow morning", now), Some(at(-1, 9, 0)));
        assert_eq!(parse("tomorrow afternoon", now), Some(at(-1, 14, 0)));
        assert_eq!(parse("tomorrow evening", now), Some(at(-1, 18, 0)));
        assert_eq!(parse("tomorrow 8:30", now), Some(at(-1, 8, 30)));
        assert_eq!(parse("tonight", now), Some(at(-2, 20, 0)));
        assert_eq!(parse("weekend", now), Some(at(1, 9, 0)));
        assert_eq!(parse("this weekend", now), Some(at(1, 9, 0)));
        assert_eq!(parse("next week", now), Some(at(3, 9, 0)));
        assert_eq!(parse("until tomorrow", now), Some(at(-1, 9, 0)));
        // Tonight has passed after 20:00.
        assert_eq!(parse("tonight", at(-2, 21, 0)), None);
    }

    #[test]
    fn parses_clock_times_today_or_tomorrow() {
        let now = at(-2, 10, 0);
        assert_eq!(parse("18:00", now), Some(at(-2, 18, 0)));
        assert_eq!(parse("9:30", now), Some(at(-1, 9, 30)));
        assert_eq!(parse("6pm", now), Some(at(-2, 18, 0)));
        assert_eq!(parse("6 pm", now), Some(at(-2, 18, 0)));
        assert_eq!(parse("9:30am", now), Some(at(-1, 9, 30)));
        assert_eq!(parse("12pm", now), Some(at(-2, 12, 0)));
        assert_eq!(parse("12am", now), Some(at(-1, 0, 0)));
        assert_eq!(parse("13pm", now), None);
        assert_eq!(parse("25:00", now), None);
        assert_eq!(parse("9:5", now), None);
    }

    #[test]
    fn parses_iso_dates_and_rejects_the_past() {
        let now = at(-2, 10, 0);
        assert_eq!(parse("2026-12-07 09:00", now), Some(at(3, 9, 0)));
        assert_eq!(parse("2026-12-14", now), Some(at(10, 9, 0)));
        assert_eq!(parse("2026-12-14", now), Some(1_797_238_800));
        assert_eq!(parse("2026-12-14 17:45", now), Some(at(10, 17, 45)));
        assert_eq!(parse("2025-01-01", now), None);
        assert_eq!(parse("2026-02-30", now), None);
        assert_eq!(parse("2026-13-01", now), None);
    }

    #[test]
    fn rejects_text_that_is_not_a_time() {
        let now = at(-2, 10, 0);
        for input in ["", "   ", "soon", "hibernate", "next", "in", "mon tea"] {
            assert_eq!(parse(input, now), None, "{input:?}");
        }
    }

    #[test]
    fn formats_wake_times_relative_to_today() {
        let now = at(-2, 10, 0);
        assert_eq!(format_wake_time(at(-2, 18, 0), now, 0), "Today 18:00");
        assert_eq!(format_wake_time(at(-1, 9, 0), now, 0), "Tomorrow 09:00");
        assert_eq!(format_wake_time(at(3, 9, 0), now, 0), "Mon 09:00");
        assert_eq!(format_wake_time(at(4, 9, 0), now, 0), "Tue 09:00");
        assert_eq!(format_wake_time(at(10, 9, 0), now, 0), "14 Dec 09:00");
        // A positive offset moves both the clock and the day.
        let late = format_wake_time(at(-2, 23, 0), now, 3_600);
        assert_eq!(late, "Tomorrow 00:00");
    }

    #[test]
    fn targets_match_their_chat_or_their_whole_account() {
        let engineering = ChatKey::new(Provider::Slack, "T1", "C-eng");
        let random = ChatKey::new(Provider::Slack, "T1", "C-random");
        let elsewhere = ChatKey::new(Provider::Slack, "T2", "C-eng");
        let chat = HibernateTarget::Chat(engineering.clone());
        let workspace = HibernateTarget::Workspace {
            provider: Provider::Slack,
            account: "T1".into(),
        };

        assert!(chat.matches_chat(&engineering));
        assert!(!chat.matches_chat(&random));
        assert!(workspace.matches_chat(&engineering));
        assert!(workspace.matches_chat(&random));
        assert!(!workspace.matches_chat(&elsewhere));
        assert!(workspace.matches_account(Provider::Slack, "T1"));
        assert!(!workspace.matches_account(Provider::Whatsapp, "T1"));
        assert!(!chat.matches_account(Provider::Slack, "T1"));

        assert_eq!(chat.storage_key(), "chat:slack:T1:C-eng");
        assert_eq!(workspace.storage_key(), "workspace:slack:T1");
        let rebuilt = HibernateTarget::from_parts("chat", Provider::Slack, "T1", "C-eng");
        assert_eq!(rebuilt, Some(chat));
        let rebuilt = HibernateTarget::from_parts("workspace", Provider::Slack, "T1", "");
        assert_eq!(rebuilt, Some(workspace));
        let unknown = HibernateTarget::from_parts("x", Provider::Slack, "T1", "");
        assert_eq!(unknown, None);
    }

    #[test]
    fn a_rule_is_active_until_its_wake_time() {
        let rule = HibernateRule {
            target: HibernateTarget::Chat(ChatKey::new(Provider::Slack, "T1", "C1")),
            wake_at_unix: 100,
            created_at_unix: 10,
            label: "general".into(),
        };
        assert!(rule.is_active(99));
        assert!(!rule.is_active(100));
        assert!(!rule.is_active(101));
    }
}
