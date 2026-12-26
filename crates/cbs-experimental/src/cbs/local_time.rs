// Date's local time over a captured zone, and the toLocaleTimeString and toLocaleDateString patterns. Times are Date
// time values: milliseconds since the epoch.
use super::processor::{LocalePart, LocalePattern, TimeZone};
use super::{number_string, units, Units};

const DAY: f64 = 86_400_000.0;

// TimeClip: NaN past 8.64e15 either way, else the integer part with -0 read as +0.
pub(super) fn time_clip(t: f64) -> f64 {
    if !t.is_finite() || t.abs() > 8.64e15 {
        return f64::NAN;
    }
    t.trunc() + 0.0
}

// The offset at `t`. Outside the captured range it is the one of the same date in the nearest captured year.
pub(super) fn nearest_offset(zone: &TimeZone, t: f64) -> Option<f64> {
    const YEAR: f64 = 365.2425 * DAY;
    let start = zone.transitions.first()?.0;
    if !t.is_finite() {
        return None;
    }
    let t = if t < start {
        t + ((start - t) / YEAR).ceil() * YEAR
    } else if t >= zone.end {
        t - (((t - zone.end) / YEAR).floor() + 1.0) * YEAR
    } else {
        t
    };
    // A zone captured for less than a year may still miss the date.
    let i = zone.transitions.partition_point(|(start, _)| *start <= t);
    Some(zone.transitions[i.max(1) - 1].1)
}

// Year, month and day of a day count from the epoch in the proleptic Gregorian calendar.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}
struct Fields {
    year: f64,
    // 0 for January.
    month: f64,
    day: f64,
    hours: f64,
    minutes: f64,
    seconds: f64,
}
// The calendar fields of a finite time value.
fn fields(t: f64) -> Fields {
    let days = (t / DAY).floor();
    let ms = t - days * DAY;
    let (year, month, day) = civil_from_days(days as i64);
    Fields {
        year: year as f64,
        month: (month - 1) as f64,
        day: day as f64,
        hours: (ms / 3_600_000.0).floor(),
        minutes: (ms / 60_000.0).floor() % 60.0,
        seconds: (ms / 1000.0).floor() % 60.0,
    }
}
// UTC(t) of ECMA-262 for local time `local`: the earliest instant whose local time it is, and for a local time a
// transition skips, the instant the offset before the transition gives. Outside the captured range the offset is the
// one `nearest_offset` gives.
pub(super) fn local_to_utc(zone: &TimeZone, local: f64) -> Result<f64, String> {
    if !local.is_finite() {
        return Ok(f64::NAN);
    }
    captured_instant(zone, local).or_else(|| Some(local - nearest_offset(zone, local)?)).ok_or_else(|| "local-time".into())
}
fn captured_instant(zone: &TimeZone, local: f64) -> Option<f64> {
    // Offsets stay within a day, so the instant lies within a day of `local` either way.
    let (first, low, high) = (zone.transitions.first()?, local - 2.0 * DAY, local + 2.0 * DAY);
    if !(low >= first.0 && high < zone.end) {
        return None;
    }
    let start = zone.transitions.partition_point(|(s, _)| *s <= low) - 1;
    let stop = zone.transitions.partition_point(|(s, _)| *s <= high);
    let next = |k: usize| zone.transitions.get(k + 1).map_or(zone.end, |t| t.0);
    let earliest = (start..stop)
        .map(|k| (k, local - zone.transitions[k].1))
        .filter(|&(k, u)| u >= zone.transitions[k].0 && u < next(k))
        .map(|(_, u)| u)
        .reduce(f64::min);
    if earliest.is_some() {
        return earliest;
    }
    for k in start + 1..stop {
        let ((at, after), before) = (zone.transitions[k], zone.transitions[k - 1].1);
        if local >= at + before && local < at + after {
            return Some(local - before);
        }
    }
    None
}

fn pad2(mut value: Units) -> Units {
    while value.len() < 2 {
        value.insert(0, 48);
    }
    value
}
fn digits(n: f64, two_digit: bool) -> Units {
    let text = number_string(n);
    if two_digit {
        pad2(text)
    } else {
        text
    }
}

