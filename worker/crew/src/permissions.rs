//! What the worker within Mr Six may not do, or may only do, in the format of the permissions of Claude
//! Code. Nobody is there who could be asked, so a tool is either used or not.

use serde_json::Value;
use std::path::{Component, Path, PathBuf};

/// `Tool` or `Tool(what)`.
#[derive(Clone, Debug, PartialEq)]
struct Rule {
    tool: String,
    what: Option<String>,
}

#[derive(Debug, Default)]
pub struct Permissions {
    deny: Vec<Rule>,
    allow: Vec<Rule>,
    /// Only what is allowed by name.
    strict: bool,
    /// The file is broken, so nobody knows what it forbids.
    broken: Option<String>,
}

impl Permissions {
    /// Without the file, everything is allowed.
    pub fn read(file: &Path) -> Self {
        let broken = |why: String| {
            log::warn!("the permissions cannot be used: {why}");
            Self {
                broken: Some(why),
                ..Self::default()
            }
        };
        let text = match std::fs::read_to_string(file) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(error) => return broken(error.to_string()),
        };
        let all = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'));
        match all {
            Ok(all) => Self::parse(&all).unwrap_or_else(broken),
            Err(error) => broken(format!("no JSON in line {}", error.line())),
        }
    }

    fn parse(all: &Value) -> Result<Self, String> {
        let all = all["permissions"]
            .as_object()
            .ok_or("there is no object “permissions”")?;
        let rules = |name: &str| -> Result<Vec<Rule>, String> {
            let Some(rules) = all.get(name) else {
                return Ok(Vec::new());
            };
            let rules = rules.as_array().ok_or(format!("“{name}” is no list"))?;
            let rule = |rule: &Value| {
                let rule = rule.as_str().and_then(Rule::new);
                rule.ok_or(format!(
                    "a rule in “{name}” is broken, or has not the name of the tool as in the record of a task"
                ))
            };
            rules.iter().map(rule).collect()
        };
        let mut deny = rules("deny")?;
        deny.extend(rules("ask")?);
        let strict = all.get("defaultMode").is_some_and(|mode| mode == "dontAsk");
        Ok(Self {
            deny,
            allow: rules("allow")?,
            strict,
            broken: None,
        })
    }

    /// Whether nothing is forbidden.
    pub fn is_empty(&self) -> bool {
        self.deny.is_empty() && !self.strict && self.broken.is_none()
    }

    /// Why this tool must not be used with these arguments. Relative paths begin in the folder.
    pub fn objection(&self, tool: &str, arguments: &Value, folder: &Path) -> Option<String> {
        if let Some(why) = &self.broken {
            return Some(format!(
                "permissions.json 写坏了（{why}），改好以前什么都不能用"
            ));
        }
        if self
            .deny
            .iter()
            .any(|rule| rule.fits(tool, arguments, folder, false))
        {
            return Some("用户的权限规则不许".into());
        }
        let allowed = || {
            self.allow
                .iter()
                .any(|rule| rule.fits(tool, arguments, folder, true))
        };
        (self.strict && !allowed()).then(|| "用户的权限规则里没有允许它".into())
    }
}

impl Rule {
    fn new(text: &str) -> Option<Self> {
        let text = text.trim();
        let (tool, what) = match text.split_once('(') {
            Some((tool, rest)) => (tool, Some(rest.strip_suffix(')')?.trim())),
            None => (text, None),
        };
        // The tools of a server never have other names than these.
        let known = |c: char| c.is_ascii_alphanumeric() || "_-*".contains(c);
        let tool_is_known = !tool.trim().is_empty() && tool.trim().chars().all(known);
        tool_is_known.then(|| Self {
            tool: tool.trim().into(),
            what: what
                .filter(|what| !matches!(*what, "" | "*"))
                .map(Into::into),
        })
    }

