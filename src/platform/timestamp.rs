//! Shared timestamp parsing, instant ordering, and wire-format precision.

use std::borrow::Cow;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

// Preserve the supported epoch range, including signed years in payout output.
const MIN_EPOCH_SECOND: i64 = -8_334_601_228_800;
const MAX_EPOCH_SECOND: i64 = 8_210_266_876_799;

/// An instant with explicit leap-second representation. Epoch seconds exclude
/// leap seconds; nanoseconds in 1_000_000_000..2_000_000_000 represent second 60
/// after second 59. Field order preserves comparison before epoch truncation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Timestamp {
    unix_seconds: i64,
    nanosecond: u32,
}

impl Timestamp {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        // The wire contract permits T/t/space, whereas time accepts any byte.
        if !matches!(raw.as_bytes().get(10), Some(b'T' | b't' | b' ')) {
            return None;
        }
        let suffix = raw.get(19..)?;
        let leap_second = raw.get(17..19) == Some("60");
        let mut input = if suffix.contains('−') {
            // Preserve the accepted U+2212 offset sign, only in the suffix.
            Cow::Owned(format!("{}{}", raw.get(..19)?, suffix.replace('−', "-")))
        } else {
            Cow::Borrowed(raw)
        };
        if leap_second {
            // time clamps leap seconds and restricts their dates. Parse second
            // 59 instead and retain the leap marker and exact fractional part.
            input.to_mut().replace_range(17..19, "59");
        }
        let parsed = OffsetDateTime::parse(&input, &Rfc3339).ok()?;
        Some(Self {
            unix_seconds: parsed.unix_timestamp(),
            nanosecond: parsed.nanosecond() + if leap_second { 1_000_000_000 } else { 0 },
        })
    }

    pub(crate) fn unix_timestamp(self) -> i64 {
        self.unix_seconds
    }

    pub(crate) fn format_utc_auto(self) -> String {
        self.format_utc(false)
    }

    pub(crate) fn format_utc_millis(self) -> String {
        self.format_utc(true)
    }

    fn format_utc(self, fixed_millis: bool) -> String {
        // All constructors validate this range before constructing Timestamp.
        let utc = OffsetDateTime::from_unix_timestamp(self.unix_seconds)
            .expect("validated timestamp remains representable in UTC");
        let second = utc.second() + u8::from(self.nanosecond >= 1_000_000_000);
        let nanos = self.nanosecond % 1_000_000_000;
        let mut output = format!(
            "{}T{:02}:{:02}:{second:02}",
            utc.date(),
            utc.hour(),
            utc.minute(),
        );
        if fixed_millis {
            output.push_str(&format!(".{:03}", nanos / 1_000_000));
        } else if nanos != 0 {
            if nanos.is_multiple_of(1_000_000) {
                output.push_str(&format!(".{:03}", nanos / 1_000_000));
            } else if nanos.is_multiple_of(1_000) {
                output.push_str(&format!(".{:06}", nanos / 1_000));
            } else {
                output.push_str(&format!(".{nanos:09}"));
            }
        }
        output.push('Z');
        output
    }
}

/// Format Unix milliseconds as UTC within RFC 3339's four-digit year range.
pub(crate) fn format_epoch_millis_rfc3339(epoch_millis: i64) -> Option<String> {
    let utc =
        OffsetDateTime::from_unix_timestamp_nanos(i128::from(epoch_millis) * 1_000_000).ok()?;
    if !(0..=9999).contains(&utc.year()) {
        return None;
    }
    Some(
        Timestamp {
            unix_seconds: utc.unix_timestamp(),
            nanosecond: utc.nanosecond(),
        }
        .format_utc_auto(),
    )
}

