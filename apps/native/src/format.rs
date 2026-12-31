const DURATION_UNITS: [(&str, i64); 3] = [("h", 3_600), ("m", 60), ("s", 1)];

/// A short duration such as "1m 12s": its two largest units, narrow.
pub fn format_duration(milliseconds: i64) -> String {
    let mut rest = (milliseconds.saturating_add(500)).div_euclid(1000).max(0);
    let mut parts = Vec::new();
    for (unit, size) in DURATION_UNITS {
        let value = rest / size;
        rest -= value * size;
        if value == 0 && !(unit == "s" && parts.is_empty()) {
            continue;
        }
        parts.push(format!("{value}{unit}"));
    }
    parts.truncate(2);
    parts.join(" ")
}

/// A count as `Intl.NumberFormat` writes it compactly: 950, 1.2K, 3.4M.
pub fn compact_number(count: u64) -> String {
    let scaled = |value: f64, unit: &str| {
        let rounded = (value * 10.).round() / 10.;
        if rounded.fract() == 0. {
            format!("{rounded:.0}{unit}")
        } else {
            format!("{rounded:.1}{unit}")
        }
    };
    match count {
        0..1_000 => count.to_string(),
        1_000..999_950 => scaled(count as f64 / 1_000., "K"),
        999_950..999_950_000 => scaled(count as f64 / 1_000_000., "M"),
        _ => scaled(count as f64 / 1_000_000_000., "B"),
    }
}

/// A count of changed lines or files, in at most four characters: 950, 1.2K, 13K, 6.6M.
pub fn compact_count(count: u32) -> String {
    if count < 1_000 {
        return count.to_string();
    }
    let (scaled, unit) = match count {
        ..999_500 => (f64::from(count) / 1e3, "K"),
        999_500..999_500_000 => (f64::from(count) / 1e6, "M"),
        _ => (f64::from(count) / 1e9, "B"),
    };
    let rounded = if scaled < 9.95 {
        (scaled * 10.).round() / 10.
    } else {
        scaled.round()
    };
    format!("{rounded}{unit}")
}

/// A count in full, its digits in groups of three: 6,554,549.
pub fn grouped_number(count: u32, separator: &str) -> String {
    let digits = count.to_string();
    let mut grouped = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push_str(separator);
        }
        grouped.push(digit);
    }
    grouped
}

#[cfg(test)]
mod tests {
    use super::{compact_count, compact_number, format_duration, grouped_number};

    #[test]
    fn changed_lines_stay_within_four_characters() {
        for (count, text) in [
            (0, "0"),
            (999, "999"),
            (1_000, "1K"),
            (1_234, "1.2K"),
            (9_960, "10K"),
            (12_345, "12K"),
            (999_499, "999K"),
            (999_500, "1M"),
            (1_421_804, "1.4M"),
            (6_554_549, "6.6M"),
            (999_499_999, "999M"),
            (999_500_000, "1B"),
            (u32::MAX, "4.3B"),
        ] {
            assert_eq!(compact_count(count), text);
        }
    }

    #[test]
    fn a_full_count_groups_its_digits() {
        assert_eq!(grouped_number(999, ","), "999");
        assert_eq!(grouped_number(1_000, ","), "1,000");
        assert_eq!(grouped_number(6_554_549, "."), "6.554.549");
    }

    #[test]
    fn a_count_reads_compactly_and_rounds_up_into_the_next_unit() {
        assert_eq!(compact_number(950), "950");
        assert_eq!(compact_number(1_000), "1K");
        assert_eq!(compact_number(1_234), "1.2K");
        assert_eq!(compact_number(200_000), "200K");
        assert_eq!(compact_number(999_960), "1M");
        assert_eq!(compact_number(3_400_000), "3.4M");
    }

    #[test]
    fn a_duration_shows_its_two_largest_units() {
        assert_eq!(format_duration(0), "0s");
        assert_eq!(format_duration(45_000), "45s");
        assert_eq!(format_duration(125_000), "2m 5s");
        assert_eq!(format_duration(120_000), "2m");
        assert_eq!(format_duration(3_725_000), "1h 2m");
        assert_eq!(format_duration(3_605_000), "1h 5s");
    }

    #[test]
    fn a_duration_rounds_to_the_second_and_never_goes_below_zero() {
        assert_eq!(format_duration(1_499), "1s");
        assert_eq!(format_duration(1_500), "2s");
        assert_eq!(format_duration(-4_000), "0s");
    }
}