    /// For a permission, `all` parts of a command have to fit, and for a ban, any of them.
    fn fits(&self, tool: &str, arguments: &Value, folder: &Path, all: bool) -> bool {
        if !self.names(tool) {
            return false;
        }
        let Some(what) = &self.what else { return true };
        let text = |name: &str| arguments[name].as_str().unwrap_or_default();
        match tool {
            "Bash" | "PowerShell" => {
                let what = what.strip_suffix(":*").map(|begin| format!("{begin} *"));
                let what = what.as_deref().or(self.what.as_deref()).unwrap_or_default();
                // PowerShell does not tell apart the cases of letters.
                let cased = |text: &str| match tool {
                    "PowerShell" => text.to_lowercase(),
                    _ => text.to_owned(),
                };
                let what = &*cased(what).replace(['"', '\'', '\\'], "");
                let fits = |part: &String| {
                    // "git push *" also means "git push".
                    let bare = what
                        .strip_suffix(" *")
                        .is_some_and(|bare| alike(bare, part));
                    bare || alike(what, part)
                };
                let parts = parts(&cased(text("command")));
                if all {
                    !parts.is_empty() && parts.iter().all(fits)
                } else {
                    let mut parts = parts.iter().flat_map(|part| inner(part));
                    parts.any(|part| fits(&part)) || fits(&cased(text("command").trim()))
                }
            }
            "WebFetch" => {
                let host = reqwest::Url::parse(text("url")).ok();
                let host = host
                    .as_ref()
                    .and_then(|url| url.host_str())
                    .unwrap_or_default();
                let domain = what.strip_prefix("domain:").unwrap_or(what);
                alike(&domain.to_lowercase(), host.trim_end_matches('.'))
            }
            "Read" | "Write" | "Edit" | "Grep" | "Glob" => {
                let given = match tool {
                    "Grep" | "Glob" => text("path"),
                    _ => text("file_path"),
                };
                within(what, given, folder, !all)
            }
            _ => false,
        }
    }

    fn names(&self, tool: &str) -> bool {
        let rule = &*self.tool;
        if rule == tool || alike(rule, tool) {
            return true;
        }
        match tool {
            // The command line has another name on Windows.
            "PowerShell" => rule == "Bash",
            // Like in Claude Code, the rules for reading and changing count for the other tools as well.
            "Grep" | "Glob" => rule == "Read",
            "Write" => rule == "Edit",
            // A rule for a server means all of its tools.
            _ => {
                let rest = tool
                    .strip_prefix(rule)
                    .filter(|_| rule.starts_with("mcp__"));
                rest.is_some_and(|rest| rest.starts_with("__"))
            }
        }
    }
}

/// Whether the pattern, in which `*` stands for anything, fits the whole text.
fn alike(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let mut parts: Vec<_> = parts.collect();
    let Some(last) = parts.pop() else {
        return rest.is_empty();
    };
    for part in parts {
        let Some(at) = rest.find(part) else {
            return false;
        };
        rest = &rest[at + part.len()..];
    }
    rest.ends_with(last)
}