pub(crate) fn format_epoch_seconds(epoch_second: i64) -> Option<String> {
    if !(MIN_EPOCH_SECOND..=MAX_EPOCH_SECOND).contains(&epoch_second) {
        return None;
    }
    let timestamp = Timestamp {
        unix_seconds: epoch_second,
        nanosecond: 0,
    };
    let mut output = timestamp.format_utc_auto();
    output.pop();
    output.push_str("+00:00");
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_millis_preserve_instants_and_grouped_fractional_precision() {
        for (millis, expected) in [
            (-1000, "1969-12-31T23:59:59Z"),
            (-100, "1969-12-31T23:59:59.900Z"),
            (-1, "1969-12-31T23:59:59.999Z"),
            (0, "1970-01-01T00:00:00Z"),
            (1, "1970-01-01T00:00:00.001Z"),
            (100, "1970-01-01T00:00:00.100Z"),
            (1000, "1970-01-01T00:00:01Z"),
            (1_776_248_551_123, "2026-04-15T10:22:31.123Z"),
        ] {
            assert_eq!(
                format_epoch_millis_rfc3339(millis).as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn epoch_millis_reject_dates_outside_the_rfc3339_year_range() {
        for (millis, expected) in [
            (-62_167_219_200_000, "0000-01-01T00:00:00Z"),
            (253_402_300_799_999, "9999-12-31T23:59:59.999Z"),
        ] {
            let actual = format_epoch_millis_rfc3339(millis).unwrap();
            assert_eq!(actual, expected);
            assert!(OffsetDateTime::parse(&actual, &Rfc3339).is_ok());
        }
        for millis in [i64::MIN, -62_167_219_200_001, 253_402_300_800_000, i64::MAX] {
            assert!(format_epoch_millis_rfc3339(millis).is_none(), "{millis}");
        }
    }

    #[test]
    fn parser_preserves_accepted_separators_offsets_and_precision() {
        for raw in [
            "2024-02-29T12:34:56.123456789987+02:30",
            "2024-02-29t12:34:56.123456789987+02:30",
            "2024-02-29 12:34:56.123456789987+02:30",
            "2024-02-29T10:04:56.123456789z",
            "2024-02-29T07:34:56.123456789−02:30",
        ] {
            assert_eq!(
                Timestamp::parse(raw).unwrap().format_utc_auto(),
                "2024-02-29T10:04:56.123456789Z",
                "{raw}"
            );
        }
        assert_eq!(
            Timestamp::parse("1970-01-01T00:00:00-00:00")
                .unwrap()
                .unix_timestamp(),
            0
        );
    }

    #[test]
    fn parser_rejects_malformed_or_incomplete_input_without_panicking() {
        for raw in [
            "",
            "2024-02-29",
            "2024-02-29T12:34:56",
            "2024-02-29X12:34:56Z",
            "2024-02-29\n12:34:56Z",
            "2024-2-29T12:34:56Z",
            "2023-02-29T12:34:56Z",
            "2024-04-31T12:34:56Z",
            "2024-02-29T24:00:00Z",
            "2024-02-29T12:60:00Z",
            "2024-02-29T12:34:61Z",
            "2024-02-29T12:34:56.Z",
            "2024-02-29T12:34:56,1Z",
            "2024-02-29T12:34:56+24:00",
            "2024-02-29T12:34:56+00:60",
            "2024-02-29T12:34:56+0230",
            "2024-02-29T12:34:56Z ",
            " 2024-02-29T12:34:56Z",
            "2024-02-29T12:34:56Zjunk",
            "éééééTéééé60−00:00",
        ] {
            assert!(Timestamp::parse(raw).is_none(), "{raw:?}");
        }
    }

    #[test]
    fn utc_fractional_output_uses_groups_and_fixed_millisecond_truncation() {
        for (fraction, auto, millis) in [
            ("", "", ".000"),
            (".1", ".100", ".100"),
            (".0001", ".000100", ".000"),
            (".1234567899", ".123456789", ".123"),
            (".000000001", ".000000001", ".000"),
        ] {
            let timestamp =
                Timestamp::parse(&format!("2024-01-01T01:00:00{fraction}+01:00")).unwrap();
            assert_eq!(
                timestamp.format_utc_auto(),
                format!("2024-01-01T00:00:00{auto}Z")
            );
            assert_eq!(
                timestamp.format_utc_millis(),
                format!("2024-01-01T00:00:00{millis}Z")
            );
        }
    }

    #[test]
    fn ordering_and_epoch_conversion_preserve_subseconds_and_leap_seconds() {
        let before = Timestamp::parse("2016-12-31T23:59:59.999999999Z").unwrap();
        let leap = Timestamp::parse("2017-01-01T01:29:60.125+01:30").unwrap();
        let after = Timestamp::parse("2017-01-01T00:00:00Z").unwrap();
        assert!(before < leap && leap < after);
        assert_eq!(leap.unix_timestamp(), 1_483_228_799);
        assert_eq!(leap.format_utc_auto(), "2016-12-31T23:59:60.125Z");
        assert_eq!(leap.format_utc_millis(), "2016-12-31T23:59:60.125Z");
        // Existing input accepts second 60 without checking historical leap dates.
        assert_eq!(
            Timestamp::parse("2024-01-02T12:34:60.5+02:30")
                .unwrap()
                .format_utc_auto(),
            "2024-01-02T10:04:60.500Z"
        );
        assert_eq!(
            Timestamp::parse("1969-12-31T23:59:59.999999999Z")
                .unwrap()
                .unix_timestamp(),
            -1
        );
    }

    #[test]
    fn utc_year_boundaries_and_payout_epoch_range_are_preserved() {
        assert_eq!(
            Timestamp::parse("0000-01-01T00:00:00+23:59")
                .unwrap()
                .format_utc_auto(),
            "-0001-12-31T00:01:00Z"
        );
        assert_eq!(
            Timestamp::parse("9999-12-31T23:59:59-23:59")
                .unwrap()
                .format_utc_auto(),
            "+10000-01-01T23:58:59Z"
        );
        for (epoch, expected) in [
            (0, "1970-01-01T00:00:00+00:00"),
            (-1, "1969-12-31T23:59:59+00:00"),
            (MIN_EPOCH_SECOND, "-262143-01-01T00:00:00+00:00"),
            (MAX_EPOCH_SECOND, "+262142-12-31T23:59:59+00:00"),
        ] {
            assert_eq!(format_epoch_seconds(epoch).as_deref(), Some(expected));
        }
        for epoch in [
            i64::MIN,
            MIN_EPOCH_SECOND - 1,
            MAX_EPOCH_SECOND + 1,
            i64::MAX,
        ] {
            assert!(format_epoch_seconds(epoch).is_none());
        }
    }
}
