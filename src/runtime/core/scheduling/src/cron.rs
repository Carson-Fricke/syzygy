//! Calendar matching for durable scheduled work.
use chrono::{DateTime, Datelike, Local, TimeZone};
use std::collections::BTreeSet;

pub struct Cron([BTreeSet<u32>; 5]);
impl Cron {
    pub fn parse(expression: &str) -> Result<Self, String> {
        let invalid = || String::from("Expected a five-field local-time cron expression.");
        let fields: Vec<_> = expression.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(invalid());
        }
        let mut sets: [BTreeSet<u32>; 5] = Default::default();
        for (i, (lo, hi)) in [(0, 59), (0, 23), (1, 31), (1, 12), (0, 7)]
            .into_iter()
            .enumerate()
        {
            let num = |s: &str| s.parse::<u32>().map_err(|_| invalid());
            for item in fields[i].split(',') {
                let (range, step) = item.split_once('/').unwrap_or((item, "1"));
                let step = num(step)?;
                let (start, end) = if range == "*" {
                    (lo, hi)
                } else if let Some((a, b)) = range.split_once('-') {
                    (num(a)?, num(b)?)
                } else {
                    (
                        num(range)?,
                        if item.contains('/') { hi } else { num(range)? },
                    )
                };
                if step == 0 || start < lo || end > hi || end < start {
                    return Err(invalid());
                }
                sets[i].extend(
                    (start..=end)
                        .step_by(step as usize)
                        .map(|n| if i == 4 { n % 7 } else { n }),
                );
            }
        }
        Ok(Self(sets))
    }
    pub fn next(&self, after: u64) -> Result<u64, String> {
        let start = local(after)?.date_naive();
        let [minutes, hours, days, months, weekdays] = &self.0;
        for date in start.iter_days().take(366 * 8) {
            if !months.contains(&date.month()) {
                continue;
            }
            let day = days.contains(&date.day());
            let weekday = weekdays.contains(&date.weekday().num_days_from_sunday());
            let matches = if days.len() < 31 && weekdays.len() < 7 {
                day || weekday
            } else {
                day && weekday
            };
            if !matches {
                continue;
            }
            for &hour in hours {
                for &minute in minutes {
                    let Some(time) = date.and_hms_opt(hour, minute, 0) else {
                        continue;
                    };
                    if let Some(when) = Local.from_local_datetime(&time).earliest()
                        && let Ok(ms) = u64::try_from(when.timestamp_millis())
                        && ms > after
                    {
                        return Ok(ms);
                    }
                }
            }
        }
        Err(String::from("Cron expression has no upcoming match."))
    }
}

pub fn local(ms: u64) -> Result<DateTime<Local>, String> {
    Local
        .timestamp_millis_opt(ms as i64)
        .single()
        .ok_or_else(|| String::from("invalid time"))
}

#[test]
fn cron_respects_steps_lists_ranges_and_invalid_dates() {
    let ms = |h, m| {
        Local
            .with_ymd_and_hms(2026, 12, 21, h, m, 0)
            .single()
            .unwrap()
            .timestamp_millis() as u64
    };
    assert_eq!(
        Cron::parse("*/15 8,10 * * 1-5")
            .unwrap()
            .next(ms(8, 45))
            .unwrap(),
        ms(10, 0)
    );
    assert!(Cron::parse("0 10 31 2 *").unwrap().next(ms(8, 0)).is_err());
    for bad in ["* *", "*/0 * * * *", "60 * * * *", "* * * * 9"] {
        assert!(Cron::parse(bad).is_err());
    }
}
