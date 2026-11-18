//! Timestamp conversions for archive metadata.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 100-ns intervals between 1601-01-01 (FILETIME epoch) and 1970-01-01.
const EPOCH_DIFF: u64 = 116_444_736_000_000_000;

/// Windows FILETIME (100 ns since 1601, UTC) to `SystemTime`.
pub fn filetime_to_system_time(ft: u64) -> Option<SystemTime> {
    let since_1970 = ft.checked_sub(EPOCH_DIFF)?;
    Some(UNIX_EPOCH + Duration::from_nanos(since_1970.checked_mul(100)?))
}

/// MS-DOS date/time (local time, 2-second resolution, as stored in zip
/// headers) to `SystemTime`, using the machine's time zone rules.
pub fn dos_local_to_system_time(date: u16, time: u16) -> Option<SystemTime> {
    let year = 1980 + (date >> 9);
    let month = (date >> 5) & 0x0f;
    let day = date & 0x1f;
    let hour = time >> 11;
    let minute = (time >> 5) & 0x3f;
    let second = (time & 0x1f) * 2;
    if !(1..=12).contains(&month) || day == 0 || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    imp::local_to_utc(year, month, day, hour, minute, second)
}

/// Local weekday (0 = Monday ... 6 = Sunday) and minute of the day.
pub fn local_week_minute() -> (u8, u16) {
    imp::local_week_minute()
}

#[cfg(windows)]
mod imp {
    use super::filetime_to_system_time;

    pub fn local_week_minute() -> (u8, u16) {
        // SAFETY: plain struct out-parameter.
        let t = unsafe {
            let mut t: SYSTEMTIME = std::mem::zeroed();
            windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t);
            t
        };
        (((t.wDayOfWeek + 6) % 7) as u8, t.wHour * 60 + t.wMinute)
    }
    use std::time::SystemTime;
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{SystemTimeToFileTime, TzSpecificLocalTimeToSystemTime};

    pub fn local_to_utc(y: u16, mo: u16, d: u16, h: u16, mi: u16, s: u16) -> Option<SystemTime> {
        let local = SYSTEMTIME {
            wYear: y,
            wMonth: mo,
            wDayOfWeek: 0,
            wDay: d,
            wHour: h,
            wMinute: mi,
            wSecond: s,
            wMilliseconds: 0,
        };
        // SAFETY: plain value structs; null time zone = the current one.
        unsafe {
            let mut utc: SYSTEMTIME = std::mem::zeroed();
            if TzSpecificLocalTimeToSystemTime(std::ptr::null(), &local, &mut utc) == 0 {
                return None;
            }
            let mut ft: FILETIME = std::mem::zeroed();
            if SystemTimeToFileTime(&utc, &mut ft) == 0 {
                return None;
            }
            filetime_to_system_time(((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64)
        }
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn local_week_minute() -> (u8, u16) {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        // 1970-01-01 was a Thursday (UTC; no time zone data here).
        (((secs / 86400 + 3) % 7) as u8, ((secs % 86400) / 60) as u16)
    }

    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    /// Fallback: treat DOS time as UTC.
    pub fn local_to_utc(y: u16, mo: u16, d: u16, h: u16, mi: u16, s: u16) -> Option<SystemTime> {
        let (y, m) = if mo <= 2 {
            (y as i64 - 1, mo as i64 + 12)
        } else {
            (y as i64, mo as i64)
        };
        let days =
            365 * y + y / 4 - y / 100 + y / 400 + (153 * (m - 3) + 2) / 5 + d as i64 - 719_469;
        let secs = days * 86400 + h as i64 * 3600 + mi as i64 * 60 + s as i64;
        Some(UNIX_EPOCH + Duration::from_secs(secs.try_into().ok()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filetime() {
        assert_eq!(filetime_to_system_time(EPOCH_DIFF), Some(UNIX_EPOCH));
        assert_eq!(
            filetime_to_system_time(EPOCH_DIFF + 10_000_000),
            Some(UNIX_EPOCH + Duration::from_secs(1))
        );
        assert_eq!(filetime_to_system_time(5), None);
    }

    #[test]
    fn dos_time_is_plausible() {
        // 2024-06-15 12:30:10 local
        let date = ((2024 - 1980) << 9) | (6 << 5) | 15;
        let time = (12 << 11) | (30 << 5) | 5;
        let t = dos_local_to_system_time(date, time).unwrap();
        let secs = t.duration_since(UNIX_EPOCH).unwrap().as_secs();
        // Within 14 hours of the UTC value, whatever the local zone.
        let utc = 1_718_454_610u64;
        assert!(secs.abs_diff(utc) <= 14 * 3600, "{secs}");
        assert!(dos_local_to_system_time(0, 0).is_none());
    }
}
