//! SQL types and run-time values.
//!
//! [`Value`] is the `Copy` form that lives in tuple registers; its text may
//! borrow from a pinned block. [`Datum`] is the owned form for the edges of
//! the system: literals in a parsed statement, and query results.

use std::cmp::Ordering;
use std::fmt;

use crate::string::GermanString;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DataType {
    BigInt = 0,
    Double = 1,
    Bool = 2,
    Date = 3,
    Text = 4,
}

impl DataType {
    pub fn from_tag(tag: u8) -> Option<Self> {
        use DataType::*;
        [BigInt, Double, Bool, Date, Text].into_iter().find(|&t| t as u8 == tag)
    }

    /// Bytes per value in a data block.
    pub fn width(self) -> usize {
        match self {
            DataType::BigInt | DataType::Double => 8,
            DataType::Bool => 1,
            DataType::Date => 4,
            DataType::Text => 16,
        }
    }

    /// Parses the external text form that `COPY` reads.
    pub fn parse(self, s: &str) -> Option<Value<'_>> {
        Some(match self {
            DataType::BigInt => Value::Int(s.parse().ok()?),
            DataType::Double => Value::Double(s.parse().ok()?),
            DataType::Bool => Value::Bool(match s {
                "true" | "t" => true,
                "false" | "f" => false,
                _ => return None,
            }),
            DataType::Date => Value::Date(parse_date(s)?),
            DataType::Text => Value::Text(GermanString::new(s.as_bytes())),
        })
    }
}

impl fmt::Display for DataType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DataType::BigInt => "BIGINT",
            DataType::Double => "DOUBLE",
            DataType::Bool => "BOOL",
            DataType::Date => "DATE",
            DataType::Text => "TEXT",
        })
    }
}

/// A value in a tuple register. `Date` counts days since 1970-01-01.
///
/// `Eq` and `Ord` are the *grouping and sorting* relations: NULL equals NULL
/// and sorts last, NaN equals NaN, and -0.0 equals 0.0. SQL's three-valued
/// comparison is in `plan::Expr::eval`.
#[derive(Copy, Clone, Debug)]
pub enum Value<'a> {
    Null,
    Bool(bool),
    Int(i64),
    Double(f64),
    Date(i32),
    Text(GermanString<'a>),
}

/// Maps a double to an integer with the same order. Equal doubles, including
/// both zeroes and all NaNs, map to one key.
fn double_key(v: f64) -> u64 {
    const SIGN: u64 = 1 << 63;
    let v = if v.is_nan() { f64::NAN.abs() } else { v + 0.0 };
    let bits = v.to_bits();
    if bits & SIGN != 0 { !bits } else { bits | SIGN }
}

impl Value<'_> {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// An integer key that preserves order within a type: `a <= b` implies
    /// `a.order_key() <= b.order_key()`. Text uses its first 8 bytes, so equal
    /// keys do not imply equal values. NULL has no key.
    pub fn order_key(&self) -> Option<u64> {
        let signed = |v: i64| (v as u64) ^ (1 << 63);
        Some(match self {
            Value::Null => return None,
            Value::Bool(v) => *v as u64,
            Value::Int(v) => signed(*v),
            Value::Date(v) => signed(*v as i64),
            Value::Double(v) => double_key(*v),
            Value::Text(s) => {
                let mut head = [0u8; 8];
                let bytes = s.as_bytes();
                let n = bytes.len().min(8);
                head[..n].copy_from_slice(&bytes[..n]);
                u64::from_be_bytes(head)
            }
        })
    }

    /// Combines this value into a running hash. Equal values hash equally.
    pub fn hash(&self, seed: u64) -> u64 {
        match self {
            Value::Text(s) => {
                let bytes = s.as_bytes();
                let (words, rest) = bytes.as_chunks::<8>();
                let mut h = mix(seed ^ bytes.len() as u64);
                for w in words {
                    h = mix(h ^ u64::from_le_bytes(*w));
                }
                let mut last = [0u8; 8];
                last[..rest.len()].copy_from_slice(rest);
                mix(h ^ u64::from_le_bytes(last))
            }
            v => mix(seed ^ v.order_key().unwrap_or(0x9E37_79B9)),
        }
    }

    pub fn to_datum(&self) -> Datum {
        match *self {
            Value::Null => Datum::Null,
            Value::Bool(v) => Datum::Bool(v),
            Value::Int(v) => Datum::Int(v),
            Value::Double(v) => Datum::Double(v),
            Value::Date(v) => Datum::Date(v),
            Value::Text(s) => Datum::Text(String::from_utf8_lossy(s.as_bytes()).into_owned()),
        }
    }
}

/// Multiply-and-fold: one 64x64->128 multiplication mixes all input bits.
fn mix(x: u64) -> u64 {
    let m = (x ^ 0xA076_1D64_78BD_642F) as u128 * 0xE703_7ED1_A0B4_28DB;
    (m >> 64) as u64 ^ m as u64
}

impl Ord for Value<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Value::Null, Value::Null) => Ordering::Equal,
            (Value::Null, _) => Ordering::Greater,
            (_, Value::Null) => Ordering::Less,
            (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
            (Value::Int(a), Value::Int(b)) => a.cmp(b),
            (Value::Date(a), Value::Date(b)) => a.cmp(b),
            (Value::Double(a), Value::Double(b)) => double_key(*a).cmp(&double_key(*b)),
            (Value::Text(a), Value::Text(b)) => a.cmp(b),
            _ => unreachable!("the binder only compares values of one type"),
        }
    }
}

