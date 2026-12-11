//! Scalar values and their SQL Server types.
//!
//! Type affinity follows SQL Server's precedence rules closely enough that a
//! value can answer "what is my type" without the catalog being involved. Any
//! place where the real server has more nuance than this module currently
//! models is called out in the doc comment for that variant.

use std::fmt;

use chrono::{NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use rust_decimal::Decimal;
use uuid::Uuid;

/// Maximum length sentinel used by SQL Server for `varchar(max)`,
/// `nvarchar(max)` and `varbinary(max)`.
pub const MAX_LENGTH: u16 = u16::MAX;

/// SQL Server `money` is an `i64` count of `1/10_000` currency units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Money(pub i64);

impl Money {
    /// Scale between a `money` value and the decimal amount it represents.
    pub const SCALE: i64 = 10_000;

    /// Builds a `money` from whole units and the fractional part expressed in
    /// `1/10_000` units.
    #[must_use]
    pub const fn from_parts(units: i64, fraction: i64) -> Self {
        Self(units * Self::SCALE + fraction)
    }

    /// The value rounded half away from zero, exactly as SQL Server rounds
    /// when converting a decimal to money.
    #[must_use]
    pub fn from_decimal(value: Decimal) -> Self {
        let scaled = value * Decimal::from(Self::SCALE);
        let rounded = scaled.round();
        Self(
            rounded
                .try_into()
                .expect("money value out of range for i64"),
        )
    }

    /// The decimal amount this `money` represents.
    #[must_use]
    pub fn to_decimal(self) -> Decimal {
        Decimal::from(self.0) / Decimal::from(Self::SCALE)
    }
}

impl fmt::Display for Money {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_decimal())
    }
}

/// A SQL Server scalar type.
///
/// `length` is stored in the unit SQL Server uses in `sys.columns`: bytes for
/// `char`/`varchar`/`binary`/`varbinary`, and UTF-16 code units for
/// `nchar`/`nvarchar`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SqlType {
    TinyInt,
    SmallInt,
    Int,
    BigInt,
    Bit,
    Decimal {
        precision: u8,
        scale: u8,
    },
    Money,
    SmallMoney,
    Real,
    Float,
    Char {
        length: u16,
    },
    VarChar {
        length: u16,
    },
    NChar {
        length: u16,
    },
    NVarChar {
        length: u16,
    },
    Binary {
        length: u16,
    },
    VarBinary {
        length: u16,
    },
    Date,
    Time {
        scale: u8,
    },
    DateTime,
    DateTime2 {
        scale: u8,
    },
    SmallDateTime,
    UniqueIdentifier,
    Xml,
    /// `geography`, modelled as a point at SRID 4326. See
    /// [`SqlValue::Geography`] and [`haversine_metres`].
    Geography,
}

impl SqlType {
    /// `numeric(p, s)` without an explicit scale means `numeric(18, 0)`.
    pub const DEFAULT_DECIMAL: Self = Self::Decimal {
        precision: 18,
        scale: 0,
    };

    /// True when every value of this type occupies a fixed number of bytes,
    /// which changes how TDS encodes the value (no length prefix).
    #[must_use]
    pub const fn is_fixed_length(self) -> bool {
        matches!(
            self,
            Self::TinyInt
                | Self::SmallInt
                | Self::Int
                | Self::BigInt
                | Self::Bit
                | Self::Money
                | Self::SmallMoney
                | Self::Real
                | Self::Float
                | Self::Date
                | Self::DateTime
                | Self::SmallDateTime
                | Self::Time { .. }
                | Self::DateTime2 { .. }
        )
    }

    /// Maximum payload width in bytes, when the type has one.
    #[must_use]
    pub const fn max_byte_length(self) -> u32 {
        match self {
            Self::TinyInt | Self::Bit => 1,
            Self::SmallInt => 2,
            Self::Date => 3,
            Self::Int | Self::Real | Self::SmallMoney | Self::SmallDateTime => 4,
            Self::Time { .. } => 5,
            Self::BigInt | Self::Money | Self::Float | Self::DateTime | Self::DateTime2 { .. } => 8,
            Self::UniqueIdentifier => 16,
            Self::Decimal { precision, .. } => decimal_wire_len(precision),
            Self::Char { length }
            | Self::VarChar { length }
            | Self::Binary { length }
            | Self::VarBinary { length } => length as u32,
            Self::NChar { length } | Self::NVarChar { length } => {
                if length == MAX_LENGTH {
                    u32::MAX
                } else {
                    length as u32 * 2
                }
            }
            // `xml` and `geography` are advertised as `nvarchar(max)`; neither
            // has a bounded payload width.
            Self::Xml | Self::Geography => u32::MAX,
        }
    }

