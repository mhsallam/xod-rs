use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use md5::Md5;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};

use crate::sql::datetime::{
    day_of_week, day_of_year, SqlDate, SqlInterval, SqlTime, SqlTimestamp, SqlTimestampTz,
    TICKS_PER_DAY, TICKS_PER_HOUR, TICKS_PER_MINUTE, TICKS_PER_SECOND,
};
use crate::sql::types::{compare_values, SqlType, SqlValue};
use crate::sql::SqlError;

pub fn eval_like(
    text: &str,
    pattern: &str,
    escape: Option<char>,
    case_insensitive: bool,
) -> bool {
    let t: Vec<char> = if case_insensitive {
        text.to_lowercase().chars().collect()
    } else {
        text.chars().collect()
    };
    let p_raw: Vec<char> = if case_insensitive {
        pattern.to_lowercase().chars().collect()
    } else {
        pattern.chars().collect()
    };

    // Parse pattern into tokens: Literal(c), AnyOne ('_'), AnyMany ('%')
    #[derive(Clone, Copy)]
    enum Pat {
        Lit(char),
        One,
        Many,
    }
    let mut pat = Vec::with_capacity(p_raw.len());
    let mut i = 0;
    while i < p_raw.len() {
        let ch = p_raw[i];
        if Some(ch) == escape && i + 1 < p_raw.len() {
            pat.push(Pat::Lit(p_raw[i + 1]));
            i += 2;
        } else if ch == '%' {
            if !matches!(pat.last(), Some(Pat::Many)) {
                pat.push(Pat::Many);
            }
            i += 1;
        } else if ch == '_' {
            pat.push(Pat::One);
            i += 1;
        } else {
            pat.push(Pat::Lit(ch));
            i += 1;
        }
    }

    // Standard DP / two-pointer wildcard matcher
    let mut ti = 0usize;
    let mut pi = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < pat.len() {
            match pat[pi] {
                Pat::Lit(c) if c == t[ti] => {
                    ti += 1;
                    pi += 1;
                    continue;
                }
                Pat::One => {
                    ti += 1;
                    pi += 1;
                    continue;
                }
                Pat::Many => {
                    star_pi = Some(pi);
                    star_ti = ti;
                    pi += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < pat.len() && matches!(pat[pi], Pat::Many) {
        pi += 1;
    }
    pi == pat.len()
}

pub fn eval_cast(val: SqlValue, target: SqlType) -> Result<SqlValue, SqlError> {
    if val.is_null() {
        return Ok(SqlValue::Null);
    }
    match target {
        SqlType::Text => Ok(SqlValue::Text(match val {
            SqlValue::Text(s) => s,
            SqlValue::Bool(b) => if b { "true" } else { "false" }.to_string(),
            SqlValue::Integer(i) => i.to_string(),
            SqlValue::Double(d) => d.to_string(),
            SqlValue::Decimal(d) => d.to_string(),
            SqlValue::Uuid(u) => u,
            SqlValue::Timestamp(t) => t.to_string(),
            SqlValue::Timestamptz(t) => t.to_string(),
            SqlValue::Date(d) => d.to_string(),
            SqlValue::Time(t) => t.to_string(),
            SqlValue::Interval(i) => i.to_string(),
            _ => return Err(SqlError::type_err("cannot cast collection to TEXT")),
        })),
        SqlType::Integer => match val {
            SqlValue::Integer(i) => Ok(SqlValue::Integer(i)),
            SqlValue::Decimal(d) => d
                .trunc()
                .to_i64()
                .map(SqlValue::Integer)
                .ok_or_else(|| SqlError::overflow("DECIMAL out of INTEGER range")),
            SqlValue::Double(d) => {
                if !d.is_finite() || d < (i64::MIN as f64) || d > (i64::MAX as f64) {
                    return Err(SqlError::overflow("DOUBLE out of INTEGER range"));
                }
                Ok(SqlValue::Integer(d.trunc() as i64))
            }
            SqlValue::Text(s) => s
                .trim()
                .parse::<i64>()
                .map(SqlValue::Integer)
                .map_err(|_| SqlError::type_err(format!("cannot cast '{s}' to INTEGER"))),
            SqlValue::Bool(b) => Ok(SqlValue::Integer(if b { 1 } else { 0 })),
            _ => Err(SqlError::type_err("cannot cast value to INTEGER")),
        },
        SqlType::Decimal => match val {
            SqlValue::Decimal(d) => Ok(SqlValue::Decimal(d)),
            SqlValue::Integer(i) => Ok(SqlValue::Decimal(Decimal::from(i))),
            SqlValue::Double(d) => Decimal::try_from(d)
                .map(SqlValue::Decimal)
                .map_err(|_| SqlError::type_err("cannot cast DOUBLE to DECIMAL")),
            SqlValue::Text(s) => s
                .trim()
                .parse::<Decimal>()
                .map(SqlValue::Decimal)
                .map_err(|_| SqlError::type_err(format!("cannot cast '{s}' to DECIMAL"))),
            _ => Err(SqlError::type_err("cannot cast value to DECIMAL")),
        },
        SqlType::Double => match val {
            SqlValue::Double(d) => Ok(SqlValue::Double(d)),
            SqlValue::Integer(i) => Ok(SqlValue::Double(i as f64)),
            SqlValue::Decimal(d) => Ok(SqlValue::Double(d.to_f64().unwrap_or(f64::NAN))),
            SqlValue::Text(s) => s
                .trim()
                .parse::<f64>()
                .map(SqlValue::Double)
                .map_err(|_| SqlError::type_err(format!("cannot cast '{s}' to DOUBLE"))),
            _ => Err(SqlError::type_err("cannot cast value to DOUBLE")),
        },
        SqlType::Boolean => match val {
            SqlValue::Bool(b) => Ok(SqlValue::Bool(b)),
            SqlValue::Text(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "1" => Ok(SqlValue::Bool(true)),
                "false" | "0" => Ok(SqlValue::Bool(false)),
                _ => Err(SqlError::type_err(format!("cannot cast '{s}' to BOOLEAN"))),
            },
            SqlValue::Integer(i) => Ok(SqlValue::Bool(i != 0)),
            _ => Err(SqlError::type_err("cannot cast value to BOOLEAN")),
        },
        SqlType::Date => match val {
            SqlValue::Date(d) => Ok(SqlValue::Date(d)),
            SqlValue::Timestamp(t) => Ok(SqlValue::Date(t.date())),
            SqlValue::Timestamptz(t) => Ok(SqlValue::Date(t.local_timestamp().date())),
            SqlValue::Text(s) => SqlDate::parse(&s)
                .map(SqlValue::Date)
                .ok_or_else(|| SqlError::type_err(format!("cannot cast '{s}' to DATE"))),
            _ => Err(SqlError::type_err("cannot cast value to DATE")),
        },
        SqlType::Timestamp => match val {
            SqlValue::Timestamp(t) => Ok(SqlValue::Timestamp(t)),
            SqlValue::Date(d) => Ok(SqlValue::Timestamp(d.to_timestamp())),
            SqlValue::Text(s) => SqlTimestamp::parse(&s)
                .map(SqlValue::Timestamp)
                .ok_or_else(|| SqlError::type_err(format!("cannot cast '{s}' to TIMESTAMP"))),
            _ => Err(SqlError::type_err("cannot cast value to TIMESTAMP")),
        },
        SqlType::Timestamptz => match val {
            SqlValue::Timestamptz(t) => Ok(SqlValue::Timestamptz(t)),
            SqlValue::Text(s) => SqlTimestampTz::parse(&s)
                .map(SqlValue::Timestamptz)
                .ok_or_else(|| SqlError::type_err(format!("cannot cast '{s}' to TIMESTAMPTZ"))),
            _ => Err(SqlError::type_err("cannot cast value to TIMESTAMPTZ")),
        },
        SqlType::Time => match val {
            SqlValue::Time(t) => Ok(SqlValue::Time(t)),
            SqlValue::Text(s) => SqlTime::parse(&s)
                .map(SqlValue::Time)
                .ok_or_else(|| SqlError::type_err(format!("cannot cast '{s}' to TIME"))),
            _ => Err(SqlError::type_err("cannot cast value to TIME")),
        },
        SqlType::Interval => match val {
            SqlValue::Interval(i) => Ok(SqlValue::Interval(i)),
            SqlValue::Text(s) => SqlInterval::parse(&s)
                .map(SqlValue::Interval)
                .ok_or_else(|| SqlError::type_err(format!("cannot cast '{s}' to INTERVAL"))),
            _ => Err(SqlError::type_err("cannot cast value to INTERVAL")),
        },
        SqlType::Uuid => match val {
            SqlValue::Uuid(u) => Ok(SqlValue::Uuid(u)),
            SqlValue::Text(s) => Ok(SqlValue::Uuid(s.trim().to_ascii_lowercase())),
            _ => Err(SqlError::type_err("cannot cast value to UUID")),
        },
        _ => Err(SqlError::type_err("unsupported CAST target type")),
    }
}

pub fn eval_scalar_function(
    name: &str,
    args: Vec<SqlValue>,
    now_utc: SqlTimestampTz,
) -> Result<SqlValue, SqlError> {
    match name {
        "CURRENT_DATE" => Ok(SqlValue::Date(now_utc.local_timestamp().date())),
        "CURRENT_TIMESTAMP" => Ok(SqlValue::Timestamptz(now_utc)),
        "COALESCE" => {
            for a in args {
                if !a.is_null() {
                    return Ok(a);
                }
            }
            Ok(SqlValue::Null)
        }
        "NULLIF" => {
            if args.len() != 2 {
                return Err(SqlError::syntax("NULLIF takes 2 arguments", 0, 0));
            }
            if args[0].is_null() {
                return Ok(SqlValue::Null);
            }
            if args[1].is_null() {
                return Ok(args[0].clone());
            }
            match compare_values(&args[0], &args[1]) {
                Some(std::cmp::Ordering::Equal) => Ok(SqlValue::Null),
                Some(_) => Ok(args[0].clone()),
                None => Err(SqlError::type_err("incomparable types in NULLIF")),
            }
        }
        "LOWER" => {
            let Some(s) = expect_opt_text(&args, 0, name)? else {
                return Ok(SqlValue::Null);
            };
            Ok(SqlValue::Text(s.to_lowercase()))
        }
        "UPPER" => {
            let Some(s) = expect_opt_text(&args, 0, name)? else {
                return Ok(SqlValue::Null);
            };
            Ok(SqlValue::Text(s.to_uppercase()))
        }
        "LENGTH" | "CHAR_LENGTH" | "CHARACTER_LENGTH" => {
            let Some(s) = expect_opt_text(&args, 0, name)? else {
                return Ok(SqlValue::Null);
            };
            Ok(SqlValue::Integer(s.chars().count() as i64))
        }
        "TRIM" => {
            // Parser always puts side ("both" | "leading" | "trailing") first: TRIM(side, s [, chars]).
            let Some(side) = expect_opt_text(&args, 0, name)? else {
                return Ok(SqlValue::Null);
            };
            let Some(s) = expect_opt_text(&args, 1, name)? else {
                return Ok(SqlValue::Null);
            };
            let trimmed = if args.len() >= 3 {
                let Some(chars) = expect_opt_text(&args, 2, name)? else {
                    return Ok(SqlValue::Null);
                };
                let set: Vec<char> = chars.chars().collect();
                match side {
                    "leading" => s.trim_start_matches(set.as_slice()),
                    "trailing" => s.trim_end_matches(set.as_slice()),
                    _ => s.trim_matches(set.as_slice()),
                }
            } else {
                match side {
                    "leading" => s.trim_start(),
                    "trailing" => s.trim_end(),
                    _ => s.trim(),
                }
            };
            Ok(SqlValue::Text(trimmed.to_string()))
        }
        "SUBSTRING" => {
            if args.len() < 2 || args.len() > 3 {
                return Err(SqlError::syntax("SUBSTRING takes 2 or 3 arguments", 0, 0));
            }
            if args.iter().any(SqlValue::is_null) {
                return Ok(SqlValue::Null);
            }
            let s = expect_opt_text(&args, 0, name)?.unwrap();
            let start = expect_int(&args[1], name)?;
            let chars: Vec<char> = s.chars().collect();
            let from = if start <= 1 { 0 } else { (start - 1) as usize };
            if from >= chars.len() {
                return Ok(SqlValue::Text(String::new()));
            }
            let slice = if args.len() == 3 {
                let len = expect_int(&args[2], name)?;
                if len <= 0 {
                    &chars[0..0]
                } else {
                    let end = (from + len as usize).min(chars.len());
                    &chars[from..end]
                }
            } else {
                &chars[from..]
            };
            Ok(SqlValue::Text(slice.iter().collect()))
        }
        "REPLACE" => {
            if args.len() != 3 {
                return Err(SqlError::syntax("REPLACE takes 3 arguments", 0, 0));
            }
            if args.iter().any(SqlValue::is_null) {
                return Ok(SqlValue::Null);
            }
            let s = expect_opt_text(&args, 0, name)?.unwrap();
            let from = expect_opt_text(&args, 1, name)?.unwrap();
            let to = expect_opt_text(&args, 2, name)?.unwrap();
            if from.is_empty() {
                Ok(SqlValue::Text(s.to_string()))
            } else {
                Ok(SqlValue::Text(s.replace(from, to)))
            }
        }
        "POSITION" => {
            if args.len() != 2 {
                return Err(SqlError::syntax("POSITION takes 2 arguments", 0, 0));
            }
            if args.iter().any(SqlValue::is_null) {
                return Ok(SqlValue::Null);
            }
            let needle = expect_opt_text(&args, 0, name)?.unwrap();
            let haystack = expect_opt_text(&args, 1, name)?.unwrap();
            if needle.is_empty() {
                return Ok(SqlValue::Integer(1));
            }
            match haystack.find(needle) {
                Some(byte_idx) => {
                    let char_pos = haystack[..byte_idx].chars().count() as i64 + 1;
                    Ok(SqlValue::Integer(char_pos))
                }
                None => Ok(SqlValue::Integer(0)),
            }
        }
        "ABS" => {
            if args.len() != 1 {
                return Err(SqlError::syntax("ABS takes 1 argument", 0, 0));
            }
            match &args[0] {
                SqlValue::Null => Ok(SqlValue::Null),
                SqlValue::Integer(i) => i
                    .checked_abs()
                    .map(SqlValue::Integer)
                    .ok_or_else(|| SqlError::overflow("ABS overflow")),
                SqlValue::Decimal(d) => Ok(SqlValue::Decimal(d.abs())),
                SqlValue::Double(d) => Ok(SqlValue::Double(d.abs())),
                SqlValue::Interval(i) => i
                    .0
                    .checked_abs()
                    .map(|t| SqlValue::Interval(SqlInterval(t)))
                    .ok_or_else(|| SqlError::overflow("ABS interval overflow")),
                _ => Err(SqlError::type_err("ABS takes a number or INTERVAL")),
            }
        }
        "ROUND" => {
            if args.is_empty() || args.len() > 2 {
                return Err(SqlError::syntax("ROUND takes 1 or 2 arguments", 0, 0));
            }
            if args.iter().any(SqlValue::is_null) {
                return Ok(SqlValue::Null);
            }
            let n = if args.len() == 2 {
                expect_int(&args[1], name)?
            } else {
                0
            };
            match &args[0] {
                SqlValue::Decimal(d) => {
                    if n >= 0 {
                        let dp = n.min(28) as u32;
                        Ok(SqlValue::Decimal(
                            d.round_dp_with_strategy(dp, RoundingStrategy::MidpointAwayFromZero),
                        ))
                    } else if n < -28 {
                        Ok(SqlValue::Decimal(Decimal::ZERO))
                    } else {
                        let factor = Decimal::from(10i64.pow((-n) as u32));
                        let rounded = (*d / factor)
                            .round_dp_with_strategy(0, RoundingStrategy::MidpointAwayFromZero)
                            * factor;
                        Ok(SqlValue::Decimal(rounded))
                    }
                }
                SqlValue::Double(d) => {
                    if n >= 0 {
                        let factor = 10f64.powi(n.min(15) as i32);
                        Ok(SqlValue::Double((*d * factor).round() / factor))
                    } else {
                        let factor = 10f64.powi((-n).min(308) as i32);
                        Ok(SqlValue::Double((*d / factor).round() * factor))
                    }
                }
                SqlValue::Integer(i) => Ok(SqlValue::Integer(*i)),
                _ => Err(SqlError::type_err("ROUND takes a number")),
            }
        }
        "FLOOR" => {
            if args.len() != 1 {
                return Err(SqlError::syntax("FLOOR takes 1 argument", 0, 0));
            }
            match &args[0] {
                SqlValue::Null => Ok(SqlValue::Null),
                SqlValue::Decimal(d) => Ok(SqlValue::Decimal(d.floor())),
                SqlValue::Double(d) => Ok(SqlValue::Double(d.floor())),
                SqlValue::Integer(i) => Ok(SqlValue::Integer(*i)),
                _ => Err(SqlError::type_err("FLOOR takes a number")),
            }
        }
        "CEIL" | "CEILING" => {
            if args.len() != 1 {
                return Err(SqlError::syntax("CEIL takes 1 argument", 0, 0));
            }
            match &args[0] {
                SqlValue::Null => Ok(SqlValue::Null),
                SqlValue::Decimal(d) => Ok(SqlValue::Decimal(d.ceil())),
                SqlValue::Double(d) => Ok(SqlValue::Double(d.ceil())),
                SqlValue::Integer(i) => Ok(SqlValue::Integer(*i)),
                _ => Err(SqlError::type_err("CEIL takes a number")),
            }
        }
        "EXTRACT" => {
            if args.len() != 2 {
                return Err(SqlError::syntax("EXTRACT takes 2 arguments", 0, 0));
            }
            if args[1].is_null() {
                return Ok(SqlValue::Null);
            }
            let part = expect_opt_text(&args, 0, name)?.unwrap();
            eval_extract(part, &args[1])
        }
        "DATE_TRUNC" => {
            if args.len() != 2 {
                return Err(SqlError::syntax("DATE_TRUNC takes 2 arguments", 0, 0));
            }
            if args.iter().any(SqlValue::is_null) {
                return Ok(SqlValue::Null);
            }
            let unit = expect_opt_text(&args, 0, name)?.unwrap().to_ascii_lowercase();
            match &args[1] {
                SqlValue::Timestamp(t) => t
                    .trunc(&unit)
                    .map(SqlValue::Timestamp)
                    .ok_or_else(|| SqlError::type_err(format!("invalid DATE_TRUNC unit '{unit}'"))),
                SqlValue::Timestamptz(t) => t
                    .trunc(&unit)
                    .map(SqlValue::Timestamptz)
                    .ok_or_else(|| SqlError::type_err(format!("invalid DATE_TRUNC unit '{unit}'"))),
                SqlValue::Date(d) => d
                    .to_timestamp()
                    .trunc(&unit)
                    .map(|t| SqlValue::Date(t.date()))
                    .ok_or_else(|| SqlError::type_err(format!("invalid DATE_TRUNC unit '{unit}'"))),
                _ => Err(SqlError::type_err("DATE_TRUNC takes a date or timestamp")),
            }
        }
        "CARDINALITY" => {
            if args.len() != 1 {
                return Err(SqlError::syntax("CARDINALITY takes 1 argument", 0, 0));
            }
            match &args[0] {
                SqlValue::Null => Ok(SqlValue::Null),
                SqlValue::Array(items) => Ok(SqlValue::Integer(items.len() as i64)),
                _ => Err(SqlError::type_err("CARDINALITY takes an ARRAY")),
            }
        }
        "VERIFY_HASH" => {
            if args.len() != 2 {
                return Err(SqlError::syntax("VERIFY_HASH takes 2 arguments", 0, 0));
            }
            if args.iter().any(SqlValue::is_null) {
                return Ok(SqlValue::Bool(false));
            }
            let stored = expect_opt_text(&args, 0, name)?.unwrap();
            let plain = expect_opt_text(&args, 1, name)?.unwrap();
            Ok(SqlValue::Bool(verify_hash_hex(stored, plain)))
        }
        _ => Err(SqlError::syntax(format!("no function named {name}"), 0, 0)),
    }
}

fn eval_extract(part: &str, val: &SqlValue) -> Result<SqlValue, SqlError> {
    match val {
        SqlValue::Date(d) => {
            let (y, m, day) = d.ymd();
            match part {
                "YEAR" => Ok(SqlValue::Integer(y as i64)),
                "QUARTER" => Ok(SqlValue::Integer(((m - 1) / 3 + 1) as i64)),
                "MONTH" => Ok(SqlValue::Integer(m as i64)),
                "DAY" => Ok(SqlValue::Integer(day as i64)),
                "DOW" => Ok(SqlValue::Integer(day_of_week(d.0) as i64)),
                "DOY" => Ok(SqlValue::Integer(day_of_year(d.0) as i64)),
                "HOUR" | "MINUTE" => Ok(SqlValue::Integer(0)),
                "SECOND" => Ok(SqlValue::Decimal(Decimal::ZERO)),
                _ => Err(SqlError::type_err(format!("unknown EXTRACT part {part}"))),
            }
        }
        SqlValue::Timestamp(t) => extract_timestamp(part, *t),
        SqlValue::Timestamptz(t) => extract_timestamp(part, t.local_timestamp()),
        SqlValue::Time(t) => {
            let (h, m, s, frac) = t.hms_frac();
            match part {
                "HOUR" => Ok(SqlValue::Integer(h as i64)),
                "MINUTE" => Ok(SqlValue::Integer(m as i64)),
                "SECOND" => Ok(SqlValue::Decimal(
                    Decimal::from(s as i64 * TICKS_PER_SECOND + frac as i64)
                        / Decimal::from(TICKS_PER_SECOND),
                )),
                _ => Err(SqlError::type_err(format!("EXTRACT has no {part} of TIME"))),
            }
        }
        SqlValue::Interval(i) => match part {
            "DAY" => Ok(SqlValue::Integer(i.0 / TICKS_PER_DAY)),
            "HOUR" => Ok(SqlValue::Integer((i.0 % TICKS_PER_DAY) / TICKS_PER_HOUR)),
            "MINUTE" => Ok(SqlValue::Integer((i.0 % TICKS_PER_HOUR) / TICKS_PER_MINUTE)),
            "SECOND" => Ok(SqlValue::Decimal(
                Decimal::from(i.0 % TICKS_PER_MINUTE) / Decimal::from(TICKS_PER_SECOND),
            )),
            _ => Err(SqlError::type_err(format!(
                "EXTRACT has no {part} of INTERVAL"
            ))),
        },
        _ => Err(SqlError::type_err("EXTRACT takes a date, time, or interval")),
    }
}

fn extract_timestamp(part: &str, t: SqlTimestamp) -> Result<SqlValue, SqlError> {
    let d = t.date();
    let (y, m, day) = d.ymd();
    let (h, min, s, frac) = t.time().hms_frac();
    match part {
        "YEAR" => Ok(SqlValue::Integer(y as i64)),
        "QUARTER" => Ok(SqlValue::Integer(((m - 1) / 3 + 1) as i64)),
        "MONTH" => Ok(SqlValue::Integer(m as i64)),
        "DAY" => Ok(SqlValue::Integer(day as i64)),
        "DOW" => Ok(SqlValue::Integer(day_of_week(d.0) as i64)),
        "DOY" => Ok(SqlValue::Integer(day_of_year(d.0) as i64)),
        "HOUR" => Ok(SqlValue::Integer(h as i64)),
        "MINUTE" => Ok(SqlValue::Integer(min as i64)),
        "SECOND" => Ok(SqlValue::Decimal(
            Decimal::from(s as i64 * TICKS_PER_SECOND + frac as i64)
                / Decimal::from(TICKS_PER_SECOND),
        )),
        _ => Err(SqlError::type_err(format!("unknown EXTRACT part {part}"))),
    }
}

fn verify_hash_hex(stored: &str, plain: &str) -> bool {
    let hex = |bytes: &[u8]| -> String {
        let mut s = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            use std::fmt::Write;
            let _ = write!(&mut s, "{b:02x}");
        }
        s
    };
    match stored.len() {
        32 => hex(&Md5::digest(plain.as_bytes())).eq_ignore_ascii_case(stored),
        40 => hex(&Sha1::digest(plain.as_bytes())).eq_ignore_ascii_case(stored),
        64 => hex(&Sha256::digest(plain.as_bytes())).eq_ignore_ascii_case(stored),
        128 => hex(&Sha512::digest(plain.as_bytes())).eq_ignore_ascii_case(stored),
        // Legacy XOD 1.x base64 MD5 (24 chars) or SHA1 (28 chars) digests
        24 => BASE64.encode(Md5::digest(plain.as_bytes())) == stored,
        28 => BASE64.encode(Sha1::digest(plain.as_bytes())) == stored,
        _ => false,
    }
}

fn expect_opt_text<'a>(
    args: &'a [SqlValue],
    idx: usize,
    name: &str,
) -> Result<Option<&'a str>, SqlError> {
    match args.get(idx) {
        Some(SqlValue::Null) => Ok(None),
        Some(SqlValue::Text(s)) => Ok(Some(s.as_str())),
        _ => Err(SqlError::type_err(format!("{name} expects TEXT argument"))),
    }
}

fn expect_int(v: &SqlValue, name: &str) -> Result<i64, SqlError> {
    match v {
        SqlValue::Integer(i) => Ok(*i),
        _ => Err(SqlError::type_err(format!("{name} expects INTEGER argument"))),
    }
}
