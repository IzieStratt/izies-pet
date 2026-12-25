//! IANA time zones for chrono, in place of `chrono-tz`.
//!
//! chrono-tz compiles every zone into relocated static tables (about 1 MB of dirty, never-shared pages in every
//! process). This reads the system tz database at runtime instead (`/usr/share/zoneinfo`, through jiff), with
//! jiff's compact bundled copy as the fallback so a machine without tzdata behaves as before. Only the zones
//! actually used are loaded.
use chrono::offset::LocalResult;
use chrono::{FixedOffset, NaiveDate, NaiveDateTime, Offset, TimeZone};
use jiff::tz::{AmbiguousOffset, TimeZone as JTz};
use jiff::{civil, Timestamp};
use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::sync::{Mutex, OnceLock};

struct Zone {
    name: String,
    tz: JTz,
}

/// A time zone: a cheap `Copy` handle to a zone loaded once per name.
#[derive(Clone, Copy)]
pub struct Tz(&'static Zone);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError(String);

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "'{}' is not a valid timezone", self.0)
    }
}
impl std::error::Error for ParseError {}

static ZONES: OnceLock<Mutex<HashMap<String, &'static Zone>>> = OnceLock::new();

impl Tz {
    pub fn get(name: &str) -> Result<Tz, ParseError> {
        let zones = ZONES.get_or_init(Default::default);
        let mut zones = zones.lock().unwrap();
        if let Some(z) = zones.get(name) {
            return Ok(Tz(z));
        }
        let tz = JTz::get(name).map_err(|_| ParseError(name.to_string()))?;
        let zone: &'static Zone = Box::leak(Box::new(Zone { name: name.to_string(), tz }));
        zones.insert(name.to_string(), zone);
        Ok(Tz(zone))
    }

    pub fn utc() -> Tz {
        Tz::get("UTC").expect("UTC is always available")
    }

    pub fn new_york() -> Tz {
        Tz::get("America/New_York").unwrap_or_else(|_| Tz::utc())
    }

    pub fn name(&self) -> &str {
        &self.0.name
    }

    fn offset_at(&self, ts: Timestamp) -> TzOffset {
        let info = self.0.tz.to_offset_info(ts);
        let mut abbr = [0u8; 8];
        let a = info.abbreviation().as_bytes();
        let n = a.len().min(8);
        abbr[..n].copy_from_slice(&a[..n]);
        TzOffset { zone: *self, secs: info.offset().seconds(), abbr, len: n as u8 }
    }

    fn fixed(&self, secs: i32) -> TzOffset {
        // for the ambiguous/gap cases the abbreviation is looked up at the instant that offset applies to
        TzOffset { zone: *self, secs, abbr: [0; 8], len: 0 }
    }
}

impl FromStr for Tz {
    type Err = ParseError;
    fn from_str(s: &str) -> Result<Tz, ParseError> {
        Tz::get(s)
    }
}

impl PartialEq for Tz {
    fn eq(&self, o: &Tz) -> bool {
        self.0.name == o.0.name
    }
}
impl Eq for Tz {}

impl fmt::Display for Tz {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}
impl fmt::Debug for Tz {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// An offset in a [`Tz`] (displays as the zone abbreviation, like `EDT`, when known).
#[derive(Clone, Copy)]
pub struct TzOffset {
    zone: Tz,
    secs: i32,
    abbr: [u8; 8],
    len: u8,
}

impl TzOffset {
    pub fn abbreviation(&self) -> Option<&str> {
        std::str::from_utf8(&self.abbr[..self.len as usize]).ok().filter(|s| !s.is_empty())
    }
}

impl fmt::Debug for TzOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl fmt::Display for TzOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.abbreviation() {
            Some(a) => f.write_str(a),
            None => write!(f, "{}", self.fix()),
        }
    }
}

impl Offset for TzOffset {
    fn fix(&self) -> FixedOffset {
        FixedOffset::east_opt(self.secs).unwrap_or_else(|| FixedOffset::east_opt(0).unwrap())
    }
}

fn timestamp(d: &NaiveDateTime) -> Timestamp {
    let utc = d.and_utc();
    Timestamp::new(utc.timestamp(), utc.timestamp_subsec_nanos() as i32).unwrap_or(if utc.timestamp() < 0 { Timestamp::MIN } else { Timestamp::MAX })
}

fn civil_of(d: &NaiveDateTime) -> Option<civil::DateTime> {
    use chrono::{Datelike, Timelike};
    civil::DateTime::new(d.year().try_into().ok()?, d.month() as i8, d.day() as i8, d.hour() as i8, d.minute() as i8, d.second() as i8, d.nanosecond() as i32).ok()
}

impl TimeZone for Tz {
    type Offset = TzOffset;