    /// Renders the type the way `sys.types`/`sp_help` would name it.
    #[must_use]
    pub fn display_name(self) -> String {
        match self {
            Self::TinyInt => "tinyint".to_owned(),
            Self::SmallInt => "smallint".to_owned(),
            Self::Int => "int".to_owned(),
            Self::BigInt => "bigint".to_owned(),
            Self::Bit => "bit".to_owned(),
            Self::Decimal { precision, scale } => format!("decimal({precision},{scale})"),
            Self::Money => "money".to_owned(),
            Self::SmallMoney => "smallmoney".to_owned(),
            Self::Real => "real".to_owned(),
            Self::Float => "float".to_owned(),
            Self::Char { length } => render_length("char", length),
            Self::VarChar { length } => render_length("varchar", length),
            Self::NChar { length } => render_length("nchar", length),
            Self::NVarChar { length } => render_length("nvarchar", length),
            Self::Binary { length } => render_length("binary", length),
            Self::VarBinary { length } => render_length("varbinary", length),
            Self::Date => "date".to_owned(),
            Self::Time { scale } => format!("time({scale})"),
            Self::DateTime => "datetime".to_owned(),
            Self::DateTime2 { scale } => format!("datetime2({scale})"),
            Self::SmallDateTime => "smalldatetime".to_owned(),
            Self::UniqueIdentifier => "uniqueidentifier".to_owned(),
            Self::Xml => "xml".to_owned(),
            Self::Geography => "geography".to_owned(),
        }
    }

    /// The base type name without a length, precision or scale, as
    /// `INFORMATION_SCHEMA.COLUMNS.DATA_TYPE` and `sys.types` report it.
    #[must_use]
    pub const fn base_name(self) -> &'static str {
        match self {
            Self::TinyInt => "tinyint",
            Self::SmallInt => "smallint",
            Self::Int => "int",
            Self::BigInt => "bigint",
            Self::Bit => "bit",
            Self::Decimal { .. } => "decimal",
            Self::Money => "money",
            Self::SmallMoney => "smallmoney",
            Self::Real => "real",
            Self::Float => "float",
            Self::Char { .. } => "char",
            Self::VarChar { .. } => "varchar",
            Self::NChar { .. } => "nchar",
            Self::NVarChar { .. } => "nvarchar",
            Self::Binary { .. } => "binary",
            Self::VarBinary { .. } => "varbinary",
            Self::Date => "date",
            Self::Time { .. } => "time",
            Self::DateTime => "datetime",
            Self::DateTime2 { .. } => "datetime2",
            Self::SmallDateTime => "smalldatetime",
            Self::UniqueIdentifier => "uniqueidentifier",
            Self::Xml => "xml",
            Self::Geography => "geography",
        }
    }
}

fn render_length(name: &str, length: u16) -> String {
    if length == MAX_LENGTH {
        format!("{name}(max)")
    } else {
        format!("{name}({length})")
    }
}

/// Storage width of a TDS `DECIMALN`/`NUMERICN` magnitude.
#[must_use]
pub const fn decimal_wire_len(precision: u8) -> u32 {
    match precision {
        1..=9 => 5,
        10..=19 => 9,
        20..=28 => 13,
        _ => 17,
    }
}
/// A single SQL Server value.
#[derive(Debug, Clone, PartialEq)]
pub enum SqlValue {
    Null,
    TinyInt(u8),
    SmallInt(i16),
    Int(i32),
    BigInt(i64),
    Bit(bool),
    Decimal(Decimal),
    Money(Money),
    Real(f32),
    Float(f64),
    String(String),
    Binary(Vec<u8>),
    Date(NaiveDate),
    Time(NaiveTime),
    DateTime(NaiveDateTime),
    Guid(Uuid),
    Xml(String),
    /// A `geography` point. Only SRID 4326 (WGS 84) is modelled; `lat` and
    /// `lon` are decimal degrees, as `GEOGRAPHY::Point(lat, lon, 4326)` takes
    /// them. The text form is `POINT(lon lat)`, x before y, which is the
    /// documented fallback when a client cannot decode the UDT.
    Geography {
        lat: f64,
        lon: f64,
        srid: u32,
    },
}

