use std::fmt;

use croner::Cron;
use croner::parser::{CronParser, Seconds};
use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};
use serde::de::{self, Deserialize, Deserializer};
use serde::{Serialize, Serializer};

#[derive(Clone)]
pub struct Schedule {
    expr: Box<str>,
    cron: Cron,
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("invalid cron expression `{expr}`: {reason}")]
pub struct InvalidSchedule {
    expr: String,
    reason: String,
}

impl Schedule {
    pub fn parse(expr: &str) -> Result<Self, InvalidSchedule> {
        let expr = expr.trim();
        CronParser::builder()
            .seconds(Seconds::Disallowed)
            .build()
            .parse(expr)
            .map(|cron| Self {
                expr: expr.into(),
                cron,
            })
            .map_err(|error| InvalidSchedule {
                expr: expr.to_owned(),
                reason: error.to_string(),
            })
    }

    pub fn as_str(&self) -> &str {
        &self.expr
    }

    pub fn next_after(&self, after: &ZonedDateTime) -> Option<ZonedDateTime> {
        self.cron.find_next_occurrence(after, false).ok()
    }
}

impl fmt::Display for Schedule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.expr)
    }
}

impl fmt::Debug for Schedule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Schedule({})", self.expr)
    }
}

impl Serialize for Schedule {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.expr)
    }
}

impl<'de> Deserialize<'de> for Schedule {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let expr = String::deserialize(deserializer)?;
        Self::parse(&expr).map_err(de::Error::custom)
    }
}

#[derive(Clone)]
pub struct Timezone {
    name: Box<str>,
    tz: TimeZone,
}

impl Timezone {
    pub fn get(name: &str) -> Result<Self, jiff::Error> {
        let name = name.trim();
        TimeZone::get(name).map(|tz| Self {
            name: name.into(),
            tz,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn tz(&self) -> &TimeZone {
        &self.tz
    }

    pub fn now(&self) -> ZonedDateTime {
        self.at(Timestamp::now())
    }

    pub fn at(&self, timestamp: Timestamp) -> ZonedDateTime {
        timestamp.to_zoned_datetime(self.tz.clone())
    }
}

impl Default for Timezone {
    fn default() -> Self {
        Self {
            name: "UTC".into(),
            tz: TimeZone::UTC,
        }
    }
}

impl fmt::Debug for Timezone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Timezone({})", self.name)
    }
}

impl fmt::Display for Timezone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)
    }
}

impl<'de> Deserialize<'de> for Timezone {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        Self::get(&name).map_err(|_| de::Error::custom(format!("unknown IANA time zone `{name}`")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(text: &str) -> Timestamp {
        text.parse().expect("valid timestamp")
    }

    #[test]
    fn next_fire_follows_the_configured_zone_across_dst() {
        let daily = Schedule::parse("30 2 * * *").expect("valid schedule");
        let rome = Timezone::get("Europe/Rome").expect("bundled zone");

        let spring = daily
            .next_after(&rome.at(utc("2026-03-28T11:00:00Z")))
            .expect("next fire");
        assert_eq!(spring.to_string(), "2026-03-29T03:00:00+02:00[Europe/Rome]");

        let autumn = daily
            .next_after(&rome.at(utc("2026-10-24T10:00:00Z")))
            .expect("next fire");
        assert_eq!(autumn.to_string(), "2026-10-25T02:30:00+02:00[Europe/Rome]");
        let after_autumn = daily.next_after(&autumn).expect("next fire");
        assert_eq!(
            after_autumn.to_string(),
            "2026-10-26T02:30:00+01:00[Europe/Rome]"
        );
    }
}
