//! File name rules shared by the server and the clients.

use time::OffsetDateTime;
use time::macros::format_description;

/// Longest file name in bytes, the same limit most Linux file systems use.
pub const MAX_NAME: usize = 255;

/// Checks that `name` can be stored as a single path component.
pub fn is_valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name != "."
        && name != ".."
        && !name.contains(['/', '\0'])
}

/// Splits a name into stem and extension (the extension includes the dot).
fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(pos) if pos > 0 && name.len() - pos <= 16 => name.split_at(pos),
        _ => (name, ""),
    }
}

fn truncate(text: &str, max: usize) -> &str {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Builds the name of a conflict copy, for example
/// `report (conflict laptop 2026-01-31 10-15-00).txt`.
/// `attempt` adds a counter when that name is taken as well.
pub fn conflict_name(name: &str, device: &str, now: OffsetDateTime, attempt: u32) -> String {
    let format = format_description!("[year]-[month]-[day] [hour]-[minute]-[second]");
    let when = now.format(&format).unwrap_or_default();
    let device: String = device
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .take(32)
        .collect();
    let counter = if attempt == 0 { String::new() } else { format!(" {}", attempt + 1) };
    let (stem, ext) = split_ext(name);
    let suffix = format!(" (conflict {device} {when}{counter}){ext}");
    format!("{}{}", truncate(stem, MAX_NAME.saturating_sub(suffix.len())), suffix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_names() {
        assert!(is_valid("a.txt"));
        assert!(is_valid("zażółć gęślą"));
        for bad in ["", ".", "..", "a/b", "a\0b"] {
            assert!(!is_valid(bad), "{bad:?}");
        }
        assert!(!is_valid(&"x".repeat(256)));
    }

    #[test]
    fn conflict_names_keep_the_extension_and_fit() {
        let now = OffsetDateTime::UNIX_EPOCH;
        assert_eq!(
            conflict_name("a.txt", "my pc", now, 0),
            "a (conflict my_pc 1970-01-01 00-00-00).txt"
        );
        assert!(conflict_name(".bashrc", "pc", now, 1).starts_with(".bashrc (conflict"));
        let long = format!("{}.txt", "ż".repeat(125));
        let name = conflict_name(&long, "pc", now, 3);
        assert!(is_valid(&name) && name.ends_with(".txt"));
    }
}