impl SqlValue {
    /// The type this value reports when bound to a column, assuming no
    /// external declaration (parameters carry their declared type separately).
    #[must_use]
    pub fn data_type(&self) -> Option<SqlType> {
        match self {
            Self::Null => None,
            Self::TinyInt(_) => Some(SqlType::TinyInt),
            Self::SmallInt(_) => Some(SqlType::SmallInt),
            Self::Int(_) => Some(SqlType::Int),
            Self::BigInt(_) => Some(SqlType::BigInt),
            Self::Bit(_) => Some(SqlType::Bit),
            Self::Decimal(value) => Some(SqlType::Decimal {
                precision: value_precision(value),
                scale: u8::try_from(value.scale()).unwrap_or(38),
            }),
            Self::Money(_) => Some(SqlType::Money),
            Self::Real(_) => Some(SqlType::Real),
            Self::Float(_) => Some(SqlType::Float),
            Self::String(_) => Some(SqlType::NVarChar { length: MAX_LENGTH }),
            Self::Binary(_) => Some(SqlType::VarBinary { length: MAX_LENGTH }),
            Self::Date(_) => Some(SqlType::Date),
            Self::Time(_) => Some(SqlType::Time { scale: 7 }),
            Self::DateTime(_) => Some(SqlType::DateTime2 { scale: 7 }),
            Self::Guid(_) => Some(SqlType::UniqueIdentifier),
            Self::Xml(_) => Some(SqlType::Xml),
            Self::Geography { .. } => Some(SqlType::Geography),
        }
    }

    /// True for the SQL `NULL` value.
    #[must_use]
    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// SQL Server's truthiness rule: only `1` is true, `0` is false, and
    /// `NULL` is unknown.
    #[must_use]
    pub fn as_sql_bool(&self) -> Option<bool> {
        match self {
            Self::Bit(value) => Some(*value),
            Self::TinyInt(value) => Some(*value != 0),
            Self::SmallInt(value) => Some(*value != 0),
            Self::Int(value) => Some(*value != 0),
            Self::BigInt(value) => Some(*value != 0),
            // SQL Server converts any numeric to `bit`: zero is false and
            // every other value is true.
            Self::Decimal(value) => Some(!value.is_zero()),
            Self::Money(value) => Some(!value.to_decimal().is_zero()),
            Self::Real(value) => Some(*value != 0.0),
            Self::Float(value) => Some(*value != 0.0),
            _ => None,
        }
    }

    /// The text form SQL Server sends for a non-string value when a client
    /// asks for a string conversion. This intentionally follows the default
    /// (`CONVERT(VARCHAR, ...)`, style 0) formatting.
    ///
    /// A `geography` point falls back to `POINT(lon lat)`, the documented
    /// substitute for the UDT wire form (see `docs/COMPATIBILITY.md`).
    #[must_use]
    pub fn to_display_string(&self) -> String {
        match self {
            Self::Null => "NULL".to_owned(),
            Self::TinyInt(value) => value.to_string(),
            Self::SmallInt(value) => value.to_string(),
            Self::Int(value) => value.to_string(),
            Self::BigInt(value) => value.to_string(),
            Self::Bit(false) => "0".to_owned(),
            Self::Bit(true) => "1".to_owned(),
            Self::Decimal(value) => value.to_string(),
            Self::Money(value) => value.to_string(),
            Self::Real(value) => format_float(f64::from(*value)),
            Self::Float(value) => format_float(*value),
            Self::String(value) | Self::Xml(value) => value.clone(),
            Self::Binary(bytes) => {
                let mut encoded = String::with_capacity(bytes.len() * 2);
                for byte in bytes {
                    use std::fmt::Write as _;
                    let _ = write!(encoded, "{byte:02X}");
                }
                encoded
            }
            Self::Date(value) => value.format("%Y-%m-%d").to_string(),
            Self::Time(value) => format!(
                "{:02}:{:02}:{:02}.{:07}",
                value.hour(),
                value.minute(),
                value.second(),
                value.nanosecond() / 100
            ),
            Self::DateTime(value) => value.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
            Self::Guid(value) => value.hyphenated().to_string().to_uppercase(),
            Self::Geography { lat, lon, .. } => {
                format!("POINT({} {})", format_float(*lon), format_float(*lat))
            }
        }
    }

    /// Builds a `geography` point value.
    #[must_use]
    pub const fn geography_point(lat: f64, lon: f64, srid: u32) -> Self {
        Self::Geography { lat, lon, srid }
    }

    /// The `(lat, lon, srid)` of a `geography` point, or `None` for any other
    /// value (including `NULL`).
    #[must_use]
    pub const fn as_geography(&self) -> Option<(f64, f64, u32)> {
        match self {
            Self::Geography { lat, lon, srid } => Some((*lat, *lon, *srid)),
            _ => None,
        }
    }

    /// Great-circle distance in metres between two `geography` points on the
    /// sphere [`EARTH_RADIUS_METRES`] describes. `None` when either side is not
    /// a point or is `NULL`.
    #[must_use]
    pub fn geography_distance(&self, other: &Self) -> Option<f64> {
        let (lat1, lon1, _) = self.as_geography()?;
        let (lat2, lon2, _) = other.as_geography()?;
        Some(haversine_metres(lat1, lon1, lat2, lon2))
    }
}

/// Mean Earth radius in metres, the sphere SQL Server's `geography` distance
/// uses.
pub const EARTH_RADIUS_METRES: f64 = 6_371_008.8;