    fn from_offset(o: &TzOffset) -> Tz {
        o.zone
    }

    fn offset_from_local_date(&self, local: &NaiveDate) -> LocalResult<TzOffset> {
        match self.offset_from_local_datetime(&local.and_hms_opt(0, 0, 0).unwrap()) {
            LocalResult::Single(o) => LocalResult::Single(o),
            LocalResult::Ambiguous(a, _) => LocalResult::Single(a),
            LocalResult::None => LocalResult::None,
        }
    }

    fn offset_from_local_datetime(&self, local: &NaiveDateTime) -> LocalResult<TzOffset> {
        let Some(dt) = civil_of(local) else { return LocalResult::None };
        let amb = self.0.tz.to_ambiguous_timestamp(dt);
        let at = |secs: i32| -> TzOffset {
            // the instant this local time denotes under that offset gives the right abbreviation
            let utc = local.and_utc().timestamp() - secs as i64;
            match Timestamp::from_second(utc) {
                Ok(ts) => self.offset_at(ts),
                Err(_) => self.fixed(secs),
            }
        };
        match amb.offset() {
            AmbiguousOffset::Unambiguous { offset } => LocalResult::Single(at(offset.seconds())),
            AmbiguousOffset::Fold { before, after } => LocalResult::Ambiguous(at(before.seconds()), at(after.seconds())),
            AmbiguousOffset::Gap { .. } => LocalResult::None,
        }
    }

    fn offset_from_utc_date(&self, utc: &NaiveDate) -> TzOffset {
        self.offset_from_utc_datetime(&utc.and_hms_opt(12, 0, 0).unwrap())
    }

    fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> TzOffset {
        self.offset_at(timestamp(utc))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Timelike, Utc};

    fn ny() -> Tz {
        "America/New_York".parse().unwrap()
    }

    #[test]
    fn parses_names_and_rejects_unknown_ones() {
        assert_eq!(ny().name(), "America/New_York");
        assert_eq!(ny(), Tz::new_york());
        assert!("Mars/Olympus".parse::<Tz>().is_err());
        assert!("".parse::<Tz>().is_err());
        assert!("../etc/passwd".parse::<Tz>().is_err());
        assert_eq!("Mars/Olympus".parse::<Tz>().unwrap_err().to_string(), "'Mars/Olympus' is not a valid timezone");
        assert_eq!(Tz::utc().name(), "UTC");
    }

    #[test]
    fn utc_to_local_follows_dst() {
        let summer = Utc.with_ymd_and_hms(2026, 7, 4, 16, 0, 0).unwrap().with_timezone(&ny());
        assert_eq!((summer.hour(), summer.offset().fix().local_minus_utc()), (12, -4 * 3600));
        assert_eq!(summer.format("%Z %z").to_string(), "EDT -0400");
        let winter = Utc.with_ymd_and_hms(2026, 1, 4, 16, 0, 0).unwrap().with_timezone(&ny());
        assert_eq!((winter.hour(), winter.format("%Z").to_string()), (11, "EST".to_string()));
        // far past the table end the POSIX rule keeps applying
        let far = Utc.with_ymd_and_hms(2090, 7, 4, 16, 0, 0).unwrap().with_timezone(&ny());
        assert_eq!(far.hour(), 12);
    }

    #[test]
    fn local_to_utc_handles_gaps_and_folds() {
        let z = ny();
        let d = |m, dd, h, mi| NaiveDate::from_ymd_opt(2026, m, dd).unwrap().and_hms_opt(h, mi, 0).unwrap();
        // normal day
        let t = z.from_local_datetime(&d(6, 1, 9, 0)).single().unwrap();
        assert_eq!(t.with_timezone(&Utc).hour(), 13);
        // spring forward 2026-03-08 02:30 does not exist
        assert!(matches!(z.from_local_datetime(&d(3, 8, 2, 30)), LocalResult::None));
        // fall back 2026-11-01 01:30 happens twice: earliest is the daylight one
        let LocalResult::Ambiguous(a, b) = z.from_local_datetime(&d(11, 1, 1, 30)) else { panic!("expected ambiguous") };
        assert_eq!((a.with_timezone(&Utc).hour(), b.with_timezone(&Utc).hour()), (5, 6));
        assert_eq!(z.from_local_datetime(&d(11, 1, 1, 30)).earliest().unwrap(), a);
        // with_ymd_and_hms on the zone works too
        assert_eq!(Tz::utc().with_ymd_and_hms(2026, 10, 18, 9, 5, 0).unwrap().hour(), 9);
    }

    #[test]
    fn copy_handles_share_one_zone() {
        let (a, b) = (ny(), ny());
        assert!(std::ptr::eq(a.0, b.0));
        let c = a; // Copy
        assert_eq!(a, c);
    }
}
