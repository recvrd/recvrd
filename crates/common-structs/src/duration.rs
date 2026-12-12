/// Format whole seconds as `M:SS` or `H:MM:SS`.
pub fn format_duration_secs(total: u64) -> String {
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_whole_seconds() {
        assert_eq!(format_duration_secs(0), "0:00");
        assert_eq!(format_duration_secs(59), "0:59");
        assert_eq!(format_duration_secs(60), "1:00");
        assert_eq!(format_duration_secs(3599), "59:59");
        assert_eq!(format_duration_secs(3600), "1:00:00");
        assert_eq!(format_duration_secs(3723), "1:02:03");
    }
}
