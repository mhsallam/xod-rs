use std::cmp::Ordering;
use std::fmt;

/// .NET ticks per second (100-nanosecond intervals).
pub const TICKS_PER_SECOND: i64 = 10_000_000;
pub const TICKS_PER_MINUTE: i64 = 60 * TICKS_PER_SECOND;
pub const TICKS_PER_HOUR: i64 = 60 * TICKS_PER_MINUTE;
pub const TICKS_PER_DAY: i64 = 24 * TICKS_PER_HOUR;

/// Days from 0001-01-01 to 1970-01-01 (0001-01-01 = day 0).
const DAYS_TO_1970: i64 = 719_162;

/// Civil date (`YYYY-MM-DD`), stored as days since `0001-01-01` (0 = 0001-01-01).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SqlDate(pub i32);

/// Time of day (`00:00:00` .. `< 24:00:00`), stored as 100ns ticks since midnight.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SqlTime(pub i64);

/// `TIMESTAMP` (`.NET DateTime`): clock ticks since `0001-01-01T00:00:00` + `is_utc` flag.
///
/// Comparisons ignore `is_utc` (clock-time semantics per PLAN-045 §4), while formatting
/// preserves trailing `Z` for UTC values (G3).
#[derive(Debug, Clone, Copy)]
pub struct SqlTimestamp {
    pub ticks: i64,
    pub is_utc: bool,
}

impl std::hash::Hash for SqlTimestamp {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.ticks.hash(state);
    }
}

impl PartialEq for SqlTimestamp {
    fn eq(&self, other: &Self) -> bool {
        self.ticks == other.ticks
    }
}
impl Eq for SqlTimestamp {}
impl PartialOrd for SqlTimestamp {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for SqlTimestamp {
    fn cmp(&self, other: &Self) -> Ordering {
        self.ticks.cmp(&other.ticks)
    }
}

/// `TIMESTAMPTZ` (`.NET DateTimeOffset`): UTC instant in 100ns ticks + original offset in minutes.
///
/// Comparisons compare instants (`utc_ticks`) across offsets.
#[derive(Debug, Clone, Copy)]
pub struct SqlTimestampTz {
    pub utc_ticks: i64,
    pub offset_minutes: i16,
}

impl std::hash::Hash for SqlTimestampTz {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.utc_ticks.hash(state);
    }
}

impl PartialEq for SqlTimestampTz {
    fn eq(&self, other: &Self) -> bool {
        self.utc_ticks == other.utc_ticks
    }
}
impl Eq for SqlTimestampTz {}
impl PartialOrd for SqlTimestampTz {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for SqlTimestampTz {
    fn cmp(&self, other: &Self) -> Ordering {
        self.utc_ticks.cmp(&other.utc_ticks)
    }
}

/// `INTERVAL` (`.NET TimeSpan`): signed 100ns ticks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SqlInterval(pub i64);

/// Howard Hinnant's civil date to days since 0001-01-01.
pub fn ymd_to_days(y: i32, m: u32, d: u32) -> Option<i32> {
    if !(1..=9999).contains(&y) || !(1..=12).contains(&m) || d == 0 || d > days_in_month(y, m) {
        return None;
    }
    let y = y as i64 - if m <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = m as i64 + if m > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let unix_days = era * 146_097 + doe - 719_468;
    Some((unix_days + DAYS_TO_1970) as i32)
}

/// Days since 0001-01-01 to `(year, month, day)`.
pub fn days_to_ymd(days: i32) -> (i32, u32, u32) {
    let unix_days = days as i64 - DAYS_TO_1970;
    let z = unix_days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    (y as i32, m as u32, d as u32)
}

pub fn is_leap_year(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

pub fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(y) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Day of week: 0 = Sunday, 1 = Monday, ..., 6 = Saturday (matching .NET `DayOfWeek` & Postgres `DOW`).
pub fn day_of_week(days: i32) -> u32 {
    // 0001-01-01 was Monday (1).
    ((days as i64 + 1).rem_euclid(7)) as u32
}

/// Day of year (1..=366).
pub fn day_of_year(days: i32) -> u32 {
    let (y, _, _) = days_to_ymd(days);
    let jan1 = ymd_to_days(y, 1, 1).unwrap();
    (days - jan1 + 1) as u32
}

impl SqlDate {
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        let mut parts = s.split('-');
        let y: i32 = parts.next()?.parse().ok()?;
        let m: u32 = parts.next()?.parse().ok()?;
        let d: u32 = parts.next()?.parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self(ymd_to_days(y, m, d)?))
    }

    pub fn ymd(self) -> (i32, u32, u32) {
        days_to_ymd(self.0)
    }

    pub fn to_timestamp(self) -> SqlTimestamp {
        SqlTimestamp {
            ticks: self.0 as i64 * TICKS_PER_DAY,
            is_utc: false,
        }
    }
}

impl fmt::Display for SqlDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (y, m, d) = self.ymd();
        write!(f, "{y:04}-{m:02}-{d:02}")
    }
}

