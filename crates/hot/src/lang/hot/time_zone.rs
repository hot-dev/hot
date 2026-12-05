//! Hot's time zone provider.
//!
//! `timezone_provider` 0.2.6 answers "which instants read as this wall
//! time?" from a week-of-month figure that is off by one on the 7th,
//! 14th, 21st and 28th. On those days, near a daylight-saving change,
//! it reports the wrong offset, misses the second reading of a repeated
//! hour, or misses a skipped one. Its answer to "what is the offset at
//! this instant?" works from exact transition instants and is right.
//!
//! This provider answers the first question from the second: a wall
//! time reads as an instant when the zone's offset at that instant
//! gives the wall time back. Everything else goes straight to the
//! compiled data.
//!
//! `temporal_rs` is built without its `compiled_data` feature so that
//! each call has to name a provider, and this is the only one Hot has.

use std::borrow::Cow;
use std::sync::LazyLock;

use timezone_provider::TimeZoneProviderError;
use timezone_provider::epoch_nanoseconds::EpochNanoseconds;
use timezone_provider::provider::{
    CandidateEpochNanoseconds, EpochNanosecondsAndOffset, GapEntryOffsets, IsoDateTime, TimeZoneId,
    TimeZoneProvider, TransitionDirection, UtcOffsetSeconds,
};
use timezone_provider::tzif::CompiledTzdbProvider;

type ProviderResult<T> = Result<T, TimeZoneProviderError>;

const NS_PER_SECOND: i128 = 1_000_000_000;
const SECONDS_PER_DAY: i128 = 86_400;

/// The provider every `temporal_rs` call in Hot uses.
pub(crate) static TZ: LazyLock<HotTimeZoneProvider> = LazyLock::new(HotTimeZoneProvider::default);

#[derive(Default)]
pub(crate) struct HotTimeZoneProvider {
    compiled: CompiledTzdbProvider,
}

impl HotTimeZoneProvider {
    fn offset_at(&self, id: TimeZoneId, epoch_seconds: i128) -> ProviderResult<UtcOffsetSeconds> {
        self.compiled
            .transition_nanoseconds_for_utc_epoch_nanoseconds(id, epoch_seconds * NS_PER_SECOND)
    }

    /// The first second at which the offset is no longer `before`,
    /// given that it is `before` at `low` and something else at `high`.
    fn offset_change_between(
        &self,
        id: TimeZoneId,
        before: UtcOffsetSeconds,
        mut low: i128,
        mut high: i128,
    ) -> ProviderResult<i128> {
        while high - low > 1 {
            let middle = low + (high - low) / 2;
            if self.offset_at(id, middle)? == before {
                low = middle;
            } else {
                high = middle;
            }
        }
        Ok(high)
    }
}

impl TimeZoneProvider for HotTimeZoneProvider {
    fn get(&self, ident: &[u8]) -> ProviderResult<TimeZoneId> {
        self.compiled.get(ident)
    }

