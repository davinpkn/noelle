//! SQL Server date-part arithmetic.
//!
//! `DATEADD`, `DATEDIFF` and `DATEPART` take a date part as a bare word
//! (`day`, `dd`), which is not an expression; the evaluators read that
//! argument as a name and call into this module. The rules follow SQL Server:
//! months clamp (31 January + 1 month is 28/29 February), a difference counts
//! the boundaries crossed rather than whole units, and weeks start on Sunday
//! because the session's `DATEFIRST` is 7.

use chrono::{Datelike, Duration, Months, NaiveDate, NaiveDateTime, Timelike};
use noelle_types::SqlValue;

/// One SQL Server date part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatePart {
    Year,
    Quarter,
    Month,
    DayOfYear,
    Day,
    Week,
    Weekday,
    Hour,
    Minute,
    Second,
    Millisecond,
}

impl DatePart {
    /// Resolves the spellings SQL Server accepts, including its abbreviations.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name.trim().to_ascii_lowercase().as_str() {
            "year" | "yy" | "yyyy" => Self::Year,
            "quarter" | "qq" | "q" => Self::Quarter,
            "month" | "mm" | "m" => Self::Month,
            "dayofyear" | "dy" | "y" => Self::DayOfYear,
            "day" | "dd" | "d" => Self::Day,
            "week" | "wk" | "ww" => Self::Week,
            "weekday" | "dw" | "w" => Self::Weekday,
            "hour" | "hh" => Self::Hour,
            "minute" | "mi" | "n" => Self::Minute,
            "second" | "ss" | "s" => Self::Second,
            "millisecond" | "ms" => Self::Millisecond,
            _ => return None,
        })
    }

    /// The part `DATEDIFF` treats identically: `weekday` is a day count.
    fn as_day(self) -> Self {
        match self {
            Self::Weekday => Self::Day,
            other => other,
        }
    }
}

/// Converts a value to a timestamp. `date` values start at midnight; strings
/// are read in the ISO shapes the corpus stores.
#[must_use]
pub fn timestamp(value: &SqlValue) -> Option<NaiveDateTime> {
    match value {
        SqlValue::DateTime(value) => Some(*value),
        SqlValue::Date(value) => value.and_hms_opt(0, 0, 0),
        // A `time` has no date; SQL Server anchors it at 1900-01-01 for
        // arithmetic, which is what `DATEDIFF` between two times assumes.
        SqlValue::Time(value) => NaiveDate::from_ymd_opt(1900, 1, 1)?.and_time(*value).into(),
        SqlValue::String(text) if parse_time(text).is_some() => {
            NaiveDate::from_ymd_opt(1900, 1, 1)?
                .and_time(parse_time(text)?)
                .into()
        }
        SqlValue::String(text) | SqlValue::Xml(text) => parse_timestamp(text),
        // An integer counts days from 1900-01-01, which is what
        // `DATEADD(day, DATEDIFF(day, 0, @dt), 0)` relies on.
        SqlValue::TinyInt(days) => days_after_epoch(i64::from(*days)),
        SqlValue::SmallInt(days) => days_after_epoch(i64::from(*days)),
        SqlValue::Int(days) => days_after_epoch(i64::from(*days)),
        SqlValue::BigInt(days) => days_after_epoch(*days),
        _ => None,
    }
}

/// The timestamp `days` days after 1900-01-01.
#[must_use]
pub fn days_after_epoch(days: i64) -> Option<NaiveDateTime> {
    let base = NaiveDate::from_ymd_opt(1900, 1, 1)?;
    let magnitude = days.unsigned_abs();
    let date = if days >= 0 {
        base.checked_add_days(chrono::Days::new(magnitude))?
    } else {
        base.checked_sub_days(chrono::Days::new(magnitude))?
    };
    date.and_hms_opt(0, 0, 0)
}

/// Reads the date shapes SQL Server accepts without a style argument.
#[must_use]
pub fn parse_date(text: &str) -> Option<NaiveDate> {
    parse_date_only(text)
        // `CAST('2024-05-06T03:00:00Z' AS DATE)`: a full timestamp keeps its
        // date.
        .or_else(|| parse_iso_timestamp(text).map(|value| value.date()))
}