/// The single commands within a line. What separates commands does so within quotes, too: which quotes
/// count depends on comments and escapes, and a mistake there would let something through. This is no
/// protection against somebody who hides a command on purpose.
fn parts(line: &str) -> Vec<String> {
    // These join two outputs and no commands.
    let line = line
        .replace("2>&1", " ")
        .replace("1>&2", " ")
        .replace(">&2", " ");
    let parts = line.split([';', '|', '&', '\n', '\r', '(', ')', '{', '}', '`']);
    let words = |part: &str| {
        let part = part.replace(['"', '\'', '\\'], "");
        part.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let parts = parts.map(words);
    parts
        .filter(|part| !matches!(&**part, "" | "$") && !part.starts_with('#'))
        .collect()
}

/// A command, and what is left of it without the words that may stand before a command, one after the
/// other.
fn inner(part: &str) -> impl Iterator<Item = String> {
    const BEFORE: [&str; 15] = [
        "then", "do", "else", "elif", "if", "while", "until", "!", "time", "sudo", "env", "exec",
        "command", "nohup", "return",
    ];
    let name = |text: &str| {
        let mut letters = text.trim_end_matches('+').trim_start_matches('$').chars();
        let first = letters.next();
        first.is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && letters.all(|c| c.is_ascii_alphanumeric() || "_:.".contains(c))
    };
    std::iter::successors(Some(part.to_owned()), move |part| {
        let (word, rest) = part.split_once(' ')?;
        // `X=1 command`, `$x = command` and `$x=command`.
        let rest = match word.split_once('=') {
            _ if BEFORE.contains(&&*word.to_lowercase()) => {
                let mut rest = rest;
                while rest.starts_with('-') {
                    rest = rest.split_once(' ')?.1;
                }
                rest.to_owned()
            }
            Some((variable, value)) if name(variable) => {
                if word.starts_with('$') && !value.is_empty() {
                    format!("{value} {rest}")
                } else {
                    rest.to_owned()
                }
            }
            None if word.starts_with('$') && name(word) && rest.starts_with(['=', '+']) => {
                rest.trim_start_matches(['+', '=', ' ']).to_owned()
            }
            _ => return None,
        };
        Some(rest)
    })
}

/// A pattern for paths with `/` as a regular expression: `*` stays within one folder, `**` does not.
pub fn glob(text: &str) -> String {
    let (mut pattern, mut rest, mut depth) = (String::new(), text, 0);
    while let Some(c) = rest.chars().next() {
        let (part, length) = match c {
            '*' if rest.starts_with("**/") => ("(?:.*/)?".into(), 3),
            '*' if rest.starts_with("**") => (".*".into(), 2),
            '*' => ("[^/]*".into(), 1),
            '?' => ("[^/]".into(), 1),
            '{' if rest.contains('}') => {
                depth += 1;
                ("(?:".into(), 1)
            }
            '}' if depth > 0 => {
                depth -= 1;
                (")".into(), 1)
            }
            ',' if depth > 0 => ("|".into(), 1),
            '[' => match class(rest) {
                Some((pattern, length)) => (pattern, length),
                None => (r"\[".into(), 1),
            },
            c => (
                fancy_regex::escape(&c.to_string()).into_owned(),
                c.len_utf8(),
            ),
        };
        pattern += &part;
        rest = &rest[length..];
    }
    pattern
}

/// One of several characters, such as `[jt]` or `[!0-9]`, at the beginning of a pattern, and how long it is
/// there. Some programs give folders names like `[id]`, so it also stands for itself.
fn class(text: &str) -> Option<(String, usize)> {
    let inside = text.strip_prefix('[')?;
    let not = inside.starts_with(['!', '^']);
    let inside = &inside[usize::from(not)..];
    // A bracket at the beginning is one of the characters.
    let first = inside.chars().next()?.len_utf8();
    let end = first + inside[first..].find(']')?;
    let inside = &inside[..end];
    if inside.contains('/') {
        return None;
    }
    let mut set = String::new();
    for c in inside.chars() {
        if r"\[]^&~".contains(c) {
            set.push('\\');
        }
        set.push(c);
    }
    let length = 1 + usize::from(not) + end + 1;
    let itself = fancy_regex::escape(&text[..length]);
    let not = if not { "^" } else { "" };
    Some((format!("(?:(?!/)[{not}{set}]|{itself})"), length))
}

/// Whether a path is the one of a rule or in it. A ban on a bare name or on `**/name` counts everywhere,
/// because nobody knows from which folder the user has thought of it.
fn within(what: &str, path: &str, folder: &Path, ban: bool) -> bool {
    let slashes = |text: &str| {
        if cfg!(windows) {
            text.replace('\\', "/")
        } else {
            text.into()
        }
    };
    let what = slashes(what);
    let what = what.strip_prefix("./").unwrap_or(&what);
    // Claude Code writes the root as `//`, and a drive as `//c/`.
    let root = what
        .strip_prefix("//")
        .map(|rest| match rest.split_once('/') {
            Some((drive, rest)) if cfg!(windows) && drive.len() == 1 => format!("{drive}:/{rest}"),
            _ => format!("/{rest}"),
        });
    let what = root.as_deref().unwrap_or(what);
    // From the root on is everywhere, on Windows on every drive.
    let what = what
        .strip_prefix('/')
        .filter(|rest| rest.starts_with("**/"))
        .unwrap_or(what);
    let what = what.strip_suffix("/**").unwrap_or(what);
    let what = match what.trim_end_matches('/') {
        "" => "/",
        what => what,
    };
    let drive = format!("{what}/");
    let what = if cfg!(windows) && what.len() == 2 && what.ends_with(':') {
        &*drive
    } else {
        what
    };
    let bare = !what.contains('/') && what != "~" && what != "." && what != "..";
    let everywhere = what.strip_prefix("**/").or(bare.then_some(what));
    let pattern = match everywhere {
        Some(name) if ban => format!("(?:.*/)?{}", glob(&cased(name))),
        Some(name) => {
            let folder = fancy_regex::escape(&plain(&real(folder))).into_owned();
            format!("{folder}/(?:.*/)?{}", glob(&cased(name)))
        }
        None => glob(&plain(&real(&place(what, folder)))),
    };
    let path = place(path, folder);
    // The name of a link can be forbidden, and what it leads to.
    let paths = [Some(plain(&real(&path))), ban.then(|| plain(&path))];
    let pattern = pattern.trim_end_matches('/');
    let pattern = fancy_regex::Regex::new(&format!("^{pattern}(?:/.*)?$"));
    // Without a pattern, nobody knows what the user has meant.
    pattern.map_or(ban, |pattern| {
        let fits = |path: &String| pattern.is_match(path).unwrap_or(ban);
        paths.iter().flatten().any(fits)
    })
}

/// Windows does not tell apart the cases of letters.
fn cased(text: &str) -> String {
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text.into()
    }
}

