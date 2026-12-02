//! The last lines phoenix logged, kept for the Console page.

use std::{
   collections::VecDeque,
   sync::{
      Mutex,
      PoisonError,
      atomic::{
         AtomicU32,
         Ordering,
      },
   },
};

use log::{
   Log,
   Metadata,
   Record,
};

const REDACTED: &str = "[redacted]";

const CAPACITY: usize = 200;

static LINES: Mutex<VecDeque<Line>> = Mutex::new(VecDeque::new());

/// A kept log line: its level, local time as `HH:MM:SS`, and text.
#[derive(Clone)]
pub struct Line {
   pub level: log::Level,
   pub time:  String,
   pub text:  String,
}
static SECRETS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Sets the values every later line is scrubbed of, each also in its
/// URL-encoded form, since plugins put tokens in query strings.
pub fn redact(secrets: impl IntoIterator<Item = String>) {
   let mut all = Vec::new();
   for secret in secrets.into_iter().filter(|secret| !secret.is_empty()) {
      let encoded = url_encoded(&secret);
      if encoded != secret {
         all.push(encoded);
      }
      all.push(secret);
   }
   *SECRETS.lock().unwrap_or_else(PoisonError::into_inner) = all;
}

/// `text` as `encodeURIComponent` writes it.
#[must_use]
pub fn url_encoded(text: &str) -> String {
   text
      .bytes()
      .map(|byte| {
         if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            char::from(byte).to_string()
         } else {
            format!("%{byte:02X}")
         }
      })
      .collect()
}

fn scrub(mut line: String) -> String {
   for secret in SECRETS
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .iter()
   {
      if line.contains(secret.as_str()) {
         line = line.replace(secret.as_str(), REDACTED);
      }
   }
   line
}

static PROBLEMS: AtomicU32 = AtomicU32::new(0);

/// How many warnings and errors have been logged so far, so a caller during
/// startup can tell whether a step it ran reported a problem.
#[must_use]
pub fn problems() -> u32 {
   PROBLEMS.load(Ordering::Relaxed)
}

/// Logs through `L` and keeps a copy of each line.
pub struct Tee<L>(pub L);

impl<L: Log> Log for Tee<L> {
   fn enabled(&self, metadata: &Metadata<'_>) -> bool {
      self.0.enabled(metadata)
   }

   fn log(&self, record: &Record<'_>) {
      if !self.enabled(record.metadata()) {
         return;
      }
      if record.level() <= log::Level::Warn {
         PROBLEMS.fetch_add(1, Ordering::Relaxed);
      }
      let text = scrub(record.args().to_string());
      self.0.log(
         &Record::builder()
            .args(format_args!("{text}"))
            .metadata(record.metadata().clone())
            .module_path(record.module_path())
            .file(record.file())
            .line(record.line())
            .build(),
      );

      let line = Line {
         level: record.level(),
         time: clock(),
         text,
      };
      {
         let mut lines = LINES.lock().unwrap_or_else(PoisonError::into_inner);
         if lines.len() == CAPACITY {
            lines.pop_front();
         }
         lines.push_back(line);
      }
      if let Some(platform) = crate::platform() {
         platform.logged(record.target());
      }
   }

   fn flush(&self) {
      self.0.flush();
   }
}

/// The local time of day.
#[cfg_attr(not(any(unix, windows)), allow(clippy::missing_const_for_fn))]
fn clock() -> String {
   #[cfg(unix)]
   {
      // SAFETY: `time` accepts null, and `localtime_r` only writes `tm`.
      let tm = unsafe {
         let now = libc::time(std::ptr::null_mut());
         let mut tm = std::mem::zeroed::<libc::tm>();
         libc::localtime_r(&raw const now, &raw mut tm);
         tm
      };
      format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
   }
   #[cfg(windows)]
   {
      #[repr(C)]
      struct SystemTime {
         year:         u16,
         month:        u16,
         day_of_week:  u16,
         day:          u16,
         hour:         u16,
         minute:       u16,
         second:       u16,
         milliseconds: u16,
      }

      #[link(name = "kernel32")]
      unsafe extern "system" {
         fn GetLocalTime(out: *mut SystemTime);
      }

      let mut st = SystemTime {
         year:         0,
         month:        0,
         day_of_week:  0,
         day:          0,
         hour:         0,
         minute:       0,
         second:       0,
         milliseconds: 0,
      };
      // SAFETY: `GetLocalTime` fills the `SYSTEMTIME` struct.
      unsafe { GetLocalTime(&raw mut st) };
      format!("{:02}:{:02}:{:02}", st.hour, st.minute, st.second)
   }
   #[cfg(not(any(unix, windows)))]
   String::new()
}

