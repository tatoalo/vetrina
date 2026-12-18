use std::fmt;
use std::str::FromStr;

use jiff::ToSpan;
use jiff::civil::Date;
use serde::de::{self, Deserialize, Deserializer};

const MAX_EASTER_OFFSET: i16 = 180;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    from: Bound,
    until: Bound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bound {
    Day { month: i8, day: i8 },
    Easter(i16),
}

impl Window {
    pub fn contains(&self, today: Date) -> bool {
        let year = today.year();
        (year.saturating_sub(1)..=year.saturating_add(1)).any(|anchor| {
            self.dates(anchor)
                .is_some_and(|(start, end)| start <= today && today <= end)
        })
    }

    pub fn occurrence(&self, today: Date) -> Option<(Date, Date)> {
        let year = today.year();
        (year.saturating_sub(1)..=year.saturating_add(2))
            .filter_map(|anchor| self.dates(anchor))
            .filter(|(_, end)| *end >= today)
            .min_by_key(|(start, _)| *start)
    }

    pub fn dates(&self, year: i16) -> Option<(Date, Date)> {
        let start = self.from.on(year)?;
        let end = self.until.on(year)?;
        if end >= start {
            return Some((start, end));
        }
        match (self.from, self.until) {
            (Bound::Day { .. }, Bound::Day { .. }) => {
                Some((start, self.until.on(year.checked_add(1)?)?))
            }
            _ => None,
        }
    }
}

impl Bound {
    fn on(self, year: i16) -> Option<Date> {
        match self {
            Self::Day { month, day } => Date::new(year, month, day)
                .or_else(|_| Date::new(year, month, 28))
                .ok(),
            Self::Easter(offset) => easter(year)?.checked_add(i64::from(offset).days()).ok(),
        }
    }
}

fn easter(year: i16) -> Option<Date> {
    let y = i32::from(year);
    let golden = y % 19;
    let century = y / 100;
    let rest = y % 100;
    let leap_skips = century / 4;
    let leap_left = century % 4;
    let moon_fix = (century + 8) / 25;
    let moon_skip = (century - moon_fix + 1) / 3;
    let epact = (19 * golden + century - leap_skips - moon_skip + 15) % 30;
    let weekday = (32 + 2 * leap_left + 2 * (rest / 4) - epact - rest % 4) % 7;
    let shift = (golden + 11 * epact + 22 * weekday) / 451;
    let n = epact + weekday - 7 * shift + 114;
    Date::new(
        year,
        i8::try_from(n / 31).ok()?,
        i8::try_from(n % 31 + 1).ok()?,
    )
    .ok()
}

impl FromStr for Window {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let (from, until) = text.split_once("..").ok_or_else(|| {
            format!(
                "invalid window `{text}`: expected `from..until`, such as `12-01..01-06` or `easter-14..easter+1`"
            )
        })?;
        let window = Self {
            from: from.parse()?,
            until: until.parse()?,
        };
        if let (Bound::Easter(from), Bound::Easter(until)) = (window.from, window.until)
            && from > until
        {
            return Err(format!("invalid window `{text}`: it ends before it starts"));
        }
        if (2000..2400).all(|year| window.dates(year).is_none()) {
            return Err(format!(
                "invalid window `{text}`: it starts after it ends whatever the date of Easter, so it never opens"
            ));
        }
        Ok(window)
    }
}