fn parse_date_only(text: &str) -> Option<NaiveDate> {
    for format in [
        "%Y-%m-%d", "%Y/%m/%d", "%Y.%m.%d", "%d/%m/%Y", "%m/%d/%Y", "%Y%m%d", "%y%m%d",
    ] {
        if let Ok(date) = NaiveDate::parse_from_str(text.trim(), format) {
            return Some(date);
        }
    }
    None
}

/// Reads a `time` literal.
#[must_use]
pub fn parse_time(text: &str) -> Option<chrono::NaiveTime> {
    for format in ["%H:%M:%S%.f", "%H:%M"] {
        if let Ok(time) = chrono::NaiveTime::parse_from_str(text.trim(), format) {
            return Some(time);
        }
    }
    None
}

/// Reads a timestamp: the separated ISO forms, the day-first form, and the
/// unseparated `yyyymmdd hh:mm:ss` that seed scripts use for sentinel dates.
#[must_use]
pub fn parse_timestamp(text: &str) -> Option<NaiveDateTime> {
    parse_iso_timestamp(text)
        .or_else(|| parse_date_only(text).and_then(|date| date.and_hms_opt(0, 0, 0)))
        // A time-only literal converts to 1900-01-01 plus that time.
        .or_else(|| {
            parse_time(text).map(|time| {
                NaiveDate::from_ymd_opt(1900, 1, 1)
                    .expect("1900-01-01 is a valid date")
                    .and_time(time)
            })
        })
}

/// The timestamp spellings, without the date-only fallback.
fn parse_iso_timestamp(text: &str) -> Option<NaiveDateTime> {
    let text = text.trim();
    // SQL Server takes a trailing `Z` but rejects an explicit offset:
    // `CAST('…Z' AS datetime)` is the plain timestamp, while `+03:00` is a 245.
    let text = text.strip_suffix(['Z', 'z']).unwrap_or(text);
    for format in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y/%m/%d %H:%M:%S%.f",
        "%Y.%m.%d %H:%M:%S%.f",
        "%d/%m/%Y %H:%M:%S%.f",
        "%Y-%m-%d %H:%M",
        "%Y-%m-%dT%H:%M",
        "%Y%m%d %H:%M:%S%.f",
        "%Y%m%d %H:%M",
        "%y%m%d %H:%M:%S%.f",
        "%y%m%d %H:%M",
    ] {
        if let Ok(value) = NaiveDateTime::parse_from_str(text, format) {
            return Some(value);
        }
    }
    None
}

/// Rounds the fractional second to milliseconds, which is how SQL Server
/// renders a `datetime`; the 1/300 grid is not a whole number of milliseconds.
fn round_to_millis(value: NaiveDateTime) -> NaiveDateTime {
    let rounded = value + Duration::microseconds(500);
    rounded
        .with_nanosecond(rounded.nanosecond() / 1_000_000 * 1_000_000)
        .unwrap_or(rounded)
}

/// Rounds a timestamp to `datetime`'s 1/300-second grid. SQL Server's
/// conversion rounds, so `23:59:59.999` becomes the next midnight.
#[must_use]
pub fn round_datetime(value: NaiveDateTime) -> NaiveDateTime {
    let seconds = value.and_utc().timestamp();
    let nanos = i64::from(value.and_utc().timestamp_subsec_nanos());
    // 300 ticks per second, rounding the fractional tick.
    let ticks = i128::from(seconds) * 300 + (i128::from(nanos) * 300 + 500_000_000) / 1_000_000_000;
    let whole = ticks.div_euclid(300);
    // A tick is kept as the millisecond it renders as (.123 for the 37th
    // tick), the same value the TDS decoder produces for a `datetime`, so a
    // stored value and a parameter compare equal. Distinct ticks stay
    // distinct and ordered.
    let millis = (ticks.rem_euclid(300) * 1000 + 150) / 300;
    let subsecond = (millis * 1_000_000) as u32;
    let Ok(whole) = i64::try_from(whole) else {
        return value;
    };
    chrono::DateTime::from_timestamp(whole, subsecond)
        .map_or(value, |datetime| datetime.naive_utc())
}

/// Rounds a timestamp to `smalldatetime`'s minute grid, as SQL Server's
/// conversion does (30 seconds and above move to the next minute).
#[must_use]
pub fn round_smalldatetime(value: NaiveDateTime) -> NaiveDateTime {
    let total_nanos = i128::from(value.and_utc().timestamp()) * 1_000_000_000
        + i128::from(value.and_utc().timestamp_subsec_nanos());
    let minute_nanos = 60_000_000_000_i128;
    let minutes = (total_nanos + minute_nanos / 2).div_euclid(minute_nanos);
    let Ok(seconds) = i64::try_from(minutes * 60) else {
        return value;
    };
    chrono::DateTime::from_timestamp(seconds, 0).map_or(value, |datetime| datetime.naive_utc())
}

