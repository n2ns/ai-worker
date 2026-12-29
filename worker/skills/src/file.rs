//! Reading the files of a skill, and no others.

use std::{
    fmt,
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::{Component, Path, PathBuf},
};

/// The model gets no more than this of a file in one read, in bytes. Kept below the built-in
/// worker's single-tool character limit so the tail notice is never cut off.
pub const LIMIT: usize = 12_000;

pub struct Text {
    pub content: String,
    /// Byte offset to pass next to continue reading.
    pub next_offset: u64,
    /// How many bytes of the file are missing at the end.
    pub left_out: u64,
}

/// Why a file cannot be read. The model sees this.
#[derive(Debug)]
pub enum Problem {
    Outside,
    NotAFile,
    NotText,
    Io(io::Error),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Outside => f.write_str("只能读技能自己文件夹里的文件，用相对路径，不能带 .."),
            Self::NotAFile => f.write_str("这不是文件"),
            Self::NotText => f.write_str("这个文件不是 UTF-8 文字，看不了"),
            Self::Io(error) => write!(f, "读不了这个文件：{error}"),
        }
    }
}

impl Problem {
    /// The same for the log.
    pub fn reason(&self) -> String {
        match self {
            Self::Outside => "the file is outside of its folder".into(),
            Self::NotAFile => "this is not a file".into(),
            Self::NotText => "the file is not UTF-8".into(),
            Self::Io(error) => format!("the file cannot be read, {:?}: {error}", error.kind()),
        }
    }
}

impl std::error::Error for Problem {}

impl From<io::Error> for Problem {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Read a file from the beginning by its path within the folder. The folder itself can be a link.
pub fn read(folder: &Path, file: &str) -> Result<Text, Problem> {
    read_from(folder, file, 0)
}

/// Read a file starting at byte `offset` within the folder.
pub fn read_from(folder: &Path, file: &str, offset: u64) -> Result<Text, Problem> {
    // Check this before touching the disk: on Windows, a path can also name another computer.
    let mut within = PathBuf::new();
    for part in Path::new(file).components() {
        match part {
            Component::Normal(part) => within.push(part),
            Component::CurDir => {}
            _ => return Err(Problem::Outside),
        }
    }
    let folder = folder.canonicalize()?;
    let path = folder.join(within).canonicalize()?;
    // A link can lead out of the folder.
    if !path.starts_with(&folder) {
        return Err(Problem::Outside);
    }
    // Opening a pipe would wait for its other end.
    if !path.metadata()?.is_file() {
        return Err(Problem::NotAFile);
    }
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    if offset >= size {
        return Ok(Text {
            content: String::new(),
            next_offset: size,
            left_out: 0,
        });
    }
    if offset > 0 {
        file.seek(SeekFrom::Start(offset))?;
    }
    let mut bytes = Vec::new();
    file.take(LIMIT as u64).read_to_end(&mut bytes)?;
    // If an explicit offset landed inside a multi-byte UTF-8 character, advance to the next start.
    let mut actual_offset = offset;
    if offset > 0 {
        let skip = bytes
            .iter()
            .take(3)
            .take_while(|&&b| b & 0xC0 == 0x80)
            .count();
        if skip > 0 {
            bytes.drain(..skip);
            actual_offset += skip as u64;
        }
    }
    if let Err(error) = str::from_utf8(&bytes) {
        // The limit may have cut the last character.
        let cut = error.error_len().is_none() && actual_offset + (bytes.len() as u64) < size;
        if !cut {
            return Err(Problem::NotText);
        }
        bytes.truncate(error.valid_up_to());
    }
    if bytes.contains(&0) {
        return Err(Problem::NotText);
    }
    let next_offset = actual_offset + bytes.len() as u64;
    let left_out = size.saturating_sub(next_offset);
    let content = String::from_utf8(bytes).map_err(|_| Problem::NotText)?;
    Ok(Text {
        content,
        next_offset,
        left_out,
    })
}