impl FromStr for Bound {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let invalid = || {
            format!(
                "invalid date `{text}`: expected a month and day such as `12-01`, or `easter` with an optional offset in days such as `easter-14`"
            )
        };
        if let Some(offset) = text.strip_prefix("easter") {
            let offset: String = offset.chars().filter(|c| !c.is_whitespace()).collect();
            if offset.is_empty() {
                return Ok(Self::Easter(0));
            }
            if !offset.starts_with(['+', '-']) {
                return Err(invalid());
            }
            let offset: i16 = offset.parse().map_err(|_| invalid())?;
            if offset.abs() > MAX_EASTER_OFFSET {
                return Err(format!(
                    "invalid date `{text}`: the offset from Easter must be at most {MAX_EASTER_OFFSET} days"
                ));
            }
            return Ok(Self::Easter(offset));
        }
        let (month, day) = text.split_once('-').ok_or_else(invalid)?;
        let month: i8 = month.trim().parse().map_err(|_| invalid())?;
        let day: i8 = day.trim().parse().map_err(|_| invalid())?;
        Date::new(2000, month, day).map_err(|_| invalid())?;
        Ok(Self::Day { month, day })
    }
}

impl fmt::Display for Window {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}..{}", self.from, self.until)
    }
}

impl fmt::Display for Bound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Day { month, day } => write!(f, "{month:02}-{day:02}"),
            Self::Easter(0) => f.write_str("easter"),
            Self::Easter(offset) => write!(f, "easter{offset:+}"),
        }
    }
}

impl<'de> Deserialize<'de> for Window {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::{Window, easter};

    fn window(text: &str) -> Window {
        text.parse().expect("valid window")
    }

    #[test]
    fn gregorian_easter() {
        for (year, month, day) in [
            (1961, 4, 2),
            (2000, 4, 23),
            (2008, 3, 23),
            (2024, 3, 31),
            (2025, 4, 20),
            (2026, 4, 5),
            (2027, 3, 28),
            (2038, 4, 25),
            (2285, 3, 22),
        ] {
            assert_eq!(easter(year), Some(date(year, month, day)), "{year}");
        }
    }

    #[test]
    fn windows_are_inclusive_and_may_wrap_the_year() {
        let cases = [
            ("12-01..01-06", date(2026, 11, 30), false),
            ("12-01..01-06", date(2026, 12, 1), true),
            ("12-01..01-06", date(2026, 12, 31), true),
            ("12-01..01-06", date(2027, 1, 1), true),
            ("12-01..01-06", date(2027, 1, 6), true),
            ("12-01..01-06", date(2027, 1, 7), false),
            ("12-01..01-06", date(2027, 7, 1), false),
            ("10-15..10-31", date(2026, 10, 31), true),
            ("10-15..10-31", date(2026, 11, 1), false),
            ("easter-14..easter+1", date(2027, 3, 13), false),
            ("easter-14..easter+1", date(2027, 3, 14), true),
            ("easter-14..easter+1", date(2027, 3, 29), true),
            ("easter-14..easter+1", date(2027, 3, 30), false),
            ("easter..easter", date(2026, 4, 5), true),
            ("easter..easter", date(2026, 4, 6), false),
            ("easter..04-10", date(2027, 3, 28), true),
            ("easter..04-10", date(2027, 4, 10), true),
            ("easter..04-10", date(2027, 4, 11), false),
            ("easter..04-10", date(2038, 4, 25), false),
            ("easter..04-10", date(2038, 12, 1), false),
            ("easter-120..easter-100", date(2026, 11, 28), true),
            ("02-29..03-01", date(2027, 2, 28), true),
            ("02-29..03-01", date(2028, 2, 28), false),
            ("02-29..03-01", date(2028, 2, 29), true),
        ];
        for (text, day, inside) in cases {
            assert_eq!(window(text).contains(day), inside, "{text} on {day}");
        }
        assert_eq!(
            window(" easter - 14 .. easter + 1 ").to_string(),
            "easter-14..easter+1"
        );
    }

    #[test]
    fn malformed_windows_are_rejected() {
        for text in [
            "12-01",
            "13-01..01-06",
            "02-30..03-01",
            "12/01..01/06",
            "easter+1..easter-1",
            "easter14..easter+15",
            "easter-400..easter",
            "12-26..easter-47",
            "easter+30..04-01",
            "christmas..01-06",
        ] {
            assert!(text.parse::<Window>().is_err(), "{text}");
        }
    }
}
