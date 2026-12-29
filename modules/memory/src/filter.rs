//! Simple guards that keep likely credentials out of long-term memory.

/// Maximum Unicode scalar values kept in a single remembered note.
pub const MAX_NOTE_CHARS: usize = 150;

/// How long a key is at least, after what it begins with.
const KEY: usize = 16;

/// Returns true if `text` looks like it contains an API key, token, or credential header.
pub fn looks_secret(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if ["bearer ", "x-api-key", "-----begin "]
        .iter()
        .any(|sign| lower.contains(sign))
    {
        return true;
    }
    let prefixes = ["sk-", "sk_", "ghp_", "gho_", "ghu_", "github_pat_", "akia"];
    prefixes.iter().any(|prefix| {
        lower.match_indices(prefix).any(|(at, _)| {
            // Not within a word, such as task_delay or Slovakia.
            let begins = !lower[..at].ends_with(|c: char| c.is_ascii_alphanumeric());
            let key = |c: &char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
            let rest: String = lower[at + prefix.len()..].chars().take_while(key).collect();
            begins && rest.len() >= KEY && rest.contains(|c: char| c.is_ascii_digit())
        })
    })
}

/// Normalize whitespace and clamp a note to [`MAX_NOTE_CHARS`].
pub fn clean_note(text: &str) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match text.char_indices().nth(MAX_NOTE_CHARS) {
        Some((end, _)) => text[..end].trim_end().to_owned(),
        None => text,
    }
}
