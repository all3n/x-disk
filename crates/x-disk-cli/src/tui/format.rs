//! Numbers as the console shows them.

/// A number of bytes, in the unit that keeps it short: `84 MiB`, `1.2 GiB`.
pub(crate) fn bytes(count: u64) -> String {
    let (number, unit) = parts(count);
    format!("{number} {unit}")
}

/// A rate in bytes per second: `12.4 MiB/s`.
pub(crate) fn per_second(rate: f64) -> String {
    let (number, unit) = sized(rate);
    format!("{number} {unit}/s")
}

/// A number of bytes as its number and its unit apart, for the ones shown next to each other
/// under one unit: `23 / 46 GiB`.
pub(crate) fn parts(count: u64) -> (String, &'static str) {
    sized(count as f64)
}

fn sized(mut value: f64) -> (String, &'static str) {
    const KIB: f64 = 1024.0;
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut unit = 0;
    while value >= KIB && unit + 1 < UNITS.len() {
        value /= KIB;
        unit += 1;
    }
    if unit == 0 {
        return (format!("{}", value.max(0.0) as u64), UNITS[0]);
    }
    // One decimal place, and none when it would be a zero.
    let shown = if (value - value.round()).abs() < 0.05 || value >= 100.0 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    };
    (shown, UNITS[unit])
}

/// A count with a comma every three digits: `12,345`.
pub(crate) fn grouped(count: u64) -> String {
    let digits = count.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// A span of time as long as a server's uptime, in the two largest units that say something:
/// `2 天 3 小时`.
pub(crate) fn lasted(ms: u64) -> String {
    let seconds = ms / 1000;
    let parts = [
        (seconds / 86_400, "天"),
        (seconds % 86_400 / 3600, "小时"),
        (seconds % 3600 / 60, "分钟"),
        (seconds % 60, "秒"),
    ];
    let mut named: Vec<String> = parts
        .iter()
        .filter(|(count, _)| *count > 0)
        .take(2)
        .map(|(count, unit)| format!("{count} {unit}"))
        .collect();
    if named.is_empty() {
        named.push("0 秒".to_string());
    }
    named.join(" ")
}

/// A share of one, in percent with one decimal: `3.2%`.
pub(crate) fn percent(share: f64) -> String {
    format!("{:.1}%", share * 100.0)
}

const TALLER: &[u8] = b" .:-=+*#%@";

/// `values` as one line of characters, the last `width` of them, each as dense as its value is
/// of the tallest: a flat line of spaces when nothing was ever counted.
pub(crate) fn spark(values: &[f64], width: usize) -> String {
    let tallest = values.iter().copied().fold(0.0_f64, f64::max);
    let shown = values.len().min(width);
    let mut line = " ".repeat(width - shown);
    for &value in &values[values.len() - shown..] {
        let share = if tallest > 0.0 { value / tallest } else { 0.0 };
        line.push(TALLER[(share * (TALLER.len() - 1) as f64).round() as usize] as char);
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_are_shown_in_the_unit_that_keeps_them_short() {
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(999), "999 B");
        assert_eq!(bytes(84 * 1024), "84 KiB");
        assert_eq!(bytes(512 * 1024 * 1024), "512 MiB");
        assert_eq!(bytes(3_451_306_496), "3.2 GiB");
        assert_eq!(bytes(1 << 40), "1 TiB");
        assert_eq!(per_second(13_000_000.0), "12.4 MiB/s");
    }

    #[test]
    fn counts_carry_a_comma_every_three_digits() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(12_345), "12,345");
        assert_eq!(grouped(1_234_567_890), "1,234,567,890");
    }

    #[test]
    fn a_span_is_shown_in_the_two_largest_units_that_say_something() {
        assert_eq!(lasted(0), "0 秒");
        assert_eq!(lasted(45_000), "45 秒");
        assert_eq!(lasted(1_000 * (86_400 + 3 * 3600 + 5 * 60)), "1 天 3 小时");
        assert_eq!(lasted(1_000 * (3 * 3600 + 5 * 60 + 9)), "3 小时 5 分钟");
        assert_eq!(percent(0.032), "3.2%");
    }

    #[test]
    fn a_line_grows_denser_where_its_values_are_taller() {
        assert_eq!(spark(&[], 10), "          ");
        assert_eq!(spark(&[0.0, 0.0], 4), "    ");
        assert_eq!(spark(&[1.0, 5.0, 2.5], 3), ":@+");
        // More values than room: the latest ones.
        assert_eq!(spark(&[5.0, 1.0, 5.0, 1.0], 2), "@:");
    }
}
