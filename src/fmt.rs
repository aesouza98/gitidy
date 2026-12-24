use std::path::Path;
use std::time::{Duration, SystemTime};

// byte count with binary units
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

// short age: now, 5m, 3h, 2d, 4mo
pub fn relative_age(age: Duration) -> String {
    let secs = age.as_secs();
    if secs < 60 {
        "now".to_string()
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        let days = secs / 86_400;
        if days < 60 {
            format!("{days}d")
        } else {
            format!("{}mo", days / 30)
        }
    }
}

// local time with age
pub fn format_updated(time: Option<SystemTime>, now: SystemTime) -> String {
    let Some(time) = time else {
        return "-".to_string();
    };
    let Ok(timestamp) = jiff::Timestamp::try_from(time) else {
        return "-".to_string();
    };
    let local = timestamp
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .strftime("%Y-%m-%d %H:%M")
        .to_string();
    let age = now.duration_since(time).unwrap_or_default();
    format!("{local} ({})", relative_age(age))
}

// path with home as ~
pub fn shorten_path(path: &Path, home: Option<&Path>) -> String {
    if let Some(rest) = home.and_then(|h| path.strip_prefix(h).ok()) {
        if rest.as_os_str().is_empty() {
            return "~".to_string();
        }
        return format!("~/{}", rest.display());
    }
    path.display().to_string()
}

// cut text at the end with an ellipsis
pub fn truncate_end(text: &str, width: usize) -> String {
    let count = text.chars().count();
    if count <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let kept: String = text.chars().take(width - 1).collect();
    format!("{kept}…")
}

// cut text in the middle with an ellipsis
pub fn truncate_middle(text: &str, width: usize) -> String {
    let count = text.chars().count();
    if count <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let left = (width - 1) / 2;
    let right = width - 1 - left;
    let head: String = text.chars().take(left).collect();
    let tail: String = text.chars().skip(count - right).collect();
    format!("{head}…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_size_units() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(human_size(3 * 1024 * 1024 * 1024), "3.0 GB");
    }

    #[test]
    fn relative_age_steps() {
        assert_eq!(relative_age(Duration::from_secs(30)), "now");
        assert_eq!(relative_age(Duration::from_secs(5 * 60)), "5m");
        assert_eq!(relative_age(Duration::from_secs(3 * 3600)), "3h");
        assert_eq!(relative_age(Duration::from_secs(2 * 86_400)), "2d");
        assert_eq!(relative_age(Duration::from_secs(90 * 86_400)), "3mo");
    }

    #[test]
    fn truncate_keeps_width() {
        assert_eq!(truncate_end("abcdef", 4), "abc…");
        assert_eq!(truncate_middle("abcdefghij", 5), "ab…ij");
        assert_eq!(truncate_middle("abc", 5), "abc");
    }
}