impl PartialOrd for Value<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Value<'_> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Value::Null, Value::Null) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Int(a), Value::Int(b)) => a == b,
            (Value::Date(a), Value::Date(b)) => a == b,
            (Value::Double(a), Value::Double(b)) => double_key(*a) == double_key(*b),
            (Value::Text(a), Value::Text(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for Value<'_> {}

/// An owned value.
#[derive(Clone, Debug, PartialEq)]
pub enum Datum {
    Null,
    Bool(bool),
    Int(i64),
    Double(f64),
    Date(i32),
    Text(String),
}

impl Datum {
    pub fn as_value(&self) -> Value<'_> {
        match self {
            Datum::Null => Value::Null,
            Datum::Bool(v) => Value::Bool(*v),
            Datum::Int(v) => Value::Int(*v),
            Datum::Double(v) => Value::Double(*v),
            Datum::Date(v) => Value::Date(*v),
            Datum::Text(s) => Value::Text(GermanString::new(s.as_bytes())),
        }
    }
}

impl fmt::Display for Datum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Datum::Null => f.write_str("NULL"),
            Datum::Bool(v) => write!(f, "{v}"),
            Datum::Int(v) => write!(f, "{v}"),
            Datum::Double(v) => write!(f, "{v}"),
            Datum::Date(v) => {
                let (y, m, d) = civil_from_days(*v);
                write!(f, "{y:04}-{m:02}-{d:02}")
            }
            Datum::Text(s) => f.write_str(s),
        }
    }
}

/// Parses `YYYY-MM-DD` and rejects dates that do not exist.
pub fn parse_date(s: &str) -> Option<i32> {
    let mut parts = s.split('-');
    let mut next = |len: usize| -> Option<i32> {
        let p = parts.next()?;
        (p.len() == len && p.bytes().all(|b| b.is_ascii_digit())).then(|| p.parse().ok())?
    };
    let (y, m, d) = (next(4)?, next(2)?, next(2)?);
    if parts.next().is_some() {
        return None;
    }
    let days = days_from_civil(y, m, d);
    (civil_from_days(days) == (y, m, d)).then_some(days)
}

pub fn year(day: i32) -> i64 {
    civil_from_days(day).0 as i64
}

/// Moves a date by whole months. A day that the month does not have becomes
/// the last day of the month.
pub fn add_months(day: i32, months: i32) -> Option<i32> {
    let (y, m, d) = civil_from_days(day);
    let month = y.checked_mul(12)?.checked_add(m - 1)?.checked_add(months)?;
    let (y, m) = (month.div_euclid(12), month.rem_euclid(12) + 1);
    // Reject years that the calendar algorithm cannot calculate.
    if !(-1_000_000..=1_000_000).contains(&y) {
        return None;
    }
    (1..=d).rev().map(|d| days_from_civil(y, m, d)).find(|&day| civil_from_days(day).1 == m)
}

// Howard Hinnant's algorithms, https://howardhinnant.github.io/date_algorithms.html
// Years start in March, so the leap day is the last day of a year.

fn days_from_civil(y: i32, m: i32, d: i32) -> i32 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

fn civil_from_days(days: i32) -> (i32, i32, i32) {
    // i64, because date arithmetic can reach the limits of i32.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + (m <= 2) as i64;
    (y as i32, m as i32, (doy - (153 * mp + 2) / 5 + 1) as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Per type, values in strictly increasing order.
    fn ordered() -> Vec<Vec<Value<'static>>> {
        let text = |s: &'static str| Value::Text(GermanString::new(s.as_bytes()));
        vec![
            vec![Value::Bool(false), Value::Bool(true)],
            [i64::MIN, -1, 0, 1, i64::MAX].map(Value::Int).to_vec(),
            [i32::MIN, -1, 0, i32::MAX].map(Value::Date).to_vec(),
            [f64::NEG_INFINITY, -1.5, -1e-300, 0.0, 1e-300, 2.0, f64::INFINITY, f64::NAN]
                .map(Value::Double)
                .to_vec(),
            ["", "a", "abcdefgh", "abcdefghi", "abcdefghijklmnop", "b"].map(text).to_vec(),
        ]
    }

    #[test]
    fn order_keys_and_hashes_agree_with_comparison() {
        for values in ordered() {
            for (i, a) in values.iter().enumerate() {
                assert!(*a < Value::Null);
                for (j, b) in values.iter().enumerate() {
                    assert_eq!(a.cmp(b), i.cmp(&j), "{a:?} cmp {b:?}");
                    assert_eq!(a == b, i == j);
                    if i <= j {
                        assert!(a.order_key() <= b.order_key(), "{a:?} {b:?}");
                    }
                    assert_eq!(a.hash(7) == b.hash(7), i == j, "{a:?} {b:?}");
                }
            }
        }
    }

    #[test]
    fn equal_doubles_with_different_bits_are_one_group() {
        for (a, b) in [(0.0, -0.0), (f64::NAN, -f64::NAN)] {
            let (a, b) = (Value::Double(a), Value::Double(b));
            assert_eq!(a, b);
            assert_eq!(a.hash(1), b.hash(1));
        }
    }

    #[test]
    fn dates_round_trip_day_by_day() {
        let (start, end) = (parse_date("1896-01-01").unwrap(), parse_date("2104-12-31").unwrap());
        let mut previous = String::new();
        for day in start..=end {
            let text = Datum::Date(day).to_string();
            assert_eq!(parse_date(&text), Some(day));
            assert!(text > previous);
            previous = text;
        }
        assert_eq!(parse_date("1970-01-01"), Some(0));
    }

    #[test]
    fn impossible_dates_are_rejected() {
        for s in ["2023-02-29", "1900-02-29", "2024-13-01", "2024-00-10", "2024-1-1", "", "x"] {
            assert_eq!(parse_date(s), None, "{s}");
        }
        assert!(parse_date("2024-02-29").is_some());
    }
}