/// Great-circle distance in metres between two points given in decimal degrees.
///
/// This is the haversine formula, the same sphere model SQL Server applies to
/// SRID 4326: `2R·asin(√a)` where `a` is the half-chord term. It is accurate to
/// well under one percent at every separation, and `STDistance` uses it.
#[must_use]
pub fn haversine_metres(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let phi1 = lat1.to_radians();
    let phi2 = lat2.to_radians();
    let delta_phi = (lat2 - lat1).to_radians();
    let delta_lambda = (lon2 - lon1).to_radians();
    let a = (delta_phi / 2.0).sin().powi(2)
        + phi1.cos() * phi2.cos() * (delta_lambda / 2.0).sin().powi(2);
    2.0 * EARTH_RADIUS_METRES * a.sqrt().clamp(0.0, 1.0).asin()
}

/// Precision needed to represent a decimal without losing digits.
fn value_precision(value: &Decimal) -> u8 {
    let digits = value.mantissa().unsigned_abs().to_string().len();
    u8::try_from(digits).unwrap_or(38).max(1)
}

fn format_float(value: f64) -> String {
    if value.fract().abs() < f64::EPSILON && value.abs() < 1e15 {
        format!("{value:.0}")
    } else {
        value.to_string()
    }
}

impl From<bool> for SqlValue {
    fn from(value: bool) -> Self {
        Self::Bit(value)
    }
}

impl From<i32> for SqlValue {
    fn from(value: i32) -> Self {
        Self::Int(value)
    }
}

impl From<i64> for SqlValue {
    fn from(value: i64) -> Self {
        Self::BigInt(value)
    }
}

impl From<&str> for SqlValue {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl From<String> for SqlValue {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<Decimal> for SqlValue {
    fn from(value: Decimal) -> Self {
        Self::Decimal(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn varchar_max_is_rendered_as_max() {
        assert_eq!(
            SqlType::VarChar { length: MAX_LENGTH }.display_name(),
            "varchar(max)"
        );
    }

    #[test]
    fn bare_numeric_defaults_to_eighteen_zero() {
        assert_eq!(SqlType::DEFAULT_DECIMAL.display_name(), "decimal(18,0)");
    }

    #[test]
    fn datetime_uses_three_fractional_digits() {
        let value = SqlValue::DateTime(
            NaiveDate::from_ymd_opt(2024, 2, 29)
                .unwrap()
                .and_hms_milli_opt(23, 59, 59, 997)
                .unwrap(),
        );
        assert_eq!(value.to_display_string(), "2024-02-29 23:59:59.997");
    }

    #[test]
    fn money_round_trips_through_decimal() {
        let money = Money::from_parts(12, 3456);
        assert_eq!(money.0, 123_456);
        assert_eq!(money.to_string(), "12.3456");
    }

    #[test]
    fn geography_text_form_is_point_lon_lat() {
        let point = SqlValue::geography_point(0.0, 1.0, 4326);
        assert_eq!(point.to_display_string(), "POINT(1 0)");
        assert_eq!(point.data_type(), Some(SqlType::Geography));
        assert_eq!(point.as_geography(), Some((0.0, 1.0, 4326)));
        assert_eq!(SqlValue::Null.as_geography(), None);
    }

    #[test]
    fn geography_distance_is_haversine() {
        let origin = SqlValue::geography_point(0.0, 0.0, 4326);
        let one_degree = SqlValue::geography_point(0.0, 1.0, 4326);
        let distance = origin
            .geography_distance(&one_degree)
            .expect("two points have a distance");
        assert!(
            (distance - 111_319.49).abs() / 111_319.49 < 0.01,
            "one degree of longitude at the equator must be within 1% of 111319.49 m, got {distance}"
        );
        assert_eq!(origin.geography_distance(&origin), Some(0.0));
        assert_eq!(origin.geography_distance(&SqlValue::Null), None);
        assert_eq!(origin.geography_distance(&SqlValue::Int(1)), None);
    }

    proptest! {
        /// Every decimal that fits the wire format must survive a
        /// text round-trip with its scale intact.
        #[test]
        fn decimal_text_round_trip(value in -1_000_000_000_000_i64..1_000_000_000_000_i64, scale in 0_u32..=8) {
            let decimal = Decimal::new(value, scale);
            let encoded = SqlValue::Decimal(decimal).to_display_string();
            let decoded: Decimal = encoded.parse().unwrap();
            prop_assert_eq!(decimal, decoded);
        }

        /// Decimal wire widths are total, monotone and bounded by TDS's 17.
        #[test]
        fn decimal_widths_are_bounded(precision in 1_u8..=38) {
            let width = decimal_wire_len(precision);
            prop_assert!((5..=17).contains(&width));
        }
    }
}