// toLocaleTimeString() or toLocaleDateString() of `new Date(t)` in the captured pattern; a pattern the capture
// could not express declines.
pub(super) fn locale_string(zone: &TimeZone, pattern: Option<&LocalePattern>, t: f64) -> Result<Units, String> {
    let t = time_clip(t);
    if t.is_nan() { return Ok(units("Invalid Date")); }
    let f = fields(t + nearest_offset(zone, t).ok_or("local-time")?);
    let pattern = pattern.ok_or("locale-format")?;
    let hour = f.hours as usize;
    let mut out = Vec::new();
    for part in &pattern.parts {
        match part {
            LocalePart::Literal(text) => out.extend_from_slice(text),
            LocalePart::Year => out.extend(number_string(f.year)),
            LocalePart::Month { two_digit } => out.extend(digits(f.month + 1.0, *two_digit)),
            LocalePart::Day { two_digit } => out.extend(digits(f.day, *two_digit)),
            LocalePart::Hour => out.extend_from_slice(pattern.hours.get(hour).ok_or("locale-format")?),
            LocalePart::Minute { two_digit } => out.extend(digits(f.minutes, *two_digit)),
            LocalePart::Second { two_digit } => out.extend(digits(f.seconds, *two_digit)),
            LocalePart::DayPeriod => out.extend_from_slice(pattern.day_periods.get(hour).ok_or("locale-format")?),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone(transitions: &[(f64, f64)]) -> TimeZone {
        TimeZone { transitions: transitions.to_vec(), end: 4e12 }
    }
    const HOUR: f64 = 3_600_000.0;

    #[test]
    fn calendar_fields_follow_the_proleptic_gregorian_calendar() {
        for (t, date) in [
            (0.0, (1970.0, 0.0, 1.0)),
            (-1.0, (1969.0, 11.0, 31.0)),
            (951_782_400_000.0, (2000.0, 1.0, 29.0)),
            (-2_208_988_800_000.0, (1900.0, 0.0, 1.0)),
            (4_107_542_399_999.0, (2100.0, 1.0, 28.0)),
        ] {
            let f = fields(t);
            assert_eq!((f.year, f.month, f.day), date, "{t}");
        }
    }

    #[test]
    fn a_date_outside_the_captured_years_has_the_offset_of_the_same_date_inside() {
        let new_york = &[(1.7e12, -5.0 * 3.6e6), (1_710_054_000_000.0, -4.0 * 3.6e6), (1_730_613_600_000.0, -5.0 * 3.6e6)];
        let zone = TimeZone { transitions: new_york.to_vec(), end: 1_735_700_000_000.0 };
        for (instant, hours) in [(1_720_000_000_000.0, -4.0), (1_751_500_000_000.0, -4.0), (1_767_300_000_000.0, -5.0),
            (0.0, -5.0), (1.58e10, -4.0)] {
            assert_eq!(nearest_offset(&zone, instant), Some(hours * 3.6e6), "{instant}");
        }
        assert_eq!(nearest_offset(&TimeZone::default(), 0.0), None);
        let july = 1_751_500_000_000.0;
        assert_eq!(local_to_utc(&zone, july), Ok(july + 4.0 * HOUR));
        assert_eq!(local_to_utc(&TimeZone::default(), 0.0), Err("local-time".into()));
    }

    // A gap reads the offset before the transition and an overlap the earlier instant.
    #[test]
    fn local_times_a_transition_skips_or_repeats() {
        let spring = zone(&[(0.0, -5.0 * HOUR), (1e12, -4.0 * HOUR), (2e12, -5.0 * HOUR)]);
        let gap = 1e12 - 5.0 * HOUR + 0.5 * HOUR;
        assert_eq!(local_to_utc(&spring, gap), Ok(gap + 5.0 * HOUR));
        let overlap = 2e12 - 4.0 * HOUR - 0.5 * HOUR;
        assert_eq!(local_to_utc(&spring, overlap), Ok(overlap + 4.0 * HOUR));
        assert_eq!(local_to_utc(&spring, 1.5e12), Ok(1.5e12 + 4.0 * HOUR));
    }

    #[test]
    fn a_time_past_the_date_range_is_invalid() {
        assert_eq!(time_clip(-0.5), 0.0);
        assert!(time_clip(-0.5).is_sign_positive() && time_clip(8.64e15 + 1.0).is_nan());
    }
}
