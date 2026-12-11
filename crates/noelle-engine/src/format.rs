//! T-SQL `FORMAT(value, format [, culture])` implementation.
//!
//! Supports .NET-style standard and custom date/time and numeric format strings
//! across common SQL Server cultures (`en-US`, `pt-BR`, `de-DE`, `en-GB`,
//! `fr-FR`, `es-ES`, `it-IT`, `ja-JP`, `zh-CN`, `nl-NL`, and invariant).

use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Weekday};
use noelle_types::SqlValue;
use rust_decimal::{Decimal, RoundingStrategy};

use crate::error::EngineError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CurrencyPos {
    /// `$1,234.56` / `-$1,234.56`
    Prefix,
    /// `R$ 1.234,56` / `-R$ 1.234,56`
    PrefixSpace,
    /// `1.234,56 €` / `-1.234,56 €`
    SuffixSpace,
}

#[derive(Debug, Clone, Copy)]
struct Culture {
    decimal_sep: &'static str,
    group_sep: &'static str,
    currency_symbol: &'static str,
    currency_pos: CurrencyPos,
    currency_decimals: u32,
    short_date: &'static str,
    long_date: &'static str,
    short_time: &'static str,
    long_time: &'static str,
    am_designator: &'static str,
    pm_designator: &'static str,
    month_names: [&'static str; 12],
    month_abbr: [&'static str; 12],
    day_names: [&'static str; 7],
    day_abbr: [&'static str; 7],
}

const EN_MONTHS: [&str; 12] = [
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
const EN_MONTH_ABBR: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const EN_DAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const EN_DAY_ABBR: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

const PT_MONTHS: [&str; 12] = [
    "janeiro",
    "fevereiro",
    "março",
    "abril",
    "maio",
    "junho",
    "julho",
    "agosto",
    "setembro",
    "outubro",
    "novembro",
    "dezembro",
];
const PT_MONTH_ABBR: [&str; 12] = [
    "jan", "fev", "mar", "abr", "mai", "jun", "jul", "ago", "set", "out", "nov", "dez",
];
const PT_DAYS: [&str; 7] = [
    "domingo",
    "segunda-feira",
    "terça-feira",
    "quarta-feira",
    "quinta-feira",
    "sexta-feira",
    "sábado",
];
const PT_DAY_ABBR: [&str; 7] = ["dom", "seg", "ter", "qua", "qui", "sex", "sáb"];

const DE_MONTHS: [&str; 12] = [
    "Januar",
    "Februar",
    "März",
    "April",
    "Mai",
    "Juni",
    "Juli",
    "August",
    "September",
    "Oktober",
    "November",
    "Dezember",
];
const DE_MONTH_ABBR: [&str; 12] = [
    "Jan", "Feb", "Mär", "Apr", "Mai", "Jun", "Jul", "Aug", "Sep", "Okt", "Nov", "Dez",
];
const DE_DAYS: [&str; 7] = [
    "Sonntag",
    "Montag",
    "Dienstag",
    "Mittwoch",
    "Donnerstag",
    "Freitag",
    "Samstag",
];
const DE_DAY_ABBR: [&str; 7] = ["So", "Mo", "Di", "Mi", "Do", "Fr", "Sa"];

const FR_MONTHS: [&str; 12] = [
    "janvier",
    "février",
    "mars",
    "avril",
    "mai",
    "juin",
    "juillet",
    "août",
    "septembre",
    "octobre",
    "novembre",
    "décembre",
];
const FR_MONTH_ABBR: [&str; 12] = [
    "janv.", "févr.", "mars", "avr.", "mai", "juin", "juil.", "août", "sept.", "oct.", "nov.",
    "déc.",
];
const FR_DAYS: [&str; 7] = [
    "dimanche", "lundi", "mardi", "mercredi", "jeudi", "vendredi", "samedi",
];
const FR_DAY_ABBR: [&str; 7] = ["dim.", "lun.", "mar.", "mer.", "jeu.", "ven.", "sam."];

const ES_MONTHS: [&str; 12] = [
    "enero",
    "febrero",
    "marzo",
    "abril",
    "mayo",
    "junio",
    "julio",
    "agosto",
    "septiembre",
    "octubre",
    "noviembre",
    "diciembre",
];
const ES_MONTH_ABBR: [&str; 12] = [
    "ene", "feb", "mar", "abr", "may", "jun", "jul", "ago", "sep", "oct", "nov", "dic",
];
const ES_DAYS: [&str; 7] = [
    "domingo",
    "lunes",
    "martes",
    "miércoles",
    "jueves",
    "viernes",
    "sábado",
];
const ES_DAY_ABBR: [&str; 7] = ["dom", "lun", "mar", "mié", "jue", "vie", "sáb"];

const IT_MONTHS: [&str; 12] = [
    "gennaio",
    "febbraio",
    "marzo",
    "aprile",
    "maggio",
    "giugno",
    "luglio",
    "agosto",
    "settembre",
    "ottobre",
    "novembre",
    "dicembre",
];
const IT_MONTH_ABBR: [&str; 12] = [
    "gen", "feb", "mar", "apr", "mag", "giu", "lug", "ago", "set", "ott", "nov", "dic",
];
const IT_DAYS: [&str; 7] = [
    "domenica",
    "lunedì",
    "martedì",
    "mercoledì",
    "giovedì",
    "venerdì",
    "sabato",
];
const IT_DAY_ABBR: [&str; 7] = ["dom", "lun", "mar", "mer", "gio", "ven", "sab"];

const EN_US: Culture = Culture {
    decimal_sep: ".",
    group_sep: ",",
    currency_symbol: "$",
    currency_pos: CurrencyPos::Prefix,
    currency_decimals: 2,
    short_date: "M/d/yyyy",
    long_date: "dddd, MMMM d, yyyy",
    short_time: "h:mm tt",
    long_time: "h:mm:ss tt",
    am_designator: "AM",
    pm_designator: "PM",
    month_names: EN_MONTHS,
    month_abbr: EN_MONTH_ABBR,
    day_names: EN_DAYS,
    day_abbr: EN_DAY_ABBR,
};

const EN_GB: Culture = Culture {
    decimal_sep: ".",
    group_sep: ",",
    currency_symbol: "£",
    currency_pos: CurrencyPos::Prefix,
    currency_decimals: 2,
    short_date: "dd/MM/yyyy",
    long_date: "dddd, d MMMM yyyy",
    short_time: "HH:mm",
    long_time: "HH:mm:ss",
    am_designator: "AM",
    pm_designator: "PM",
    month_names: EN_MONTHS,
    month_abbr: EN_MONTH_ABBR,
    day_names: EN_DAYS,
    day_abbr: EN_DAY_ABBR,
};

const PT_BR: Culture = Culture {
    decimal_sep: ",",
    group_sep: ".",
    currency_symbol: "R$",
    currency_pos: CurrencyPos::PrefixSpace,
    currency_decimals: 2,
    short_date: "dd/MM/yyyy",
    long_date: "dddd, d 'de' MMMM 'de' yyyy",
    short_time: "HH:mm",
    long_time: "HH:mm:ss",
    am_designator: "AM",
    pm_designator: "PM",
    month_names: PT_MONTHS,
    month_abbr: PT_MONTH_ABBR,
    day_names: PT_DAYS,
    day_abbr: PT_DAY_ABBR,
};

const DE_DE: Culture = Culture {
    decimal_sep: ",",
    group_sep: ".",
    currency_symbol: "€",
    currency_pos: CurrencyPos::SuffixSpace,
    currency_decimals: 2,
    short_date: "dd.MM.yyyy",
    long_date: "dddd, d. MMMM yyyy",
    short_time: "HH:mm",
    long_time: "HH:mm:ss",
    am_designator: "AM",
    pm_designator: "PM",
    month_names: DE_MONTHS,
    month_abbr: DE_MONTH_ABBR,
    day_names: DE_DAYS,
    day_abbr: DE_DAY_ABBR,
};

const FR_FR: Culture = Culture {
    decimal_sep: ",",
    group_sep: "\u{00A0}",
    currency_symbol: "€",
    currency_pos: CurrencyPos::SuffixSpace,
    currency_decimals: 2,
    short_date: "dd/MM/yyyy",
    long_date: "dddd d MMMM yyyy",
    short_time: "HH:mm",
    long_time: "HH:mm:ss",
    am_designator: "AM",
    pm_designator: "PM",
    month_names: FR_MONTHS,
    month_abbr: FR_MONTH_ABBR,
    day_names: FR_DAYS,
    day_abbr: FR_DAY_ABBR,
};

const ES_ES: Culture = Culture {
    decimal_sep: ",",
    group_sep: ".",
    currency_symbol: "€",
    currency_pos: CurrencyPos::SuffixSpace,
    currency_decimals: 2,
    short_date: "dd/MM/yyyy",
    long_date: "dddd, d 'de' MMMM 'de' yyyy",
    short_time: "H:mm",
    long_time: "H:mm:ss",
    am_designator: "AM",
    pm_designator: "PM",
    month_names: ES_MONTHS,
    month_abbr: ES_MONTH_ABBR,
    day_names: ES_DAYS,
    day_abbr: ES_DAY_ABBR,
};

const IT_IT: Culture = Culture {
    decimal_sep: ",",
    group_sep: ".",
    currency_symbol: "€",
    currency_pos: CurrencyPos::SuffixSpace,
    currency_decimals: 2,
    short_date: "dd/MM/yyyy",
    long_date: "dddd d MMMM yyyy",
    short_time: "HH:mm",
    long_time: "HH:mm:ss",
    am_designator: "AM",
    pm_designator: "PM",
    month_names: IT_MONTHS,
    month_abbr: IT_MONTH_ABBR,
    day_names: IT_DAYS,
    day_abbr: IT_DAY_ABBR,
};

const JA_JP: Culture = Culture {
    decimal_sep: ".",
    group_sep: ",",
    currency_symbol: "¥",
    currency_pos: CurrencyPos::Prefix,
    currency_decimals: 0,
    short_date: "yyyy/MM/dd",
    long_date: "yyyy'年'M'月'd'日'",
    short_time: "H:mm",
    long_time: "H:mm:ss",
    am_designator: "午前",
    pm_designator: "午後",
    month_names: EN_MONTHS,
    month_abbr: EN_MONTH_ABBR,
    day_names: EN_DAYS,
    day_abbr: EN_DAY_ABBR,
};

const NL_NL: Culture = Culture {
    decimal_sep: ",",
    group_sep: ".",
    currency_symbol: "€",
    currency_pos: CurrencyPos::PrefixSpace,
    currency_decimals: 2,
    short_date: "dd-MM-yyyy",
    long_date: "dddd d MMMM yyyy",
    short_time: "HH:mm",
    long_time: "HH:mm:ss",
    am_designator: "AM",
    pm_designator: "PM",
    month_names: EN_MONTHS,
    month_abbr: EN_MONTH_ABBR,
    day_names: EN_DAYS,
    day_abbr: EN_DAY_ABBR,
};

impl Culture {
    fn resolve(name: &str) -> Option<&'static Self> {
        let normalized = name.trim().to_ascii_lowercase().replace('_', "-");
        match normalized.as_str() {
            "" | "en-us" | "en" | "invariant" => Some(&EN_US),
            "en-gb" | "en-uk" => Some(&EN_GB),
            "pt-br" | "pt" | "pt-pt" => Some(&PT_BR),
            "de-de" | "de" | "de-at" | "de-ch" => Some(&DE_DE),
            "fr-fr" | "fr" | "fr-ca" => Some(&FR_FR),
            "es-es" | "es" | "es-mx" => Some(&ES_ES),
            "it-it" | "it" => Some(&IT_IT),
            "ja-jp" | "ja" => Some(&JA_JP),
            "nl-nl" | "nl" => Some(&NL_NL),
            _ => None,
        }
    }
}

/// Evaluates T-SQL `FORMAT(value, format [, culture])`.
pub(crate) fn format_value(
    value: &SqlValue,
    format: &SqlValue,
    culture: Option<&SqlValue>,
) -> Result<SqlValue, EngineError> {
    if value.is_null() || format.is_null() {
        return Ok(SqlValue::Null);
    }
    let culture_ref = match culture {
        None => &EN_US,
        Some(val) if val.is_null() => &EN_US,
        Some(val) => {
            let name = val.to_display_string();
            Culture::resolve(&name).ok_or_else(|| {
                EngineError::new(
                    9818,
                    16,
                    1,
                    format!(
                        "The culture parameter '{name}' provided in the function call is not supported."
                    ),
                    1,
                )
            })?
        }
    };
    let pattern = format.to_display_string();

    match value {
        SqlValue::Date(date) => {
            let dt = date.and_time(NaiveTime::MIN);
            Ok(SqlValue::String(format_datetime(dt, &pattern, culture_ref)))
        }
        SqlValue::DateTime(dt) => Ok(SqlValue::String(format_datetime(
            *dt,
            &pattern,
            culture_ref,
        ))),
        SqlValue::Time(time) => Ok(SqlValue::String(format_time(*time, &pattern, culture_ref))),
        SqlValue::TinyInt(n) => format_numeric(
            NumericInput::Int {
                val: i128::from(*n),
                hex_bits: u64::from(*n),
            },
            &pattern,
            culture_ref,
        ),
        SqlValue::SmallInt(n) => format_numeric(
            NumericInput::Int {
                val: i128::from(*n),
                hex_bits: u64::from(*n as u16),
            },
            &pattern,
            culture_ref,
        ),
        SqlValue::Int(n) => format_numeric(
            NumericInput::Int {
                val: i128::from(*n),
                hex_bits: u64::from(*n as u32),
            },
            &pattern,
            culture_ref,
        ),
        SqlValue::BigInt(n) => format_numeric(
            NumericInput::Int {
                val: i128::from(*n),
                hex_bits: *n as u64,
            },
            &pattern,
            culture_ref,
        ),
        SqlValue::Bit(b) => format_numeric(
            NumericInput::Int {
                val: i128::from(u8::from(*b)),
                hex_bits: u64::from(u8::from(*b)),
            },
            &pattern,
            culture_ref,
        ),
        SqlValue::Decimal(d) => format_numeric(NumericInput::Decimal(*d), &pattern, culture_ref),
        SqlValue::Money(m) => {
            format_numeric(NumericInput::Decimal(m.to_decimal()), &pattern, culture_ref)
        }
        SqlValue::Real(f) => {
            format_numeric(NumericInput::Float(f64::from(*f)), &pattern, culture_ref)
        }
        SqlValue::Float(f) => format_numeric(NumericInput::Float(*f), &pattern, culture_ref),
        _ => Err(EngineError::new(
            8116,
            16,
            1,
            "Argument data type is invalid for argument 1 of format function.",
            1,
        )),
    }
}

fn format_time(time: NaiveTime, pattern: &str, culture: &Culture) -> String {
    let anchor = NaiveDate::from_ymd_opt(1900, 1, 1)
        .unwrap_or(NaiveDate::MIN)
        .and_time(time);
    if pattern == "c" {
        return time.format("%H:%M:%S").to_string();
    }
    format_datetime(anchor, pattern, culture)
}

fn format_datetime(dt: NaiveDateTime, pattern: &str, culture: &Culture) -> String {
    if pattern.is_empty() {
        return format_datetime_custom(
            dt,
            &format!("{} {}", culture.short_date, culture.long_time),
            culture,
        );
    }
    if pattern.len() == 1 {
        let Some(ch) = pattern.chars().next() else {
            return String::new();
        };
        return match ch {
            'd' => format_datetime_custom(dt, culture.short_date, culture),
            'D' => format_datetime_custom(dt, culture.long_date, culture),
            't' => format_datetime_custom(dt, culture.short_time, culture),
            'T' => format_datetime_custom(dt, culture.long_time, culture),
            'f' => format_datetime_custom(
                dt,
                &format!("{} {}", culture.long_date, culture.short_time),
                culture,
            ),
            'F' => format_datetime_custom(
                dt,
                &format!("{} {}", culture.long_date, culture.long_time),
                culture,
            ),
            'g' => format_datetime_custom(
                dt,
                &format!("{} {}", culture.short_date, culture.short_time),
                culture,
            ),
            'G' => format_datetime_custom(
                dt,
                &format!("{} {}", culture.short_date, culture.long_time),
                culture,
            ),
            's' => format_datetime_custom(dt, "yyyy-MM-dd'T'HH:mm:ss", culture),
            'o' | 'O' => format_datetime_custom(dt, "yyyy-MM-dd'T'HH:mm:ss.fffffff", culture),
            'u' => format_datetime_custom(dt, "yyyy-MM-dd HH:mm:ss'Z'", culture),
            'Y' | 'y' => format_datetime_custom(dt, "MMMM yyyy", culture),
            'M' | 'm' => format_datetime_custom(dt, "MMMM d", culture),
            'r' | 'R' => format_datetime_custom(dt, "ddd, dd MMM yyyy HH:mm:ss 'GMT'", &EN_US),
            _ => format_datetime_custom(dt, pattern, culture),
        };
    }
    format_datetime_custom(dt, pattern, culture)
}

fn format_datetime_custom(dt: NaiveDateTime, pattern: &str, culture: &Culture) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::with_capacity(pattern.len() + 16);
    let mut i = 0;

    let year = dt.year();
    let month = dt.month(); // 1..=12
    let day = dt.day(); // 1..=31
    let hour24 = dt.hour();
    let hour12 = match hour24 % 12 {
        0 => 12,
        h => h,
    };
    let minute = dt.minute();
    let second = dt.second();
    let nanos = dt.nanosecond();
    let weekday_index = match dt.weekday() {
        Weekday::Sun => 0,
        Weekday::Mon => 1,
        Weekday::Tue => 2,
        Weekday::Wed => 3,
        Weekday::Thu => 4,
        Weekday::Fri => 5,
        Weekday::Sat => 6,
    };

    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' {
            if i + 1 < chars.len() {
                out.push(chars[i + 1]);
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            let quote = ch;
            i += 1;
            while i < chars.len() && chars[i] != quote {
                out.push(chars[i]);
                i += 1;
            }
            if i < chars.len() {
                i += 1;
            }
            continue;
        }
        if ch == '%' {
            // `%` forces the following character to be treated as a custom specifier.
            i += 1;
            continue;
        }

        let run = count_run(&chars, i, ch);
        match ch {
            'y' => {
                match run {
                    1 => out.push_str(&format!("{}", year.rem_euclid(100))),
                    2 => out.push_str(&format!("{:02}", year.rem_euclid(100))),
                    3 => out.push_str(&format!("{year:03}")),
                    _ => out.push_str(&format!("{year:04}")),
                }
                i += run;
            }
            'M' => {
                let month_idx = usize::try_from(month.saturating_sub(1))
                    .unwrap_or(0)
                    .min(11);
                match run {
                    1 => out.push_str(&format!("{month}")),
                    2 => out.push_str(&format!("{month:02}")),
                    3 => out.push_str(culture.month_abbr[month_idx]),
                    _ => out.push_str(culture.month_names[month_idx]),
                }
                i += run;
            }
            'd' => {
                match run {
                    1 => out.push_str(&format!("{day}")),
                    2 => out.push_str(&format!("{day:02}")),
                    3 => out.push_str(culture.day_abbr[weekday_index]),
                    _ => out.push_str(culture.day_names[weekday_index]),
                }
                i += run;
            }
            'H' => {
                if run == 1 {
                    out.push_str(&format!("{hour24}"));
                } else {
                    out.push_str(&format!("{hour24:02}"));
                }
                i += run;
            }
            'h' => {
                if run == 1 {
                    out.push_str(&format!("{hour12}"));
                } else {
                    out.push_str(&format!("{hour12:02}"));
                }
                i += run;
            }
            'm' => {
                if run == 1 {
                    out.push_str(&format!("{minute}"));
                } else {
                    out.push_str(&format!("{minute:02}"));
                }
                i += run;
            }
            's' => {
                if run == 1 {
                    out.push_str(&format!("{second}"));
                } else {
                    out.push_str(&format!("{second:02}"));
                }
                i += run;
            }
            'f' => {
                let digits = run.min(7);
                let full = format!("{:07}", nanos / 100);
                out.push_str(&full[..digits]);
                i += run;
            }
            'F' => {
                let digits = run.min(7);
                let full = format!("{:07}", nanos / 100);
                let trimmed = full[..digits].trim_end_matches('0');
                out.push_str(trimmed);
                i += run;
            }
            't' => {
                let designator = if hour24 < 12 {
                    culture.am_designator
                } else {
                    culture.pm_designator
                };
                if run == 1 {
                    if let Some(first) = designator.chars().next() {
                        out.push(first);
                    }
                } else {
                    out.push_str(designator);
                }
                i += run;
            }
            _ => {
                out.push(ch);
                i += 1;
            }
        }
    }
    out
}

fn count_run(chars: &[char], start: usize, target: char) -> usize {
    let mut n = 0;
    while start + n < chars.len() && chars[start + n] == target {
        n += 1;
    }
    n
}

#[derive(Debug, Clone, Copy)]
enum NumericInput {
    Int { val: i128, hex_bits: u64 },
    Decimal(Decimal),
    Float(f64),
}

impl NumericInput {
    fn to_decimal(self) -> Option<Decimal> {
        match self {
            Self::Int { val, .. } => Some(Decimal::from(val)),
            Self::Decimal(d) => Some(d),
            Self::Float(f) => {
                if f.is_finite() {
                    Decimal::try_from(f).ok()
                } else {
                    None
                }
            }
        }
    }
}

fn parse_standard_numeric(pattern: &str) -> Option<(char, Option<u32>)> {
    let trimmed = pattern.trim();
    let mut chars = trimmed.chars();
    let spec = chars.next()?;
    if !matches!(
        spec,
        'N' | 'n'
            | 'F'
            | 'f'
            | 'C'
            | 'c'
            | 'P'
            | 'p'
            | 'D'
            | 'd'
            | 'X'
            | 'x'
            | 'G'
            | 'g'
            | 'E'
            | 'e'
    ) {
        return None;
    }
    let rest: String = chars.collect();
    if rest.is_empty() {
        return Some((spec, None));
    }
    if rest.chars().all(|c| c.is_ascii_digit()) {
        let precision = rest.parse::<u32>().ok()?;
        return Some((spec, Some(precision)));
    }
    None
}

fn format_numeric(
    input: NumericInput,
    pattern: &str,
    culture: &Culture,
) -> Result<SqlValue, EngineError> {
    if pattern.is_empty() {
        return Ok(match input.to_decimal() {
            Some(d) => SqlValue::String(format_general(d, culture)),
            None => SqlValue::String(format_non_finite(input)),
        });
    }

    if let Some((spec, prec)) = parse_standard_numeric(pattern) {
        match spec {
            'D' | 'd' => {
                let NumericInput::Int { val, .. } = input else {
                    return Ok(SqlValue::Null);
                };
                let width = usize::try_from(prec.unwrap_or(1)).unwrap_or(1);
                let negative = val < 0;
                let digits = val.unsigned_abs().to_string();
                let padded = if digits.len() < width {
                    format!("{}{digits}", "0".repeat(width - digits.len()))
                } else {
                    digits
                };
                return Ok(SqlValue::String(if negative {
                    format!("-{padded}")
                } else {
                    padded
                }));
            }
            'X' | 'x' => {
                let NumericInput::Int { hex_bits, .. } = input else {
                    return Ok(SqlValue::Null);
                };
                let width = usize::try_from(prec.unwrap_or(1)).unwrap_or(1);
                let raw = if spec == 'X' {
                    format!("{hex_bits:X}")
                } else {
                    format!("{hex_bits:x}")
                };
                let padded = if raw.len() < width {
                    format!("{}{raw}", "0".repeat(width - raw.len()))
                } else {
                    raw
                };
                return Ok(SqlValue::String(padded));
            }
            'N' | 'n' => {
                let Some(d) = input.to_decimal() else {
                    return Ok(SqlValue::String(format_non_finite(input)));
                };
                let dp = prec.unwrap_or(2).min(28);
                return Ok(SqlValue::String(format_fixed(d, dp, true, culture)));
            }
            'F' | 'f' => {
                let Some(d) = input.to_decimal() else {
                    return Ok(SqlValue::String(format_non_finite(input)));
                };
                let dp = prec.unwrap_or(2).min(28);
                return Ok(SqlValue::String(format_fixed(d, dp, false, culture)));
            }
            'C' | 'c' => {
                let Some(d) = input.to_decimal() else {
                    return Ok(SqlValue::String(format_non_finite(input)));
                };
                let dp = prec.unwrap_or(culture.currency_decimals).min(28);
                return Ok(SqlValue::String(format_currency(d, dp, culture)));
            }
            'P' | 'p' => {
                let Some(d) = input.to_decimal() else {
                    return Ok(SqlValue::String(format_non_finite(input)));
                };
                let dp = prec.unwrap_or(2).min(28);
                let Some(scaled) = d.checked_mul(Decimal::from(100)) else {
                    return Err(numeric_overflow());
                };
                let body = format_fixed(scaled, dp, true, culture);
                return Ok(SqlValue::String(format!("{body}%")));
            }
            'G' | 'g' => {
                let Some(d) = input.to_decimal() else {
                    return Ok(SqlValue::String(format_non_finite(input)));
                };
                return Ok(SqlValue::String(format_general(d, culture)));
            }
            'E' | 'e' => {
                let Some(d) = input.to_decimal() else {
                    return Ok(SqlValue::String(format_non_finite(input)));
                };
                let dp = usize::try_from(prec.unwrap_or(6).min(15)).unwrap_or(6);
                let f = d.to_string().parse::<f64>().unwrap_or(0.0);
                return Ok(SqlValue::String(format_scientific(
                    f,
                    dp,
                    spec == 'E',
                    culture,
                )));
            }
            _ => {}
        }
    }

    let Some(d) = input.to_decimal() else {
        return Ok(SqlValue::String(format_non_finite(input)));
    };
    // A custom pattern may scale with '%' or the per-mille sign. Pre-check it
    // so a value near Decimal::MAX fails with SQL Server's arithmetic overflow
    // instead of panicking the worker thread.
    let mut factor = Decimal::ONE;
    for section in split_sections(pattern) {
        for token in tokenize_numeric_section(&section) {
            match token {
                NumToken::Percent => factor = factor.saturating_mul(Decimal::from(100)),
                NumToken::PerMille => factor = factor.saturating_mul(Decimal::from(1000)),
                _ => {}
            }
        }
    }
    if d.abs().checked_mul(factor).is_none() {
        return Err(numeric_overflow());
    }
    Ok(SqlValue::String(format_custom_numeric(d, pattern, culture)))
}

/// SQL Server's 8115, raised when `FORMAT`'s percent scaling leaves the
/// decimal range instead of panicking.
fn numeric_overflow() -> EngineError {
    EngineError::new(
        8115,
        16,
        1,
        "Arithmetic overflow error converting expression to data type numeric.",
        1,
    )
}

fn format_non_finite(input: NumericInput) -> String {
    match input {
        NumericInput::Float(f) if f.is_nan() => "NaN".to_owned(),
        NumericInput::Float(f) if f == f64::NEG_INFINITY => "-Infinity".to_owned(),
        NumericInput::Float(f) if f == f64::INFINITY => "Infinity".to_owned(),
        // Finite, but outside rust_decimal's range: SQL Server still formats
        // it. Use .NET's exponent spelling (explicit sign, three digits).
        NumericInput::Float(f) => {
            let raw = format!("{f:E}");
            match raw.split_once('E') {
                Some((mantissa, exponent)) => {
                    let (sign, digits) = match exponent.strip_prefix('-') {
                        Some(digits) => ('-', digits),
                        None => ('+', exponent),
                    };
                    let digits = format!("{digits:0>3}");
                    format!("{mantissa}E{sign}{digits}")
                }
                None => raw,
            }
        }
        _ => String::new(),
    }
}

fn format_general(d: Decimal, culture: &Culture) -> String {
    let normalized = d.normalize();
    let s = normalized.to_string();
    if culture.decimal_sep == "." {
        s
    } else {
        s.replace('.', culture.decimal_sep)
    }
}

fn format_scientific(value: f64, dp: usize, upper: bool, culture: &Culture) -> String {
    let raw = if upper {
        format!("{value:.dp$E}")
    } else {
        format!("{value:.dp$e}")
    };
    // Pad exponent to 3 digits with explicit sign, matching .NET (`1.234568E+003`).
    let sep = if upper { 'E' } else { 'e' };
    let Some((mantissa, exp_str)) = raw.split_once(sep) else {
        return raw;
    };
    let (sign, exp_digits) = if let Some(stripped) = exp_str.strip_prefix('-') {
        ('-', stripped)
    } else if let Some(stripped) = exp_str.strip_prefix('+') {
        ('+', stripped)
    } else {
        ('+', exp_str)
    };
    let exp_num: u32 = exp_digits.parse().unwrap_or(0);
    let mantissa_loc = if culture.decimal_sep == "." {
        mantissa.to_owned()
    } else {
        mantissa.replace('.', culture.decimal_sep)
    };
    format!("{mantissa_loc}{sep}{sign}{exp_num:03}")
}

fn format_fixed(value: Decimal, dp: u32, group: bool, culture: &Culture) -> String {
    let rounded = value.round_dp_with_strategy(dp, RoundingStrategy::MidpointAwayFromZero);
    let negative = rounded.is_sign_negative() && !rounded.is_zero();
    let abs = rounded.abs();
    let (int_part, frac_part) = split_decimal_digits(abs, dp);
    let int_formatted = if group {
        insert_grouping(&int_part, culture.group_sep)
    } else {
        int_part
    };
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    out.push_str(&int_formatted);
    if dp > 0 {
        out.push_str(culture.decimal_sep);
        out.push_str(&frac_part);
    }
    out
}

fn format_currency(value: Decimal, dp: u32, culture: &Culture) -> String {
    let rounded = value.round_dp_with_strategy(dp, RoundingStrategy::MidpointAwayFromZero);
    let negative = rounded.is_sign_negative() && !rounded.is_zero();
    let abs = rounded.abs();
    let body = format_fixed(abs, dp, true, culture);
    let sym = culture.currency_symbol;
    let sign = if negative { "-" } else { "" };
    match culture.currency_pos {
        CurrencyPos::Prefix => format!("{sign}{sym}{body}"),
        CurrencyPos::PrefixSpace => format!("{sign}{sym} {body}"),
        CurrencyPos::SuffixSpace => format!("{sign}{body} {sym}"),
    }
}

fn split_decimal_digits(abs: Decimal, dp: u32) -> (String, String) {
    let s = abs.to_string();
    let (int_raw, frac_raw) = s.split_once('.').unwrap_or((&s, ""));
    let dp_usize = usize::try_from(dp).unwrap_or(0);
    let mut frac = frac_raw.to_owned();
    if frac.len() > dp_usize {
        frac.truncate(dp_usize);
    } else if frac.len() < dp_usize {
        frac.push_str(&"0".repeat(dp_usize - frac.len()));
    }
    (int_raw.to_owned(), frac)
}

fn insert_grouping(digits: &str, sep: &str) -> String {
    if digits.len() <= 3 || sep.is_empty() {
        return digits.to_owned();
    }
    let mut out = String::with_capacity(digits.len() + (digits.len() / 3) * sep.len());
    let len = digits.len();
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push_str(sep);
        }
        out.push(ch);
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NumToken {
    Zero,
    Digit,
    DecimalPoint,
    Comma,
    Percent,
    PerMille,
    Literal(char),
}

fn split_sections(pattern: &str) -> Vec<String> {
    let mut sections = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' && i + 1 < chars.len() {
            current.push(ch);
            current.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if ch == '\'' || ch == '"' {
            let quote = ch;
            current.push(ch);
            i += 1;
            while i < chars.len() && chars[i] != quote {
                current.push(chars[i]);
                i += 1;
            }
            if i < chars.len() {
                current.push(chars[i]);
                i += 1;
            }
            continue;
        }
        if ch == ';' {
            sections.push(std::mem::take(&mut current));
            i += 1;
            continue;
        }
        current.push(ch);
        i += 1;
    }
    sections.push(current);
    sections
}

fn tokenize_numeric_section(section: &str) -> Vec<NumToken> {
    let mut tokens = Vec::new();
    let chars: Vec<char> = section.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' {
            if i + 1 < chars.len() {
                tokens.push(NumToken::Literal(chars[i + 1]));
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            let quote = ch;
            i += 1;
            while i < chars.len() && chars[i] != quote {
                tokens.push(NumToken::Literal(chars[i]));
                i += 1;
            }
            if i < chars.len() {
                i += 1;
            }
            continue;
        }
        match ch {
            '0' => tokens.push(NumToken::Zero),
            '#' => tokens.push(NumToken::Digit),
            '.' => tokens.push(NumToken::DecimalPoint),
            ',' => tokens.push(NumToken::Comma),
            '%' => tokens.push(NumToken::Percent),
            '‰' => tokens.push(NumToken::PerMille),
            other => tokens.push(NumToken::Literal(other)),
        }
        i += 1;
    }
    tokens
}

