//! Calendar times: seconds since 1970 as UTC or as the PC's local time.

/// A calendar time: year, month, day, hour, minute, second.
pub type Civil = (i64, u32, u32, u32, u32, u32);

/// Seconds since 1970 as a UTC calendar time (civil-from-days, as
/// `history::date`).
pub fn civil(unix_s: i64) -> Civil {
    let days = unix_s.div_euclid(86_400);
    let secs = unix_s.rem_euclid(86_400) as u32;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d, secs / 3600, secs / 60 % 60, secs % 60)
}

/// Windows' `SYSTEMTIME`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct WinTime {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    ms: u16,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    /// UTC to the local time of a time zone, with that date's daylight
    /// saving; a null zone is the PC's own.
    fn SystemTimeToTzSpecificLocalTime(
        zone: *const std::ffi::c_void,
        utc: *const WinTime,
        local: *mut WinTime,
    ) -> i32;
}

/// Seconds since 1970 as the PC's local wall-clock time; UTC if Windows
/// can't say.
pub fn local(unix_s: u64) -> Civil {
    let utc = civil(i64::try_from(unix_s).unwrap_or(i64::MAX / 2));
    let (y, mo, d, h, mi, s) = utc;
    // SYSTEMTIME's own range.
    if !(1601..=30_827).contains(&y) {
        return utc;
    }
    let from = WinTime {
        year: y as u16,
        month: mo as u16,
        day: d as u16,
        hour: h as u16,
        minute: mi as u16,
        second: s as u16,
        ..WinTime::default()
    };
    let mut to = WinTime::default();
    // SAFETY: both pointers are to live values of SYSTEMTIME's layout; a
    // null zone is documented as the current one.
    let ok = unsafe { SystemTimeToTzSpecificLocalTime(std::ptr::null(), &from, &mut to) } != 0;
    if !ok {
        return utc;
    }
    (
        i64::from(to.year),
        u32::from(to.month),
        u32::from(to.day),
        u32::from(to.hour),
        u32::from(to.minute),
        u32::from(to.second),
    )
}

/// The local date of a time as `YYYY-MM-DD`.
pub fn local_date(unix_s: u64) -> String {
    let (y, m, d, ..) = local(unix_s);
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(civil(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(civil(951_782_400), (2000, 2, 29, 0, 0, 0));
        assert_eq!(civil(1_700_000_000), (2023, 11, 14, 22, 13, 20));
        assert_eq!(civil(-1), (1969, 12, 31, 23, 59, 59));
    }

    #[test]
    fn local_stays_within_a_day_of_utc() {
        let t = 1_700_000_000u64;
        let (y, m, d, ..) = local(t);
        let near = [
            civil(t as i64 - 86_400),
            civil(t as i64),
            civil(t as i64 + 86_400),
        ];
        assert!(near.iter().any(|c| (c.0, c.1, c.2) == (y, m, d)));
        assert_eq!(local_date(t).len(), 10);
    }
}
