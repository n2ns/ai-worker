//! The rules that the user has written for 老六, in a file of their own that he can also edit elsewhere.
//! What is in it never goes to the log.

use crate::{Config, Error, create_beside, without_mark};
use nexus_language::tr;
use std::{
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

/// How many characters count. The rest of a longer file does not.
pub const RULES_LIMIT: usize = 4000;
/// Nobody writes a file of rules with more bytes than this.
const MOST: u64 = 1 << 20;

#[derive(Clone, Debug)]
pub struct RulesFile(PathBuf);

impl RulesFile {
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    /// The one of this program, which is beside the settings.
    pub fn of_user() -> Result<Self, Error> {
        Ok(Self(Config::path()?.with_file_name("rules.md")))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// All that is in it. Nothing if there is no file.
    pub fn read(&self) -> Result<String, Error> {
        let size = match fs::metadata(&self.0) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(String::new()),
            file => file?.len(),
        };
        if size > MOST {
            return Err(tr!("文件太大。", "The file is too large.").into());
        }
        let text = String::from_utf8(fs::read(&self.0)?)
            // The error itself has the text with it.
            .map_err(|_| tr!("文件不是 UTF-8 文字。", "The file is not UTF-8 text."))?;
        Ok(without_mark(&text).replace("\r\n", "\n"))
    }

    pub fn write(&self, text: &str) -> Result<(), Error> {
        if let Some(folder) = self.0.parent() {
            fs::create_dir_all(folder)?;
        }
        let (temporary, mut file) = create_beside(&self.0)?;
        let written = file.write_all(text.as_bytes());
        // Windows does not move a file that is open.
        drop(file);
        let result = written.and_then(|()| fs::rename(&temporary, &self.0));
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        Ok(result?)
    }
}

/// The part of the rules that counts.
pub fn rules_in_use(text: &str) -> &str {
    let end = text.char_indices().nth(RULES_LIMIT);
    end.map_or(text, |(end, _)| &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_somebody_has_written_and_uses_only_the_beginning() {
        let folder = std::env::temp_dir().join(format!("nexus-rules-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        let file = RulesFile::new(folder.join("rules.md"));
        assert_eq!(file.read().unwrap(), "");
        file.write("叫我老板").unwrap();
        assert_eq!(file.read().unwrap(), "叫我老板");
        fs::write(file.path(), "\u{feff}一\r\n二").unwrap();
        assert_eq!(file.read().unwrap(), "一\n二");
        fs::write(file.path(), [0xff, 0xfe, 0x41]).unwrap();
        assert!(file.read().is_err());
        file.write("").unwrap();
        assert_eq!(file.read().unwrap(), "");
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
        fs::remove_dir_all(&folder).unwrap();

        let long = "字".repeat(RULES_LIMIT);
        assert_eq!(rules_in_use(&long), long);
        assert_eq!(rules_in_use(&(long.clone() + "多")), long);
    }
}