/// The path that is meant, without looking at the disk.
pub fn place(path: &str, folder: &Path) -> PathBuf {
    let path = path.trim();
    let home = path
        .strip_prefix('~')
        .filter(|rest| rest.is_empty() || rest.starts_with(['/', '\\']));
    let path = match (home, std::env::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest.trim_start_matches(['/', '\\'])),
        _ => folder.join(path),
    };
    let mut clean = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                clean.pop();
            }
            Component::CurDir => {}
            part => clean.push(part),
        }
    }
    clean
}

/// Where the path really leads, as far as it is there already.
pub fn real(path: &Path) -> PathBuf {
    for there in path.ancestors() {
        if let Ok(real) = there.canonicalize() {
            let rest = path.strip_prefix(there).unwrap_or(Path::new(""));
            return if rest.as_os_str().is_empty() {
                real
            } else {
                real.join(rest)
            };
        }
    }
    path.into()
}

/// For a comparison: the same place has the same text.
pub fn plain(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        let text = text.replace('\\', "/").to_lowercase();
        let Some(share) = text.strip_prefix("//?/unc/") else {
            let text = text.strip_prefix("//?/").unwrap_or(&text);
            return text.strip_prefix("//").map_or(text.into(), known);
        };
        known(share)
    } else {
        text.into_owned()
    }
}

/// A path in the network, without the `//` in front, that can also be on this computer. A share of a
/// whole drive counts as this drive, on whichever computer it is.
fn known(share: &str) -> String {
    let mut parts = share.splitn(3, '/');
    let (host, name) = (
        parts.next().unwrap_or_default(),
        parts.next().unwrap_or_default(),
    );
    let rest = parts.next().unwrap_or_default();
    match name.strip_suffix('$') {
        Some(drive) if drive.len() == 1 => format!("{drive}:/{rest}"),
        _ if host == "wsl$" => format!("//wsl.localhost/{name}/{rest}"),
        _ => format!("//{share}"),
    }
}

