//! What the servers with tools have given for the sign-ins of the user. The system keeps it like the
//! API keys, so nothing of it is ever in `mcp.json`.

use crate::{
    Config, Error,
    keys::Keys,
    login::{self, InFile, MOST},
    tool_server::fingerprint,
};
use std::{
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
};

/// All sign-ins can be in one file, which is read and written as a whole.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// Where the sign-ins are kept. Each belongs to the name and the whole address of a server, so that no
/// other one gets it.
#[derive(Clone, Debug)]
pub struct SignIns {
    /// The settings file that they belong to.
    settings: PathBuf,
    in_file: bool,
}

impl SignIns {
    pub fn of(settings: &Path) -> Self {
        Self {
            settings: settings.into(),
            in_file: false,
        }
    }

    /// In a file beside these settings, which only the user can read. For Linux, where the system keeps
    /// no keys, and for tests.
    pub fn in_file(settings: &Path) -> Self {
        Self {
            settings: settings.into(),
            in_file: true,
        }
    }

    fn keys(&self) -> (Box<dyn Keys>, MutexGuard<'static, ()>) {
        let alone = ONE_AT_A_TIME.lock();
        let system = (!self.in_file)
            .then(|| Config::keys(&self.settings))
            .flatten();
        let file = || Box::new(InFile(self.settings.with_file_name("mcp-sign-ins.json"))) as _;
        (
            system.unwrap_or_else(file),
            alone.unwrap_or_else(|error| error.into_inner()),
        )
    }

    pub fn load(&self, name: &str, url: &str) -> Result<Option<String>, Error> {
        let (keys, _alone) = self.keys();
        login::read(&*keys, &entry(name, url))
    }

    pub fn save(&self, name: &str, url: &str, text: &str) -> Result<(), Error> {
        let (keys, _alone) = self.keys();
        login::write(&*keys, &entry(name, url), MOST, text)
    }

    /// This also works if there is none.
    pub fn remove(&self, name: &str, url: &str) -> Result<(), Error> {
        let (keys, _alone) = self.keys();
        login::remove(&*keys, &entry(name, url))
    }
}

/// What follows a `?` can be secret, so it is only in the digest.
fn entry(name: &str, url: &str) -> String {
    let address = url.split('?').next().unwrap_or_default();
    let digest = fingerprint([name, url, "sign-in"].into_iter());
    format!("tool {name} {address} sign-in {digest}")
}

#[test]
fn each_server_has_its_own() {
    let folder = std::env::temp_dir().join(format!("nexus-sign-ins-{}", std::process::id()));
    let all = SignIns::in_file(&folder.join("config.json"));
    let url = "https://a.example/mcp?key=made-up";
    assert_eq!(all.load("a", url).unwrap(), None);
    all.save("a", url, "one").unwrap();
    all.save("b", url, "two").unwrap();
    assert_eq!(all.load("a", url).unwrap().as_deref(), Some("one"));
    assert_eq!(all.load("a", "https://a.example/mcp").unwrap(), None);
    let file = std::fs::read_to_string(folder.join("mcp-sign-ins.json")).unwrap();
    assert!(!file.contains("made-up"));
    all.remove("a", url).unwrap();
    all.remove("a", url).unwrap();
    assert_eq!(all.load("a", url).unwrap(), None);
    assert_eq!(all.load("b", url).unwrap().as_deref(), Some("two"));
    std::fs::remove_dir_all(folder).unwrap();
}