/// True when `value` is inside the range a legacy date/time type stores.
/// `datetime` starts in 1753 and `smalldatetime` covers 1900 through mid-2079.
#[must_use]
pub fn in_storage_range(value: NaiveDateTime, data_type: noelle_types::SqlType) -> bool {
    let date = value.date();
    match data_type {
        noelle_types::SqlType::DateTime => {
            date >= NaiveDate::from_ymd_opt(1753, 1, 1).expect("1753-01-01 is a valid date")
        }
        noelle_types::SqlType::SmallDateTime => {
            date >= NaiveDate::from_ymd_opt(1900, 1, 1).expect("1900-01-01 is a valid date")
                && date <= NaiveDate::from_ymd_opt(2079, 6, 6).expect("2079-06-06 is a valid date")
        }
        _ => true,
    }
}

/// `EOMONTH(date [, months])`: the last day of the shifted month.
#[must_use]
pub fn eomonth(value: NaiveDateTime, months: i64) -> Option<NaiveDate> {
    let date = value.date();
    let first = if months >= 0 {
        date.checked_add_months(Months::new(u32::try_from(months).ok()?))?
    } else {
        date.checked_sub_months(Months::new(u32::try_from(-months).ok()?))?
    };
    let first = NaiveDate::from_ymd_opt(first.year(), first.month(), 1)?;
    first.checked_add_months(Months::new(1))?.pred_opt()
}

/// `DATEADD(part, amount, value)`.
#[must_use]
pub fn dateadd(part: DatePart, amount: i64, value: NaiveDateTime) -> Option<NaiveDateTime> {
    match part {
        DatePart::Year => shift_months(value, amount.checked_mul(12)?),
        DatePart::Quarter => shift_months(value, amount.checked_mul(3)?),
        DatePart::Month => shift_months(value, amount),
        DatePart::DayOfYear | DatePart::Day | DatePart::Weekday => {
            value.checked_add_signed(Duration::try_days(amount)?)
        }
        DatePart::Week => value.checked_add_signed(Duration::try_weeks(amount)?),
        DatePart::Hour => value.checked_add_signed(Duration::try_hours(amount)?),
        DatePart::Minute => value.checked_add_signed(Duration::try_minutes(amount)?),
        DatePart::Second => value.checked_add_signed(Duration::try_seconds(amount)?),
        DatePart::Millisecond => value.checked_add_signed(Duration::try_milliseconds(amount)?),
    }
}

fn shift_months(value: NaiveDateTime, amount: i64) -> Option<NaiveDateTime> {
    let months = u32::try_from(amount.unsigned_abs()).ok()?;
    let shifted = if amount >= 0 {
        value.checked_add_months(Months::new(months))?
    } else {
        value.checked_sub_months(Months::new(months))?
    };
    Some(shifted)
}

/// Milliseconds since midnight, the unit `DATEDIFF` truncates in.
fn millis_of_day(value: NaiveDateTime) -> i64 {
    i64::from(value.num_seconds_from_midnight()) * 1_000 + i64::from(value.nanosecond() / 1_000_000)
}

fn absolute_millis(value: NaiveDateTime) -> Option<i64> {
    let days = value.date().num_days_from_ce();
    Some(i64::from(days) * 86_400_000 + millis_of_day(value))
}

/// The Sunday-based week index, so a difference counts week boundaries.
fn week_index(value: NaiveDate) -> i64 {
    // 1970-01-04 was a Sunday, so the index matches SQL Server's weeks.
    let origin = NaiveDate::from_ymd_opt(1970, 1, 4).expect("a valid date");
    (value - origin).num_days().div_euclid(7)
}