fn parse_hms_frac(s: &str) -> Option<(u32, u32, u32, u32)> {
    let (hms, frac) = match s.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (s, None),
    };
    let mut parts = hms.split(':');
    let h: u32 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let sec: u32 = match parts.next() {
        Some(ss) => ss.parse().ok()?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    if h >= 24 || m >= 60 || sec >= 60 {
        return None;
    }
    let frac_ticks = if let Some(fr) = frac {
        if fr.is_empty() || !fr.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let mut padded = [b'0'; 7];
        for (i, b) in fr.bytes().take(7).enumerate() {
            padded[i] = b;
        }
        std::str::from_utf8(&padded).ok()?.parse::<u32>().ok()?
    } else {
        0
    };
    Some((h, m, sec, frac_ticks))
}

impl SqlTime {
    pub fn parse(s: &str) -> Option<Self> {
        let (h, m, sec, frac) = parse_hms_frac(s.trim())?;
        let ticks = (h as i64) * TICKS_PER_HOUR
            + (m as i64) * TICKS_PER_MINUTE
            + (sec as i64) * TICKS_PER_SECOND
            + (frac as i64);
        Some(Self(ticks))
    }

    pub fn hms_frac(self) -> (u32, u32, u32, u32) {
        let h = (self.0 / TICKS_PER_HOUR) as u32;
        let rem = self.0 % TICKS_PER_HOUR;
        let m = (rem / TICKS_PER_MINUTE) as u32;
        let rem = rem % TICKS_PER_MINUTE;
        let s = (rem / TICKS_PER_SECOND) as u32;
        let frac = (rem % TICKS_PER_SECOND) as u32;
        (h, m, s, frac)
    }
}

impl fmt::Display for SqlTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (h, m, s, frac) = self.hms_frac();
        write!(f, "{h:02}:{m:02}:{s:02}.{frac:07}")
    }
}

fn split_date_time(s: &str) -> Option<(&str, &str)> {
    let s = s.trim();
    if let Some(pos) = s.find(['T', 't', ' ']) {
        Some((&s[..pos], s[pos + 1..].trim_start()))
    } else {
        None
    }
}

fn parse_tz_suffix(s: &str) -> Option<(&str, i16)> {
    if let Some(rest) = s.strip_suffix(['Z', 'z']) {
        return Some((rest, 0));
    }
    let bytes = s.as_bytes();
    for i in (1..bytes.len()).rev() {
        if bytes[i] == b'+' || bytes[i] == b'-' {
            let sign: i16 = if bytes[i] == b'+' { 1 } else { -1 };
            let off_str = &s[i + 1..];
            let (oh, om) = if let Some((h, m)) = off_str.split_once(':') {
                (h.parse::<i16>().ok()?, m.parse::<i16>().ok()?)
            } else if off_str.len() == 4 {
                (
                    off_str[0..2].parse::<i16>().ok()?,
                    off_str[2..4].parse::<i16>().ok()?,
                )
            } else {
                (off_str.parse::<i16>().ok()?, 0)
            };
            if oh > 14 || om >= 60 {
                return None;
            }
            return Some((&s[..i], sign * (oh * 60 + om)));
        }
    }
    None
}

impl SqlTimestamp {
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        let (date_str, time_and_tz) = match split_date_time(s) {
            Some(p) => p,
            None => {
                let d = SqlDate::parse(s)?;
                return Some(d.to_timestamp());
            }
        };
        let d = SqlDate::parse(date_str)?;
        let (time_str, is_utc) = if let Some(rest) = time_and_tz.strip_suffix(['Z', 'z']) {
            (rest, true)
        } else if let Some((rest, _off)) = parse_tz_suffix(time_and_tz) {
            (rest, false)
        } else {
            (time_and_tz, false)
        };
        let t = SqlTime::parse(time_str)?;
        Some(Self {
            ticks: (d.0 as i64) * TICKS_PER_DAY + t.0,
            is_utc,
        })
    }

    pub fn date(self) -> SqlDate {
        SqlDate((self.ticks / TICKS_PER_DAY) as i32)
    }

    pub fn time(self) -> SqlTime {
        SqlTime(self.ticks % TICKS_PER_DAY)
    }

    pub fn trunc(self, unit: &str) -> Option<Self> {
        let (y, m, _d) = self.date().ymd();
        let (h, min, s, _) = self.time().hms_frac();
        let new_ticks = match unit {
            "year" => ymd_to_days(y, 1, 1)? as i64 * TICKS_PER_DAY,
            "quarter" => {
                let qm = (m - 1) / 3 * 3 + 1;
                ymd_to_days(y, qm, 1)? as i64 * TICKS_PER_DAY
            }
            "month" => ymd_to_days(y, m, 1)? as i64 * TICKS_PER_DAY,
            "week" => {
                let days = self.date().0;
                let dow = day_of_week(days) as i32; // 0=Sun..6=Sat
                let monday_offset = (dow + 6) % 7;
                (days - monday_offset) as i64 * TICKS_PER_DAY
            }
            "day" => self.date().0 as i64 * TICKS_PER_DAY,
            "hour" => self.date().0 as i64 * TICKS_PER_DAY + (h as i64) * TICKS_PER_HOUR,
            "minute" => {
                self.date().0 as i64 * TICKS_PER_DAY
                    + (h as i64) * TICKS_PER_HOUR
                    + (min as i64) * TICKS_PER_MINUTE
            }
            "second" => {
                self.date().0 as i64 * TICKS_PER_DAY
                    + (h as i64) * TICKS_PER_HOUR
                    + (min as i64) * TICKS_PER_MINUTE
                    + (s as i64) * TICKS_PER_SECOND
            }
            _ => return None,
        };
        Some(Self {
            ticks: new_ticks,
            is_utc: self.is_utc,
        })
    }
}

