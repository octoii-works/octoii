use jiff::{
    Timestamp,
    tz::{AmbiguousOffset, TimeZone},
};

use super::{GateError, invalid};

const MONTH_NAMES: &[&str] = &[
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const DAY_NAMES: &[&str] = &["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

struct Field {
    bits: u64,
    unrestricted: bool,
}

impl Field {
    fn parse(input: &str, min: u8, max: u8, names: &[&str]) -> Result<Self, GateError> {
        let value = |word: &str| -> Result<u8, GateError> {
            let number = word.parse::<u8>().ok().or_else(|| {
                names
                    .iter()
                    .position(|name| word.eq_ignore_ascii_case(name))
                    .map(|index| min + index as u8)
            });
            number
                .filter(|number| (min..=max).contains(number))
                .ok_or_else(|| invalid("cron value out of range"))
        };
        let mut bits = 0;
        for part in input.split(',') {
            let (range, step) = if let Some((range, step)) = part.split_once('/') {
                let step = step
                    .parse::<u8>()
                    .ok()
                    .filter(|step| *step != 0)
                    .ok_or_else(|| invalid("invalid cron step"))?;
                (range, step)
            } else {
                (part, 1)
            };
            let (first, last) = if range == "*" {
                (min, max)
            } else if let Some((first, last)) = range.split_once('-') {
                (value(first)?, value(last)?)
            } else {
                let number = value(range)?;
                (number, if part.contains('/') { max } else { number })
            };
            if first > last {
                return Err(invalid("invalid cron range"));
            }
            for number in (first..=last).step_by(usize::from(step)) {
                bits |= 1 << number;
            }
        }
        Ok(Self {
            bits,
            unrestricted: input == "*",
        })
    }

    fn contains(&self, value: u8) -> bool {
        self.bits & (1 << value) != 0
    }
}

pub(super) fn next(expression: &str, timezone: &str, after_ms: u64) -> Result<u64, GateError> {
    if expression.len() > 128 || timezone.len() > 80 {
        return Err(invalid("calendar schedule exceeds its budget"));
    }
    let fields: Vec<_> = expression.split_ascii_whitespace().collect();
    let [minute, hour, day, month, weekday] = fields.as_slice() else {
        return Err(invalid("calendar schedules require five cron fields"));
    };
    let minute = Field::parse(minute, 0, 59, &[])?;
    let hour = Field::parse(hour, 0, 23, &[])?;
    let day = Field::parse(day, 1, 31, &[])?;
    let month = Field::parse(month, 1, 12, MONTH_NAMES)?;
    let weekday = Field::parse(weekday, 0, 7, DAY_NAMES)?;
    let (name, data) =
        jiff_tzdb::get(timezone).ok_or_else(|| invalid("unknown calendar time zone"))?;
    let zone =
        TimeZone::tzif(name, data).map_err(|_| invalid("invalid bundled calendar time zone"))?;
    let after_ms = i64::try_from(after_ms).map_err(|_| invalid("calendar time out of range"))?;
    let after =
        Timestamp::from_millisecond(after_ms).map_err(|_| invalid("calendar time out of range"))?;
    let mut date = after.to_zoned(zone.clone()).date();
    // Eight years covers a leap-day recurrence across a non-leap century.
    for _ in 0..=8 * 366 {
        let dow = date.weekday().to_sunday_zero_offset() as u8;
        let weekday_matches = weekday.contains(dow) || (dow == 0 && weekday.contains(7));
        let day_matches = day.contains(date.day() as u8);
        let matches_date = if day.unrestricted || weekday.unrestricted {
            day_matches && weekday_matches
        } else {
            day_matches || weekday_matches
        };
        if month.contains(date.month() as u8) && matches_date {
            for hour in (0..24).filter(|&value| hour.contains(value)) {
                for minute in (0..60).filter(|&value| minute.contains(value)) {
                    let time = zone.to_ambiguous_timestamp(date.at(hour as i8, minute as i8, 0, 0));
                    // Skip nonexistent wall time and run a repeated wall time only once.
                    if matches!(time.offset(), AmbiguousOffset::Gap { .. }) {
                        continue;
                    }
                    let candidate = time
                        .earlier()
                        .map_err(|_| invalid("invalid calendar time"))?
                        .as_millisecond();
                    if candidate > after_ms {
                        return Ok(candidate as u64);
                    }
                }
            }
        }
        date = date
            .tomorrow()
            .map_err(|_| invalid("calendar exceeded supported dates"))?;
    }
    Err(invalid(
        "calendar has no occurrence in the next eight years",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timestamp(text: &str) -> u64 {
        text.parse::<Timestamp>().unwrap().as_millisecond() as u64
    }

    #[test]
    fn timezone_skips_spring_gap_and_runs_repeated_hour_once() {
        let zone = "America/New_York";
        assert_eq!(
            next("30 2 * * *", zone, timestamp("2026-03-08T00:00:00Z")).unwrap(),
            timestamp("2026-03-09T06:30:00Z")
        );
        let first = next("30 1 * * *", zone, timestamp("2026-11-01T00:00:00Z")).unwrap();
        assert_eq!(first, timestamp("2026-11-01T05:30:00Z"));
        assert_eq!(
            next("30 1 * * *", zone, first).unwrap(),
            timestamp("2026-11-02T06:30:00Z")
        );
    }

    #[test]
    fn rejects_zero_steps_and_impossible_calendar() {
        assert!(next("*/0 * * * *", "UTC", 0).is_err());
        assert!(next("0 0 31 Feb *", "UTC", 0).is_err());
        assert_eq!(next("*/15 0 * Jan Thu", "UTC", 0).unwrap(), 900_000);
    }
}