/// `DATEDIFF(part, start, end)`: the part boundaries between the two values.
#[must_use]
pub fn datediff(part: DatePart, start: NaiveDateTime, end: NaiveDateTime) -> Option<i64> {
    let part = part.as_day();
    let months =
        |value: NaiveDateTime| -> i64 { i64::from(value.year()) * 12 + i64::from(value.month0()) };
    Some(match part {
        DatePart::Year => i64::from(end.year()) - i64::from(start.year()),
        DatePart::Quarter => (months(end) / 3) - (months(start) / 3),
        DatePart::Month => months(end) - months(start),
        DatePart::Day | DatePart::DayOfYear => (end.date() - start.date()).num_days(),
        DatePart::Week => week_index(end.date()) - week_index(start.date()),
        DatePart::Weekday => unreachable!("mapped to Day"),
        DatePart::Hour => absolute_millis(end)? / 3_600_000 - absolute_millis(start)? / 3_600_000,
        DatePart::Minute => absolute_millis(end)? / 60_000 - absolute_millis(start)? / 60_000,
        DatePart::Second => absolute_millis(end)? / 1_000 - absolute_millis(start)? / 1_000,
        DatePart::Millisecond => absolute_millis(end)? - absolute_millis(start)?,
    })
}

/// `DATEPART(part, value)`.
#[must_use]
pub fn datepart(part: DatePart, value: NaiveDateTime) -> Option<i64> {
    Some(match part {
        DatePart::Year => i64::from(value.year()),
        DatePart::Quarter => i64::from(value.month0() / 3) + 1,
        DatePart::Month => i64::from(value.month()),
        DatePart::DayOfYear => i64::from(value.ordinal()),
        DatePart::Day => i64::from(value.day()),
        DatePart::Weekday => i64::from(value.weekday().num_days_from_sunday()) + 1,
        DatePart::Week => week_of_year(value.date())?,
        DatePart::Hour => i64::from(value.hour()),
        DatePart::Minute => i64::from(value.minute()),
        DatePart::Second => i64::from(value.second()),
        DatePart::Millisecond => i64::from(value.nanosecond() / 1_000_000),
    })
}

/// SQL Server's week number: week 1 runs from 1 January to the first Saturday.
fn week_of_year(value: NaiveDate) -> Option<i64> {
    let first = NaiveDate::from_ymd_opt(value.year(), 1, 1)?;
    let offset = i64::from(first.weekday().num_days_from_sunday());
    Some((i64::from(value.ordinal0()) + offset) / 7 + 1)
}

/// `DATENAME(part, value)`: names for months and weekdays, numbers otherwise.
#[must_use]
pub fn datename(part: DatePart, value: NaiveDateTime) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    const WEEKDAYS: [&str; 7] = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];
    let name = match part {
        DatePart::Month => MONTHS
            .get(usize::try_from(value.month0()).ok()?)
            .copied()
            .unwrap_or_default()
            .to_owned(),
        DatePart::Weekday => WEEKDAYS
            .get(usize::try_from(value.weekday().num_days_from_sunday()).ok()?)
            .copied()
            .unwrap_or_default()
            .to_owned(),
        other => datepart(other, value)?.to_string(),
    };
    Some(name)
}

