//! Names of tools for the model, which must be unique and of few characters.

use std::hash::{DefaultHasher, Hash, Hasher};

/// The longest name that the model takes.
const LONGEST: usize = 64;

/// The name of a tool for the model: that of the server and its own, as far as they fit. If something
/// had to change, the end tells it from similar ones.
pub fn name(server: &str, tool: &str) -> String {
    let (first, second) = (clean(server), clean(tool));
    let name = format!("{first}__{second}");
    // Otherwise "a__b" and "c" would look like "a" and "b__c".
    let clear = |part: &str| !part.contains("__") && !part.starts_with('_') && !part.ends_with('_');
    let same = first == server && second == tool && clear(&first) && clear(&second);
    if same && !first.is_empty() && !second.is_empty() && name.len() <= LONGEST {
        return name;
    }
    let mut hasher = DefaultHasher::new();
    (server, tool).hash(&mut hasher);
    let end = format!("-{:08x}", hasher.finish() as u32);
    // The own name says more, so the server gets what is left.
    let second = &second[..second.len().min(LONGEST - end.len() - 12)];
    let first = &first[..first.len().min(LONGEST - end.len() - 2 - second.len())];
    format!("{first}__{second}{end}")
}

fn clean(name: &str) -> String {
    let allowed = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    name.chars()
        .map(|c| if allowed(c) { c } else { '_' })
        .collect()
}

#[test]
fn different_tools_get_different_valid_names() {
    assert_eq!(name("files", "read-file"), "files__read-file");
    let long = "x".repeat(100);
    let all = [
        ("a", "b__c"),
        ("a__b", "c"),
        ("a_", "b"),
        ("a", "_b"),
        ("天气", "查询"),
        ("日历", "查询"),
        ("a b", "c"),
        ("a.b", "c"),
        ("", "a"),
        (&long, "one"),
        (&long, "two"),
        ("one", &long),
        ("two", &long),
    ];
    let names: std::collections::BTreeSet<_> = all.iter().map(|(a, b)| name(a, b)).collect();
    assert_eq!(names.len(), all.len());
    for name in names {
        assert!(
            (1..=64).contains(&name.len()) && clean(&name) == name,
            "{name}"
        );
    }
    assert_eq!(name("天气", "查询"), name("天气", "查询"));
    assert!(name(&long, "one").contains("__one-"));
}
