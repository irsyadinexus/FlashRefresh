use std::time::Duration;

const KIB: f64 = 1024.0;

/// Format a byte count using binary units, e.g. `58.0 GiB`.
pub fn human_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }

    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64 / KIB;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// Group digits with commas, e.g. `62,239,277,056`.
pub fn grouped_u64(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn human_duration(duration: Duration) -> String {
    let total_seconds = duration.as_secs();
    let hours = total_seconds / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let seconds = total_seconds % 60;
    if hours > 0 {
        format!("{hours}h {minutes:02}m {seconds:02}s")
    } else if minutes > 0 {
        format!("{minutes}m {seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

fn rate_bytes_per_second(bytes: u64, elapsed: Duration) -> Option<f64> {
    let seconds = elapsed.as_secs_f64();
    if seconds <= 0.0 || bytes == 0 {
        None
    } else {
        Some(bytes as f64 / seconds)
    }
}

/// Format average throughput, e.g. `31.4 MiB/s`, or `--` before data exists.
pub fn throughput(bytes: u64, elapsed: Duration) -> String {
    match rate_bytes_per_second(bytes, elapsed) {
        Some(rate) => format!("{}/s", human_bytes(rate.round() as u64)),
        None => "--".to_string(),
    }
}

/// Estimate remaining time for `remaining` bytes at the observed byte rate.
pub fn eta(remaining: u64, bytes_done: u64, elapsed: Duration) -> Option<Duration> {
    if remaining == 0 {
        return Some(Duration::ZERO);
    }
    let rate = rate_bytes_per_second(bytes_done, elapsed)?;
    let seconds = remaining as f64 / rate;
    if seconds.is_finite() && seconds >= 0.0 {
        Some(Duration::from_secs_f64(seconds))
    } else {
        None
    }
}

pub fn percent(done: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        (done as f64 / total as f64 * 100.0).clamp(0.0, 100.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_binary_byte_units() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1024), "1.0 KiB");
        assert_eq!(human_bytes(4 * 1024 * 1024), "4.0 MiB");
        assert_eq!(human_bytes(62_239_277_056), "58.0 GiB");
        assert_eq!(human_bytes(2 * 1024_u64.pow(4)), "2.0 TiB");
        assert_eq!(human_bytes(1024_u64.pow(5)), "1024.0 TiB");
    }

    #[test]
    fn groups_digits() {
        assert_eq!(grouped_u64(0), "0");
        assert_eq!(grouped_u64(999), "999");
        assert_eq!(grouped_u64(1000), "1,000");
        assert_eq!(grouped_u64(62_239_277_056), "62,239,277,056");
    }

    #[test]
    fn formats_durations() {
        assert_eq!(human_duration(Duration::from_secs(0)), "0s");
        assert_eq!(human_duration(Duration::from_millis(999)), "0s");
        assert_eq!(human_duration(Duration::from_secs(59)), "59s");
        assert_eq!(human_duration(Duration::from_secs(60)), "1m 00s");
        assert_eq!(human_duration(Duration::from_secs(125)), "2m 05s");
        assert_eq!(human_duration(Duration::from_secs(3661)), "1h 01m 01s");
    }

    #[test]
    fn computes_rates_and_eta() {
        assert_eq!(throughput(0, Duration::from_secs(1)), "--");
        assert_eq!(throughput(1024, Duration::ZERO), "--");
        assert_eq!(
            throughput(2 * 1024 * 1024, Duration::from_secs(2)),
            "1.0 MiB/s"
        );
        assert_eq!(eta(0, 10, Duration::from_secs(1)), Some(Duration::ZERO));
        assert_eq!(eta(100, 0, Duration::from_secs(1)), None);
        assert_eq!(
            eta(100, 50, Duration::from_secs(5)),
            Some(Duration::from_secs(10))
        );
        assert_eq!(percent(25, 100), 25.0);
        assert_eq!(percent(1, 0), 0.0);
        assert_eq!(percent(200, 100), 100.0);
    }
}