/// `CONVERT(varchar, <value>, <style>)`: the rendering SQL Server uses for a
/// style number. Unknown styles fall back to the default rendering.
#[must_use]
pub fn format_with_style(value: &SqlValue, style: i32) -> Option<String> {
    let timestamp = round_to_millis(round_datetime(timestamp(value)?));
    let text = match style {
        // Time only.
        8 | 108 => timestamp.format("%H:%M:%S").to_string(),
        // Time with milliseconds.
        14 | 114 => timestamp.format("%H:%M:%S%.3f").to_string(),
        // Date only.
        12 => timestamp.format("%y%m%d").to_string(),
        23 => timestamp.format("%Y-%m-%d").to_string(),
        112 => timestamp.format("%Y%m%d").to_string(),
        103 => timestamp.format("%d/%m/%Y").to_string(),
        101 => timestamp.format("%m/%d/%Y").to_string(),
        // Date and time.
        20 | 120 => timestamp.format("%Y-%m-%d %H:%M:%S").to_string(),
        21 | 121 | 25 | 125 => timestamp.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
        // ISO 8601 drops a zero fraction but keeps a non-zero one.
        126 if timestamp.nanosecond() == 0 => timestamp.format("%Y-%m-%dT%H:%M:%S").to_string(),
        126 => timestamp.format("%Y-%m-%dT%H:%M:%S%.3f").to_string(),
        1 => timestamp.format("%m/%d/%y").to_string(),
        2 => timestamp.format("%y.%m.%d").to_string(),
        3 => timestamp.format("%d/%m/%y").to_string(),
        4 => timestamp.format("%d.%m.%y").to_string(),
        5 => timestamp.format("%d-%m-%y").to_string(),
        10 | 110 => timestamp.format("%m-%d-%Y").to_string(),
        11 => timestamp.format("%y/%m/%d").to_string(),
        111 => timestamp.format("%Y/%m/%d").to_string(),
        102 => timestamp.format("%Y.%m.%d").to_string(),
        105 => timestamp.format("%d-%m-%Y").to_string(),
        107 => timestamp.format("%b %d, %Y").to_string(),
        116 => timestamp.format("%H:%M:%S").to_string(),
        _ => value.to_display_string(),
    };
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::{DatePart, dateadd, datediff, datename, datepart, parse_timestamp};
    use chrono::{NaiveDate, NaiveDateTime};

    fn at(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(year, month, day)
            .and_then(|date| date.and_hms_opt(hour, minute, 0))
            .expect("a valid timestamp")
    }

    #[test]
    fn format_with_style_supports_yymmdd_style_12() {
        let dt = noelle_types::SqlValue::DateTime(at(2025, 11, 15, 0, 0));
        assert_eq!(super::format_with_style(&dt, 12).as_deref(), Some("251115"));
        assert_eq!(
            super::format_with_style(&dt, 112).as_deref(),
            Some("20251115")
        );
    }

    #[test]
    fn month_arithmetic_clamps_the_day() {
        let january = at(2024, 1, 31, 0, 0);
        assert_eq!(
            dateadd(DatePart::Month, 1, january),
            Some(at(2024, 2, 29, 0, 0))
        );
        assert_eq!(
            dateadd(DatePart::Year, 1, at(2023, 2, 28, 0, 0)),
            Some(at(2024, 2, 28, 0, 0))
        );
    }

    #[test]
    fn differences_count_boundaries() {
        assert_eq!(
            datediff(DatePart::Month, at(2024, 1, 31, 0, 0), at(2024, 2, 1, 0, 0)),
            Some(1)
        );
        assert_eq!(
            datediff(DatePart::Day, at(2024, 3, 1, 23, 59), at(2024, 3, 2, 0, 1)),
            Some(1)
        );
        assert_eq!(
            datediff(
                DatePart::Hour,
                at(2024, 3, 1, 10, 59),
                at(2024, 3, 1, 11, 0)
            ),
            Some(1)
        );
        assert_eq!(
            datediff(DatePart::Year, at(2023, 12, 31, 0, 0), at(2024, 1, 1, 0, 0)),
            Some(1)
        );
    }

    #[test]
    fn parts_and_names_match_sql_server() {
        let value = at(2024, 5, 6, 13, 30);
        assert_eq!(datepart(DatePart::Weekday, value), Some(2)); // Monday
        assert_eq!(datepart(DatePart::Quarter, value), Some(2));
        assert_eq!(datepart(DatePart::DayOfYear, value), Some(127));
        assert_eq!(
            datename(DatePart::Weekday, value),
            Some("Monday".to_owned())
        );
        assert_eq!(datename(DatePart::Month, value), Some("May".to_owned()));
        assert_eq!(datename(DatePart::Year, value), Some("2024".to_owned()));
    }

    #[test]
    fn week_one_starts_on_january_first() {
        // 2024-01-01 was a Monday, so week 1 runs to Saturday the 6th.
        assert_eq!(
            datepart(
                DatePart::Week,
                NaiveDate::from_ymd_opt(2024, 1, 6)
                    .and_then(|date| date.and_hms_opt(0, 0, 0))
                    .expect("a valid timestamp")
            ),
            Some(1)
        );
        assert_eq!(
            datepart(
                DatePart::Week,
                NaiveDate::from_ymd_opt(2024, 1, 7)
                    .and_then(|date| date.and_hms_opt(0, 0, 0))
                    .expect("a valid timestamp")
            ),
            Some(2)
        );
    }

    #[test]
    fn strings_parse_in_the_stored_shapes() {
        assert_eq!(parse_timestamp("2024-05-06"), Some(at(2024, 5, 6, 0, 0)));
        assert_eq!(
            parse_timestamp("2024-05-06 13:30:00"),
            Some(at(2024, 5, 6, 13, 30))
        );
        assert_eq!(
            parse_timestamp("2024-05-06T13:30:00"),
            Some(at(2024, 5, 6, 13, 30))
        );
        assert_eq!(parse_timestamp("not a date"), None);
    }
}