/// Whether it leads to this computer by way of the network, where a folder can have any name.
pub fn detour(plain: &str) -> bool {
    let host = plain
        .strip_prefix("//")
        .and_then(|rest| rest.split('/').next());
    let own = std::env::var("COMPUTERNAME")
        .unwrap_or_default()
        .to_lowercase();
    cfg!(windows)
        && host.is_some_and(|host| {
            let first = host.split('.').next().unwrap_or_default();
            host.starts_with("127.")
                || host.contains("--1.ipv6")
                || first == "localhost"
                || first == own
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_rule_means_what_it_means_in_claude_code() {
        let folder = std::env::temp_dir();
        let test = |rules: Value| {
            let all = Permissions::parse(&json!({"permissions": rules})).unwrap();
            let folder = folder.clone();
            move |tool: &str, arguments: Value| all.objection(tool, &arguments, &folder).is_none()
        };
        let may = test(json!({"deny": [
            "Bash(git push:*)", "Read(./secret/**)", "Edit(*.key)", "mcp__mail", "WebFetch(domain:*.bad.com)",
        ]}));
        let runs = |line: &str| may("PowerShell", json!({"command": line}));
        assert!(runs("git status") && runs("echo git push") && runs("git pushy"));
        assert!(!runs("git push") && !runs("cd x && git  push origin") && !runs("(git push)"));
        for hidden in [
            "# don't stop\ngit push",
            r"echo it\'s; git push",
            "echo \"$(git push)\"",
            "Git Push -f",
            "git status 2>&1; 'git' push",
            "$r = git push",
            "$r=git push",
            "if make; then git push; fi",
            "for x in a; do git push; done",
            "while true; do ! git push; done",
            "X=1 Y=2 git push",
            "sudo -n git push",
            "time sudo git push",
        ] {
            assert!(!runs(hidden), "{hidden}");
        }
        let file = |tool: &str, path: &str| may(tool, json!({"file_path": path, "path": path}));
        assert!(file("Read", "open/a") && file("Read", "a.key") && file("Write", "a"));
        assert!(!file("Read", "secret/a") && !file("Read", "open/../secret/b/c"));
        assert!(!file("Grep", "secret") && !file("Write", "a.key") && !file("Edit", "b/a.key"));
        assert!(may("mcp__mails__send", json!({})) && !may("mcp__mail__send", json!({})));
        let page = |url: &str| may("WebFetch", json!({"url": url}));
        assert!(page("https://good.com/bad.com") && !page("https://www.bad.com/a"));
        assert!(!page("https://www.bad.com./"));

        for (rule, path, fits) in [
            (".env", "sub/.env", true),
            ("**/.env", ".env", true),
            ("./**/.env", "a/b/.env", true),
            ("**/.env", "a.env", false),
            ("a/*.md", "a/b.md", true),
            ("a/*.md", "a/b/c.md", false),
            ("a/{b,c}", "a/c/d", true),
            ("a,b", "a", false),
            ("~/x/**", "~/x/y", true),
            ("//**/.env", "sub/.env", true),
            ("a/[12].md", "a/2.md", true),
            ("a/[12].md", "a/3.md", false),
            ("a/[!12].md", "a/3.md", true),
            // Some programs give folders such names.
            ("a/[id]/b", "a/[id]/b", true),
            ("a/[id", "a/[id", true),
        ] {
            let may = test(json!({"deny": [format!("Read({rule})")]}));
            assert_eq!(
                !may("Read", json!({"file_path": path})),
                fits,
                "{rule} {path}"
            );
        }
        let root = plain(&real(&folder)).replace(':', "");
        let root = format!("//{}/**/.env", root.trim_start_matches('/'));
        let may = test(json!({"deny": [format!("Read({root})")]}));
        assert!(!may("Read", json!({"file_path": "a/.env"})), "{root}");

        let may = test(json!({"defaultMode": "dontAsk", "allow": ["Bash(ls *)", "Read"]}));
        let runs = |line: &str| may("Bash", json!({"command": line}));
        assert!(runs("ls") && runs("ls -l | ls") && !runs("ls; rm a") && !runs("ls $(rm a)"));
        assert!(runs("ls 2>&1") && !runs("ls \"$(rm a)\"") && !runs("ls # don't\nrm a"));
        assert!(!runs(r"ls \'; rm -rf a; ls \'"));
        // What a ban sees through does not widen what is allowed.
        assert!(!runs("sudo ls") && !runs("X=1 ls") && !runs("$r = ls"));
        assert!(may("Read", json!({"file_path": "a"})) && !may("Write", json!({"file_path": "a"})));
        assert!(!may("mcp__mail__send", json!({})));
        let all = if cfg!(windows) {
            "Read(C:/**)"
        } else {
            "Read(//**)"
        };
        let may = test(json!({"defaultMode": "dontAsk", "allow": [all]}));
        let there = if cfg!(windows) { "C:/Windows" } else { "/etc" };
        assert!(
            may("Read", json!({"file_path": there})) && !may("Edit", json!({"file_path": there}))
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_link_with_a_forbidden_name_stays_closed() {
        let folder = std::env::temp_dir().join(format!("nexus-link-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("a.txt"), "").unwrap();
        std::os::unix::fs::symlink("a.txt", folder.join(".env")).unwrap();
        let all = json!({"permissions": {"deny": ["Read(.env)"]}});
        let all = Permissions::parse(&all).unwrap();
        let may = |path: &str| {
            all.objection("Read", &json!({"file_path": path}), &folder)
                .is_none()
        };
        let result = (may(".env"), may("a.txt"));
        std::fs::remove_dir_all(&folder).unwrap();
        assert_eq!(result, (false, true));
    }

    #[test]
    fn a_broken_file_forbids_everything() {
        let name = format!("nexus-permissions-{}.json", std::process::id());
        let file = std::env::temp_dir().join(name);
        let objects = || {
            let all = Permissions::read(&file);
            all.objection("Read", &json!({}), Path::new("/")).is_some()
        };
        assert!(!objects());
        for text in [
            "{",
            "{}",
            r#"{"permissions":{"deny":["Bash("]}}"#,
            r#"{"permissions":{"deny":["mcp__my mail"]}}"#,
        ] {
            std::fs::write(&file, text).unwrap();
            assert!(objects(), "{text}");
        }
        std::fs::remove_file(file).unwrap();
    }
}