/// Seconds the OS time zone is ahead of UTC at `secs` since the Unix epoch, or
/// 0 when the OS can't say.
#[cfg_attr(not(any(unix, windows)), allow(clippy::missing_const_for_fn))]
#[must_use]
pub fn utc_offset(secs: i64) -> i32 {
   #[cfg(unix)]
   {
      // `ok()`, since `time_t` is `i64` on most targets but 32 bits on armv7.
      let Some(time) = libc::time_t::try_from(secs).ok() else {
         return 0;
      };
      // SAFETY: `localtime_r` reads `time` and only writes `tm`, both live
      // locals.
      let tm = unsafe {
         let mut tm = std::mem::zeroed::<libc::tm>();
         if libc::localtime_r(&raw const time, &raw mut tm).is_null() {
            return 0;
         }
         tm
      };
      let local = civil_seconds(
         i64::from(tm.tm_year) + 1900,
         i64::from(tm.tm_mon) + 1,
         i64::from(tm.tm_mday),
         i64::from(tm.tm_hour) * 3600 + i64::from(tm.tm_min) * 60 + i64::from(tm.tm_sec),
      );
      i32::try_from(local - secs).unwrap_or(0)
   }
   #[cfg(windows)]
   {
      #[repr(C)]
      struct FileTime {
         low:  u32,
         high: u32,
      }

      #[repr(C)]
      #[derive(Default)]
      struct SystemTime {
         year:         u16,
         month:        u16,
         day_of_week:  u16,
         day:          u16,
         hour:         u16,
         minute:       u16,
         second:       u16,
         milliseconds: u16,
      }

      #[link(name = "kernel32")]
      unsafe extern "system" {
         fn FileTimeToSystemTime(file: *const FileTime, out: *mut SystemTime) -> i32;
         fn SystemTimeToTzSpecificLocalTime(
            zone: *const std::ffi::c_void,
            utc: *const SystemTime,
            local: *mut SystemTime,
         ) -> i32;
      }

      // FILETIME counts 100 ns ticks from 1601.
      let Some(ticks) = secs
         .checked_add(11_644_473_600)
         .and_then(|secs| secs.checked_mul(10_000_000))
         .and_then(|ticks| u64::try_from(ticks).ok())
      else {
         return 0;
      };
      let file = FileTime {
         low:  u32::try_from(ticks & 0xFFFF_FFFF).unwrap_or(0),
         high: u32::try_from(ticks >> 32).unwrap_or(0),
      };
      let mut utc = SystemTime::default();
      let mut local = SystemTime::default();
      // SAFETY: both calls only read and write the live locals passed in, and a
      // null zone is the current one.
      let converted = unsafe {
         FileTimeToSystemTime(&raw const file, &raw mut utc) != 0
            && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &raw const utc, &raw mut local)
               != 0
      };
      if !converted {
         return 0;
      }
      let local = civil_seconds(
         i64::from(local.year),
         i64::from(local.month),
         i64::from(local.day),
         i64::from(local.hour) * 3600 + i64::from(local.minute) * 60 + i64::from(local.second),
      );
      i32::try_from(local - secs).unwrap_or(0)
   }
   #[cfg(not(any(unix, windows)))]
   {
      let _ = secs;
      0
   }
}

/// Seconds from the Unix epoch to `of_day` seconds into a Gregorian date, after
/// Howard Hinnant's `days_from_civil`.
#[cfg(any(unix, windows, test))]
const fn civil_seconds(year: i64, month: i64, day: i64, of_day: i64) -> i64 {
   let year = if month <= 2 { year - 1 } else { year };
   let era = year.div_euclid(400);
   let year_of_era = year - era * 400;
   let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
   let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
   (era * 146_097 + day_of_era - 719_468) * 86_400 + of_day
}

/// Every kept line, newest first.
pub fn lines() -> Vec<Line> {
   LINES
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .iter()
      .rev()
      .cloned()
      .collect()
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn civil_seconds_counts_from_the_unix_epoch() {
      assert_eq!(civil_seconds(1970, 1, 1, 0), 0);
      assert_eq!(civil_seconds(2000, 3, 1, 0), 951_868_800);
      assert_eq!(civil_seconds(2024, 2, 29, 3600), 1_709_168_400);
      assert_eq!(civil_seconds(1969, 12, 31, 86_399), -1);
   }

   #[test]
   fn utc_offset_is_within_real_zones() {
      assert!(utc_offset(1_709_168_400).abs() <= 14 * 3600);
   }
}