fn format_custom_numeric(value: Decimal, pattern: &str, culture: &Culture) -> String {
    let sections = split_sections(pattern);
    let (section, emit_sign) = if value.is_zero() {
        if sections.len() >= 3 && !sections[2].is_empty() {
            (sections[2].as_str(), false)
        } else {
            (sections[0].as_str(), false)
        }
    } else if value.is_sign_negative() {
        if sections.len() >= 2 && !sections[1].is_empty() {
            (sections[1].as_str(), false)
        } else {
            (sections[0].as_str(), true)
        }
    } else {
        (sections[0].as_str(), false)
    };

    let tokens = tokenize_numeric_section(section);
    let mut scaled = value.abs();
    for tok in &tokens {
        match tok {
            NumToken::Percent => scaled *= Decimal::from(100),
            NumToken::PerMille => scaled *= Decimal::from(1000),
            _ => {}
        }
    }

    let dot_pos = tokens.iter().position(|t| *t == NumToken::DecimalPoint);
    let int_tokens = dot_pos.map_or(tokens.as_slice(), |pos| &tokens[..pos]);
    let frac_tokens = dot_pos.map_or(&[][..], |pos| &tokens[pos + 1..]);

    // Analyze integer commas: trailing commas after the last digit placeholder
    // divide by 1000 each; commas between digit placeholders enable grouping.
    let last_int_digit = int_tokens
        .iter()
        .rposition(|t| matches!(t, NumToken::Zero | NumToken::Digit));
    let mut scale_commas = 0_u32;
    let mut use_grouping = false;
    if let Some(last_pos) = last_int_digit {
        for tok in &int_tokens[last_pos + 1..] {
            if *tok == NumToken::Comma {
                scale_commas += 1;
            }
        }
        let first_int_digit = int_tokens
            .iter()
            .position(|t| matches!(t, NumToken::Zero | NumToken::Digit))
            .unwrap_or(last_pos);
        for tok in &int_tokens[first_int_digit..last_pos] {
            if *tok == NumToken::Comma {
                use_grouping = true;
            }
        }
    }
    for _ in 0..scale_commas {
        scaled /= Decimal::from(1000);
    }

    let frac_slots = frac_tokens
        .iter()
        .filter(|t| matches!(t, NumToken::Zero | NumToken::Digit))
        .count();
    let dp = u32::try_from(frac_slots).unwrap_or(0).min(28);
    let rounded = scaled.round_dp_with_strategy(dp, RoundingStrategy::MidpointAwayFromZero);
    let (int_digits_raw, frac_digits_raw) = split_decimal_digits(rounded, dp);

    // Build integer part.
    let int_placeholders: Vec<NumToken> = int_tokens
        .iter()
        .copied()
        .filter(|t| matches!(t, NumToken::Zero | NumToken::Digit))
        .collect();
    let int_has_zero = int_placeholders.contains(&NumToken::Zero);
    let int_digits_to_place: Vec<char> = if int_digits_raw == "0" && !int_has_zero {
        Vec::new()
    } else {
        int_digits_raw.chars().collect()
    };

    // Determine the final integer digit string (with required leading zeros).
    let required_zeros = int_placeholders
        .iter()
        .position(|t| *t == NumToken::Zero)
        .map_or(0, |first_zero| int_placeholders.len() - first_zero);
    let mut padded_int = String::new();
    if int_digits_to_place.len() < required_zeros {
        padded_int.push_str(&"0".repeat(required_zeros - int_digits_to_place.len()));
    }
    for ch in int_digits_to_place {
        padded_int.push(ch);
    }
    let formatted_int = if use_grouping {
        insert_grouping(&padded_int, culture.group_sep)
    } else {
        padded_int
    };

    // Emit integer tokens: literals before first placeholder, then formatted_int,
    // then literals after last placeholder.
    let mut out = String::new();
    if emit_sign && !rounded.is_zero() {
        out.push('-');
    }
    let mut emitted_int = false;
    for tok in int_tokens {
        match tok {
            NumToken::Zero | NumToken::Digit => {
                if !emitted_int {
                    out.push_str(&formatted_int);
                    emitted_int = true;
                }
            }
            NumToken::Comma | NumToken::DecimalPoint => {}
            NumToken::Percent => out.push('%'),
            NumToken::PerMille => out.push('‰'),
            NumToken::Literal(c) => out.push(*c),
        }
    }

    // Build fractional part.
    if dot_pos.is_some() {
        let frac_chars: Vec<char> = frac_digits_raw.chars().collect();
        // Find last significant fractional digit (either non-zero or required by `0`).
        let mut last_needed = 0_usize;
        let mut slot = 0_usize;
        for tok in frac_tokens {
            if matches!(tok, NumToken::Zero | NumToken::Digit) {
                let digit = frac_chars.get(slot).copied().unwrap_or('0');
                if *tok == NumToken::Zero || digit != '0' {
                    last_needed = slot + 1;
                }
                slot += 1;
            }
        }
        let mut frac_out = String::new();
        let mut slot = 0_usize;
        for tok in frac_tokens {
            match tok {
                NumToken::Zero | NumToken::Digit => {
                    if slot < last_needed {
                        frac_out.push(frac_chars.get(slot).copied().unwrap_or('0'));
                    }
                    slot += 1;
                }
                NumToken::DecimalPoint | NumToken::Comma => {}
                NumToken::Percent => frac_out.push('%'),
                NumToken::PerMille => frac_out.push('‰'),
                NumToken::Literal(c) => frac_out.push(*c),
            }
        }
        if last_needed > 0 {
            out.push_str(culture.decimal_sep);
        }
        out.push_str(&frac_out);
    }

    out
}
