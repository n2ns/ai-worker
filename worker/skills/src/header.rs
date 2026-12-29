//! The beginning of a `SKILL.md`, in the format of Claude Code: YAML between two lines of `---`.

use yaml_rust2::{Yaml, YamlLoader};

/// A longer description is cut, in characters: the model gets those of all skills at once.
pub const LIMIT: usize = 300;

#[derive(Debug, PartialEq)]
pub struct Header {
    pub name: Option<String>,
    pub description: String,
    /// Only the user may start it.
    pub not_for_models: bool,
}

/// Everything in the header is optional, and so is the header. The error is for the log, so it has
/// nothing of the text.
pub fn parse(text: &str) -> Result<Header, String> {
    let text = text.trim_start_matches('\u{feff}');
    let mut lines = text.lines();
    let mut yaml = String::new();
    if text
        .lines()
        .next()
        .is_some_and(|line| line.trim_end() == "---")
    {
        lines.next();
        loop {
            let line = lines.next().ok_or("its header has no end")?;
            if line.trim_end() == "---" {
                break;
            }
            yaml += line;
            yaml.push('\n');
        }
    }
    let documents = YamlLoader::load_from_str(&yaml).map_err(|error| {
        let mark = error.marker();
        format!(
            "its header is not valid YAML at line {}, column {}",
            mark.line(),
            mark.col() + 1
        )
    })?;
    let header = documents.first().unwrap_or(&Yaml::Null);
    if !matches!(header, Yaml::Hash(_) | Yaml::Null) {
        return Err("its header is not a list of names and values".into());
    }
    let field = |name: &str| match &header[name] {
        Yaml::BadValue | Yaml::Null => Ok(None),
        // Everything goes into one line.
        Yaml::String(text) => Ok(Some(one_line(text)).filter(|text| !text.is_empty())),
        _ => Err(format!("its {name} is not a text")),
    };
    let not_for_models = match &header["disable-model-invocation"] {
        Yaml::BadValue | Yaml::Null => false,
        Yaml::Boolean(value) => *value,
        Yaml::String(text) if text.eq_ignore_ascii_case("true") => true,
        Yaml::String(text) if text.eq_ignore_ascii_case("false") => false,
        _ => return Err("its disable-model-invocation is neither true nor false".into()),
    };
    let description = match field("description")? {
        Some(description) => description,
        None => first_paragraph(lines),
    };
    Ok(Header {
        name: field("name")?,
        description: shorten(description),
        not_for_models,
    })
}

/// Claude Code also uses this when there is no description.
fn first_paragraph<'a>(lines: impl Iterator<Item = &'a str>) -> String {
    let heading_or_empty = |line: &&str| line.trim().is_empty() || line.starts_with('#');
    let paragraph = lines
        .skip_while(heading_or_empty)
        .take_while(|line| !heading_or_empty(line));
    one_line(&paragraph.collect::<Vec<_>>().join(" "))
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn shorten(text: String) -> String {
    match text.char_indices().nth(LIMIT) {
        Some(_) => text.chars().take(LIMIT - 1).chain(['…']).collect(),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(name: Option<&str>, description: &str) -> Result<Header, String> {
        let name = name.map(String::from);
        let description = description.into();
        Ok(Header {
            name,
            description,
            not_for_models: false,
        })
    }

    #[test]
    fn knows_what_is_not_for_models() {
        let parse = |value| parse(&format!("---\ndisable-model-invocation: {value}\n---\n"));
        for (value, expected) in [
            ("true", true),
            ("True", true),
            ("false", false),
            ("", false),
        ] {
            assert_eq!(parse(value).unwrap().not_for_models, expected, "{value}");
        }
        assert!(parse("[true]").is_err());
    }

    #[test]
    fn reads_the_ways_to_write_a_header() {
        let plain = "---\nname: a\ndescription: 做饭。触发：饿了\nallowed-tools: [Read]\n---\nText";
        assert_eq!(parse(plain), header(Some("a"), "做饭。触发：饿了"));
        let quoted = "\u{feff}---\r\nname: 'a b'\r\ndescription: \"One: two\"\r\n---\r\n";
        assert_eq!(parse(quoted), header(Some("a b"), "One: two"));
        let folded = "---\ndescription: >\n  One\n  two\n\n  three\n---\n";
        assert_eq!(parse(folded), header(None, "One two three"));
    }

    #[test]
    fn does_without_a_header() {
        let paragraph = "# Title\n\nWhat it\nis for.\n\nMore";
        assert_eq!(parse(paragraph), header(None, "What it is for."));
        let empty = format!("---\n---\n{paragraph}");
        assert_eq!(parse(&empty), header(None, "What it is for."));
        assert_eq!(parse(""), header(None, ""));
    }

    #[test]
    fn refuses_a_broken_header_without_quoting_it() {
        for text in [
            "---\nname: secret",
            "---\nname: secret\ndescription: secret: secret\n---\n",
            "---\nname: [secret]\n---\n",
            "---\n- secret\n---\n",
            "---\nname: \"secret\n---\n",
            "---\nsecret: 1\nsecret: 2\n---\n",
        ] {
            let error = parse(text).unwrap_err();
            assert!(!error.contains("secret"), "{error}");
        }
    }

    #[test]
    fn cuts_a_long_description() {
        let parse = |length| {
            let text = format!("---\ndescription: {}\n---\n", "字".repeat(length));
            parse(&text).unwrap().description
        };
        assert_eq!(parse(LIMIT), "字".repeat(LIMIT));
        assert_eq!(parse(LIMIT + 1), "字".repeat(LIMIT - 1) + "…");
    }
}