impl fmt::Display for SqlTimestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let d = self.date();
        let t = self.time();
        if self.is_utc {
            write!(f, "{d}T{t}Z")
        } else {
            write!(f, "{d}T{t}")
        }
    }
}

impl SqlTimestampTz {
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        let (date_str, time_and_tz) = split_date_time(s)?;
        let d = SqlDate::parse(date_str)?;
        let (time_str, offset_minutes) = parse_tz_suffix(time_and_tz)?;
        let t = SqlTime::parse(time_str)?;
        let local_ticks = (d.0 as i64) * TICKS_PER_DAY + t.0;
        let utc_ticks = local_ticks - (offset_minutes as i64) * TICKS_PER_MINUTE;
        Some(Self {
            utc_ticks,
            offset_minutes,
        })
    }

    pub fn local_timestamp(self) -> SqlTimestamp {
        SqlTimestamp {
            ticks: self.utc_ticks + (self.offset_minutes as i64) * TICKS_PER_MINUTE,
            is_utc: false,
        }
    }

    pub fn trunc(self, unit: &str) -> Option<Self> {
        let local = self.local_timestamp().trunc(unit)?;
        Some(Self {
            utc_ticks: local.ticks - (self.offset_minutes as i64) * TICKS_PER_MINUTE,
            offset_minutes: self.offset_minutes,
        })
    }
}

impl fmt::Display for SqlTimestampTz {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let local = self.local_timestamp();
        let d = local.date();
        let t = local.time();
        let sign = if self.offset_minutes >= 0 { '+' } else { '-' };
        let abs = self.offset_minutes.unsigned_abs();
        let oh = abs / 60;
        let om = abs % 60;
        write!(f, "{d}T{t}{sign}{oh:02}:{om:02}")
    }
}

impl SqlInterval {
    /// Parses C# `TimeSpan` format: `[-][d.]hh:mm[:ss[.fffffff]]`.
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        let (neg, rest) = match s.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, s.strip_prefix('+').unwrap_or(s)),
        };
        let (days, hms_part) = if let Some(colon) = rest.find(':') {
            if let Some(dot) = rest[..colon].find('.') {
                let d: i64 = rest[..dot].parse().ok()?;
                (d, &rest[dot + 1..])
            } else {
                (0, rest)
            }
        } else {
            return None;
        };
        let (hms, frac) = match hms_part.split_once('.') {
            Some((a, b)) => (a, Some(b)),
            None => (hms_part, None),
        };
        let mut parts = hms.split(':');
        let h: i64 = parts.next()?.parse().ok()?;
        let m: i64 = parts.next()?.parse().ok()?;
        let sec: i64 = match parts.next() {
            Some(ss) => ss.parse().ok()?,
            None => 0,
        };
        if parts.next().is_some() {
            return None;
        }
        let frac_ticks: i64 = if let Some(fr) = frac {
            if fr.is_empty() || !fr.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let mut padded = [b'0'; 7];
            for (i, b) in fr.bytes().take(7).enumerate() {
                padded[i] = b;
            }
            std::str::from_utf8(&padded).ok()?.parse().ok()?
        } else {
            0
        };
        let total = days
            .checked_mul(TICKS_PER_DAY)?
            .checked_add(h.checked_mul(TICKS_PER_HOUR)?)?
            .checked_add(m.checked_mul(TICKS_PER_MINUTE)?)?
            .checked_add(sec.checked_mul(TICKS_PER_SECOND)?)?
            .checked_add(frac_ticks)?;
        Some(Self(if neg { total.checked_neg()? } else { total }))
    }
}

impl fmt::Display for SqlInterval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let neg = self.0 < 0;
        let abs = self.0.unsigned_abs();
        let days = abs / (TICKS_PER_DAY as u64);
        let rem = abs % (TICKS_PER_DAY as u64);
        let h = rem / (TICKS_PER_HOUR as u64);
        let rem = rem % (TICKS_PER_HOUR as u64);
        let m = rem / (TICKS_PER_MINUTE as u64);
        let rem = rem % (TICKS_PER_MINUTE as u64);
        let s = rem / (TICKS_PER_SECOND as u64);
        let frac = rem % (TICKS_PER_SECOND as u64);
        if neg {
            write!(f, "-")?;
        }
        if days > 0 {
            write!(f, "{days}.")?;
        }
        write!(f, "{h:02}:{m:02}:{s:02}")?;
        if frac > 0 {
            write!(f, ".{frac:07}")?;
        }
        Ok(())
    }
}