    fn identifier(&self, id: TimeZoneId) -> ProviderResult<Cow<'_, str>> {
        self.compiled.identifier(id)
    }

    fn canonicalized(&self, id: TimeZoneId) -> ProviderResult<TimeZoneId> {
        self.compiled.canonicalized(id)
    }

    fn candidate_nanoseconds_for_local_epoch_nanoseconds(
        &self,
        id: TimeZoneId,
        local_datetime: IsoDateTime,
    ) -> ProviderResult<CandidateEpochNanoseconds> {
        let compiled = self
            .compiled
            .candidate_nanoseconds_for_local_epoch_nanoseconds(id, local_datetime)?;
        let local_ns = local_datetime.as_nanoseconds().0;
        let local_seconds = local_ns.div_euclid(NS_PER_SECOND);

        // The offsets a day either side bracket the wall time: no zone
        // is more than a day from UTC. The compiled answer adds its own
        // offsets, which covers a zone that changed twice in that span.
        let day_before = local_seconds - SECONDS_PER_DAY;
        let day_after = local_seconds + SECONDS_PER_DAY + 1;
        let before = self.offset_at(id, day_before)?;
        let after = self.offset_at(id, day_after)?;
        let mut offsets = vec![before, after];
        offsets.extend(compiled.as_slice().iter().map(|candidate| candidate.offset));

        let mut readings: Vec<EpochNanosecondsAndOffset> = Vec::with_capacity(2);
        for offset in offsets {
            if readings.iter().any(|reading| reading.offset == offset) {
                continue;
            }
            let ns = local_ns - i128::from(offset.0) * NS_PER_SECOND;
            let at_instant = self
                .compiled
                .transition_nanoseconds_for_utc_epoch_nanoseconds(id, ns)?;
            if at_instant == offset {
                readings.push(EpochNanosecondsAndOffset {
                    ns: EpochNanoseconds(ns),
                    offset,
                });
            }
        }
        readings.sort_by_key(|reading| reading.ns.0);

        Ok(match readings.as_slice() {
            [] if before == after => compiled,
            [] => {
                let change = self.offset_change_between(id, before, day_before, day_after)?;
                CandidateEpochNanoseconds::Zero(GapEntryOffsets {
                    offset_before: before,
                    offset_after: after,
                    transition_epoch: EpochNanoseconds(change * NS_PER_SECOND),
                })
            }
            [only] => CandidateEpochNanoseconds::One(*only),
            [first, .., last] => CandidateEpochNanoseconds::Two([*first, *last]),
        })
    }

    fn transition_nanoseconds_for_utc_epoch_nanoseconds(
        &self,
        id: TimeZoneId,
        epoch_nanoseconds: i128,
    ) -> ProviderResult<UtcOffsetSeconds> {
        self.compiled
            .transition_nanoseconds_for_utc_epoch_nanoseconds(id, epoch_nanoseconds)
    }

    fn get_time_zone_transition(
        &self,
        id: TimeZoneId,
        epoch_nanoseconds: i128,
        direction: TransitionDirection,
    ) -> ProviderResult<Option<EpochNanoseconds>> {
        self.compiled
            .get_time_zone_transition(id, epoch_nanoseconds, direction)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Datelike, NaiveDate, Timelike, Weekday};

    const HOUR: i64 = 3_600;
    const DAY: i64 = 86_400;

    /// Midnight UTC, in epoch seconds, of the `nth` Sunday of a month.
    fn nth_sunday(year: i32, month: u32, nth: u8) -> i64 {
        NaiveDate::from_weekday_of_month_opt(year, month, Weekday::Sun, nth)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp()
    }

    fn last_sunday(year: i32, month: u32) -> i64 {
        (1..=5)
            .rev()
            .find_map(|nth| NaiveDate::from_weekday_of_month_opt(year, month, Weekday::Sun, nth))
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp()
    }

    /// A zone's rule, written out by hand: the check must not lean on
    /// the data it checks.
    struct Rule {
        zone: &'static str,
        standard: i64,
        daylight: i64,
        /// The instants daylight time starts and ends in a year.
        change: fn(year: i32, standard: i64, daylight: i64) -> (i64, i64),
    }

    /// Second Sunday of March and first Sunday of November, 02:00 local.
    fn us(year: i32, standard: i64, daylight: i64) -> (i64, i64) {
        (
            nth_sunday(year, 3, 2) + 2 * HOUR - standard,
            nth_sunday(year, 11, 1) + 2 * HOUR - daylight,
        )
    }

    /// Last Sunday of March and of October, 01:00 UTC.
    fn eu(year: i32, _: i64, _: i64) -> (i64, i64) {
        (last_sunday(year, 3) + HOUR, last_sunday(year, 10) + HOUR)
    }

    /// First Sunday of October, 02:00 standard, to the first Sunday of
    /// April, 03:00 daylight.
    fn sydney(year: i32, standard: i64, daylight: i64) -> (i64, i64) {
        (
            nth_sunday(year, 10, 1) + 2 * HOUR - standard,
            nth_sunday(year, 4, 1) + 3 * HOUR - daylight,
        )
    }

    const RULES: [Rule; 5] = [
        Rule {
            zone: "America/New_York",
            standard: -5 * HOUR,
            daylight: -4 * HOUR,
            change: us,
        },
        Rule {
            zone: "America/Los_Angeles",
            standard: -8 * HOUR,
            daylight: -7 * HOUR,
            change: us,
        },
        Rule {
            zone: "Europe/London",
            standard: 0,
            daylight: HOUR,
            change: eu,
        },
        Rule {
            zone: "Europe/Berlin",
            standard: HOUR,
            daylight: 2 * HOUR,
            change: eu,
        },
        Rule {
            zone: "Australia/Sydney",
            standard: 10 * HOUR,
            daylight: 11 * HOUR,
            change: sydney,
        },
    ];

    impl Rule {
        fn changes(&self, year: i32) -> (i64, i64) {
            (self.change)(year, self.standard, self.daylight)
        }

        fn offset_at(&self, instant: i64) -> i64 {
            let year = DateTime::from_timestamp(instant, 0).unwrap().year();
            let (start, end) = self.changes(year);
            let daylight = if start < end {
                (start..end).contains(&instant)
            } else {
                !(end..start).contains(&instant)
            };
            if daylight {
                self.daylight
            } else {
                self.standard
            }
        }

        /// The instants that read as this wall time, earliest first.
        fn readings(&self, wall: i64) -> Vec<(i64, i64)> {
            let mut readings: Vec<(i64, i64)> = [self.daylight, self.standard]
                .into_iter()
                .filter(|offset| self.offset_at(wall - offset) == *offset)
                .map(|offset| (wall - offset, offset))
                .collect();
            readings.sort();
            readings
        }

        /// The change within a day of this wall time.
        fn change_near(&self, wall: i64) -> i64 {
            let year = DateTime::from_timestamp(wall, 0).unwrap().year();
            let (start, end) = self.changes(year);
            [start, end]
                .into_iter()
                .find(|change| (change - wall).abs() < DAY)
                .unwrap()
        }
    }

    fn wall_time(seconds: i64) -> IsoDateTime {
        let at = DateTime::from_timestamp(seconds, 0).unwrap().naive_utc();
        IsoDateTime {
            year: at.year(),
            month: at.month() as u8,
            day: at.day() as u8,
            hour: at.hour() as u8,
            minute: at.minute() as u8,
            second: at.second() as u8,
            millisecond: 0,
            microsecond: 0,
            nanosecond: 0,
        }
    }

    fn at_utc(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> i64 {
        NaiveDate::from_ymd_opt(year, month, day)
            .unwrap()
            .and_hms_opt(hour, minute, 0)
            .unwrap()
            .and_utc()
            .timestamp()
    }

    fn candidates(zone: &str, wall: i64) -> CandidateEpochNanoseconds {
        let id = TZ.get(zone.as_bytes()).unwrap();
        TZ.candidate_nanoseconds_for_local_epoch_nanoseconds(id, wall_time(wall))
            .unwrap()
    }

    fn readings(candidates: &CandidateEpochNanoseconds) -> Vec<(i64, i64)> {
        candidates
            .as_slice()
            .iter()
            .map(|reading| ((reading.ns.0 / NS_PER_SECOND) as i64, reading.offset.0))
            .collect()
    }

    /// Every quarter past and quarter to the hour for seventeen years,
    /// which puts each day of the month on each weekday, against the
    /// rules written out above: the offset at the instant, and the
    /// instants a wall time reads as.
    #[test]
    fn wall_times_and_instants_follow_the_zone_rules() {
        let from = at_utc(2024, 1, 1, 0, 15);
        let to = at_utc(2041, 1, 1, 0, 0);
        for rule in &RULES {
            let id = TZ.get(rule.zone.as_bytes()).unwrap();
            let (mut gaps, mut repeats) = (0, 0);
            for seconds in (from..to).step_by(1_800) {
                let offset = TZ
                    .transition_nanoseconds_for_utc_epoch_nanoseconds(
                        id,
                        i128::from(seconds) * NS_PER_SECOND,
                    )
                    .unwrap();
                assert_eq!(
                    offset.0,
                    rule.offset_at(seconds),
                    "{} offset at instant {seconds}",
                    rule.zone
                );

                let expected = rule.readings(seconds);
                let found = candidates(rule.zone, seconds);
                assert_eq!(
                    readings(&found),
                    expected,
                    "{} wall time {:?}",
                    rule.zone,
                    wall_time(seconds)
                );
                match found {
                    CandidateEpochNanoseconds::Zero(gap) => {
                        gaps += 1;
                        assert_eq!(gap.offset_before.0, rule.standard, "{}", rule.zone);
                        assert_eq!(gap.offset_after.0, rule.daylight, "{}", rule.zone);
                        assert_eq!(
                            gap.transition_epoch.0,
                            i128::from(rule.change_near(seconds)) * NS_PER_SECOND,
                            "{} gap at {:?}",
                            rule.zone,
                            wall_time(seconds)
                        );
                    }
                    CandidateEpochNanoseconds::Two(_) => repeats += 1,
                    CandidateEpochNanoseconds::One(_) => {}
                }
            }
            // Two wall times in each year's skipped hour, two in its
            // repeated one.
            assert_eq!((gaps, repeats), (34, 34), "{}", rule.zone);
        }
    }

    /// The days the compiled data got wrong: the 7th, 14th, 21st and
    /// 28th, near a change.
    #[test]
    fn the_days_the_compiled_data_got_wrong() {
        // 7 March 2028 is the Tuesday before the change on the 12th.
        assert_eq!(
            readings(&candidates("America/New_York", at_utc(2028, 3, 7, 9, 0))),
            vec![(at_utc(2028, 3, 7, 14, 0), -5 * HOUR)]
        );
        // 7 November 2027 is the day the clocks go back: 01:30 twice.
        assert_eq!(
            readings(&candidates("America/New_York", at_utc(2027, 11, 7, 1, 30))),
            vec![
                (at_utc(2027, 11, 7, 5, 30), -4 * HOUR),
                (at_utc(2027, 11, 7, 6, 30), -5 * HOUR),
            ]
        );
        // 14 March 2027 is the day they go forward: 02:30 never.
        assert!(candidates("America/New_York", at_utc(2027, 3, 14, 2, 30)).is_empty());
        // 28 March 2027 is the last Sunday of March.
        assert_eq!(
            readings(&candidates("Europe/London", at_utc(2027, 3, 28, 12, 0))),
            vec![(at_utc(2027, 3, 28, 11, 0), HOUR)]
        );
    }

    /// A canary. When this fails, `timezone_provider` has the fix
    /// (boa-dev/temporal#761) and this provider may have had its day:
    /// check the skipped-hour instant too before removing it.
    #[test]
    fn the_compiled_data_is_still_wrong() {
        let id = TZ.get(b"America/New_York").unwrap();
        let compiled = TZ
            .compiled
            .candidate_nanoseconds_for_local_epoch_nanoseconds(
                id,
                wall_time(at_utc(2028, 3, 7, 9, 0)),
            )
            .unwrap();
        assert_eq!(
            readings(&compiled),
            vec![(at_utc(2028, 3, 7, 13, 0), -4 * HOUR)],
            "timezone_provider reads 7 March 2028 correctly now"
        );

        // 12 March 2028, 02:30: skipped. The change is at 07:00 UTC.
        let skipped = TZ
            .compiled
            .candidate_nanoseconds_for_local_epoch_nanoseconds(
                id,
                wall_time(at_utc(2028, 3, 12, 2, 30)),
            )
            .unwrap();
        let CandidateEpochNanoseconds::Zero(gap) = skipped else {
            panic!("02:30 on 12 March 2028 was skipped: {skipped:?}");
        };
        assert_ne!(
            gap.transition_epoch.0,
            i128::from(at_utc(2028, 3, 12, 7, 0)) * NS_PER_SECOND,
            "timezone_provider gives the instant of a skipped hour's change now"
        );
    }

    /// Before 2007 the compiled data reads a table, not a rule.
    #[test]
    fn wall_times_from_the_transition_table() {
        // 1987: first Sunday of April to the last Sunday of October.
        let gap = candidates("America/New_York", at_utc(1987, 4, 5, 2, 30));
        let CandidateEpochNanoseconds::Zero(gap) = gap else {
            panic!("02:30 on 5 April 1987 was skipped: {gap:?}");
        };
        assert_eq!(
            gap.transition_epoch.0,
            i128::from(at_utc(1987, 4, 5, 7, 0)) * NS_PER_SECOND
        );
        assert_eq!(
            readings(&candidates("America/New_York", at_utc(1987, 10, 25, 1, 30))),
            vec![
                (at_utc(1987, 10, 25, 5, 30), -4 * HOUR),
                (at_utc(1987, 10, 25, 6, 30), -5 * HOUR),
            ]
        );
    }

    /// Samoa skipped 30 December 2011 whole.
    #[test]
    fn a_skipped_day() {
        let gap = candidates("Pacific/Apia", at_utc(2011, 12, 30, 12, 0));
        let CandidateEpochNanoseconds::Zero(gap) = gap else {
            panic!("30 December 2011 was skipped: {gap:?}");
        };
        assert_eq!(gap.offset_after.0 - gap.offset_before.0, DAY);
        assert_eq!(
            gap.transition_epoch.0,
            i128::from(at_utc(2011, 12, 30, 10, 0)) * NS_PER_SECOND
        );
        assert_eq!(
            readings(&candidates("Pacific/Apia", at_utc(2011, 12, 31, 12, 0))).len(),
            1
        );
    }
}
