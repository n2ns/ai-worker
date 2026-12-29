//! The ChatGPT account that the user has signed in with. The system keeps it like the API keys, so
//! nothing of it is ever in the settings file.

use crate::{Config, Error, create_beside, keys::Keys};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fmt, fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// The name of its entry.
const ENTRY: &str = "chatgpt account";
/// The most bytes of one entry. Windows takes no more, and the tokens are longer. On macOS, one entry
/// means that the system asks the user at most once.
pub(crate) const MOST: usize = if cfg!(windows) { 2560 } else { usize::MAX };

/// What is known of the account. After signing out, `host`, `client_id`, `subject` and `email` stay for
/// the next time.
#[derive(Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Login {
    /// A random name for this computer, which it keeps for good. It is no secret.
    pub host: String,
    /// The name of this program for this account, which the first sign-in gives.
    pub client_id: String,
    pub subject: String,
    pub email: String,
    pub id_token: String,
    pub access_token: String,
    pub refresh_token: String,
    /// When the access token ends, in seconds since 1970.
    pub expires: u64,
    /// The user has allowed to use the plan.
    pub plan_allowed: bool,
    /// When the user signed in, in seconds since 1970.
    pub since: u64,
}

/// Without the tokens, so that no log can ever have them.
impl fmt::Debug for Login {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        let state = (self.signed_in(), self.plan_allowed);
        write!(formatter, "Login {{ signed in, plan: {state:?} }}")
    }
}

impl Login {
    pub fn signed_in(&self) -> bool {
        !self.refresh_token.is_empty()
    }

    /// Whether requests can use the plan.
    pub fn pays(&self) -> bool {
        self.signed_in() && self.plan_allowed
    }

    /// For [`crate::Provider::signed_in`].
    pub fn session(&self) -> Option<u64> {
        self.pays().then_some(self.since)
    }

    /// For how many seconds the access token still works.
    pub fn left(&self) -> u64 {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        self.expires
            .saturating_sub(now.map_or(0, |now| now.as_secs()))
    }

    /// Keep only what helps to sign in again.
    pub fn sign_out(&mut self) {
        *self = Self {
            host: std::mem::take(&mut self.host),
            client_id: std::mem::take(&mut self.client_id),
            subject: std::mem::take(&mut self.subject),
            email: std::mem::take(&mut self.email),
            ..Self::default()
        };
    }
}

/// Where the account is kept.
#[derive(Clone, Debug)]
pub struct Logins {
    /// The settings file that it belongs to.
    settings: PathBuf,
    in_file: bool,
}

impl Logins {
    /// The one of the settings in use.
    pub fn usual() -> Result<Self, Error> {
        Ok(Self {
            settings: Config::path()?,
            in_file: false,
        })
    }

    /// In a file beside these settings, which only the user can read. For Linux, where the system keeps
    /// no keys, and for tests.
    pub fn in_file(settings: &Path) -> Self {
        Self {
            settings: settings.into(),
            in_file: true,
        }
    }

    fn keys(&self) -> Box<dyn Keys> {
        let system = (!self.in_file)
            .then(|| Config::keys(&self.settings))
            .flatten();
        system.unwrap_or_else(|| Box::new(InFile(self.settings.with_file_name("chatgpt.json"))))
    }

    pub fn load(&self) -> Result<Login, Error> {
        load(&*self.keys())
    }

    /// Only while holding [`Logins::lock`].
    pub fn save(&self, login: &Login) -> Result<(), Error> {
        write(&*self.keys(), ENTRY, MOST, &serde_json::to_string(login)?)
    }

    /// Nobody else changes the account until this is dropped, also no other program: a token for the
    /// renewal works only once. It is only beside the settings if the account is, because Windows
    /// cannot lock a file in WSL.
    pub fn lock(&self) -> Result<fs::File, Error> {
        let path = if self.in_file {
            let path = self.settings.with_file_name("chatgpt.lock");
            fs::create_dir_all(path.parent().unwrap_or(Path::new("")))?;
            path
        } else {
            let name = digest(&self.settings.to_string_lossy());
            std::env::temp_dir().join(format!("nexus-login-{}", &name[..16]))
        };
        let file = fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        file.lock()?;
        Ok(file)
    }
}

pub(crate) fn load(keys: &dyn Keys) -> Result<Login, Error> {
    let Some(text) = read(keys, ENTRY)? else {
        return Ok(Login::default());
    };
    // The error could quote a token.
    serde_json::from_str(&text).map_err(|_| "the kept ChatGPT account is damaged".into())
}

fn digest(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A text that is too long for an entry is in parts with names that begin with that of the entry.
fn part(entry: &str, slot: &str, at: usize) -> String {
    format!("{entry} {slot}{at}")
}

/// Which parts an entry stands for: the slot, their number and the digest of the text. None if it has
/// the text itself.
fn parts(text: &str) -> Option<(&str, usize, &str)> {
    let mut words = text.split(' ');
    let (slot, count, digest) = (words.next()?, words.next()?, words.next()?);
    let count = count.parse().ok()?;
    matches!(slot, "a" | "b").then_some((slot, count, digest))
}

pub(crate) fn read(keys: &dyn Keys, entry: &str) -> Result<Option<String>, Error> {
    let mut now = keys.get(entry)?;
    // Another program can replace the parts meanwhile.
    for _ in 0..3 {
        let Some(found) = now else {
            return Ok(None);
        };
        let Some((slot, count, sum)) = parts(&found) else {
            return Ok(Some(found));
        };
        let mut text = String::new();
        for at in 0..count {
            text += &keys.get(&part(entry, slot, at))?.unwrap_or_default();
        }
        if digest(&text) == sum {
            return Ok(Some(text));
        }
        now = keys.get(entry)?;
    }
    Err("the kept sign-in is damaged".into())
}

/// Until the last step, the old text stays as it was.
pub(crate) fn write(keys: &dyn Keys, entry: &str, most: usize, text: &str) -> Result<(), Error> {
    let old = keys.get(entry)?;
    let old = old.as_deref().and_then(parts);
    if text.len() <= most {
        keys.set(entry, text)?;
    } else {
        let slot = if old.is_some_and(|(slot, ..)| slot == "a") {
            "b"
        } else {
            "a"
        };
        let (mut rest, mut count) = (text, 0);
        while !rest.is_empty() {
            let (now, later) = rest.split_at(rest.floor_char_boundary(most));
            keys.set(&part(entry, slot, count), now)?;
            rest = later;
            count += 1;
        }
        keys.set(entry, &format!("{slot} {count} {}", digest(text)))?;
    }
    if let Some((slot, count, _)) = old {
        for at in 0..count {
            if let Err(error) = keys.remove(&part(entry, slot, at)) {
                log::warn!("an old part of a sign-in stays in the system: {error}");
            }
        }
    }
    Ok(())
}

/// Nothing of it stays, also no parts of a text that could not be written as a whole.
pub(crate) fn remove(keys: &dyn Keys, entry: &str) -> Result<(), Error> {
    if keys.get(entry)?.is_some() {
        keys.remove(entry)?;
    }
    for slot in ["a", "b"] {
        for name in (0..).map(|at| part(entry, slot, at)) {
            if keys.get(&name)?.is_none() {
                break;
            }
            keys.remove(&name)?;
        }
    }
    Ok(())
}

/// Entries in a file that only the user can read.
pub(crate) struct InFile(pub(crate) PathBuf);

impl InFile {
    fn all(&self) -> Result<BTreeMap<String, String>, Error> {
        match fs::read_to_string(&self.0) {
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(BTreeMap::new()),
            text => serde_json::from_str(&text?)
                .map_err(|_| "the file with the sign-in is damaged".into()),
        }
    }

    fn change(&self, change: impl FnOnce(&mut BTreeMap<String, String>)) -> Result<(), Error> {
        let mut all = self.all()?;
        change(&mut all);
        if let Some(directory) = self.0.parent() {
            fs::create_dir_all(directory)?;
        }
        let (new, file) = create_beside(&self.0)?;
        let done = serde_json::to_writer(file, &all).map_err(Error::from);
        let done = done.and_then(|()| Ok(fs::rename(&new, &self.0)?));
        if done.is_err() {
            let _ = fs::remove_file(&new);
        }
        done
    }
}

impl Keys for InFile {
    fn get(&self, name: &str) -> Result<Option<String>, Error> {
        Ok(self.all()?.remove(name))
    }

    fn set(&self, name: &str, key: &str) -> Result<(), Error> {
        self.change(|all| {
            all.insert(name.into(), key.into());
        })
    }

    fn remove(&self, name: &str) -> Result<(), Error> {
        self.change(|all| {
            all.remove(name);
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    struct Memory {
        entries: RefCell<BTreeMap<String, String>>,
        /// Refuses everything after this many changes.
        left: Cell<Option<usize>>,
    }

    impl Keys for Memory {
        fn get(&self, name: &str) -> Result<Option<String>, Error> {
            Ok(self.entries.borrow().get(name).cloned())
        }
        fn set(&self, name: &str, key: &str) -> Result<(), Error> {
            if let Some(left) = self.left.get() {
                self.left
                    .set(Some(left.checked_sub(1).ok_or("the system says no")?));
            }
            assert!(key.len() <= 100);
            self.entries.borrow_mut().insert(name.into(), key.into());
            Ok(())
        }
        fn remove(&self, name: &str) -> Result<(), Error> {
            self.entries.borrow_mut().remove(name).ok_or("not there")?;
            Ok(())
        }
    }

    #[test]
    fn a_long_one_is_kept_in_parts_and_replaced_as_a_whole() {
        let keys = Memory::default();
        assert_eq!(read(&keys, ENTRY).unwrap(), None);
        let texts = ["一".repeat(100), "b".repeat(250), "c".repeat(101)];
        for text in &texts {
            write(&keys, ENTRY, 100, text).unwrap();
            assert_eq!(read(&keys, ENTRY).unwrap().as_ref(), Some(text));
        }
        // The entry and two parts: nothing of the earlier ones stays.
        assert_eq!(keys.entries.borrow().len(), 3);
        for left in 0..3 {
            keys.left.set(Some(left));
            assert!(write(&keys, ENTRY, 100, &"d".repeat(250)).is_err());
            assert_eq!(
                read(&keys, ENTRY).unwrap().as_ref(),
                Some(&texts[2]),
                "{left}"
            );
        }
        keys.left.set(None);
        write(&keys, ENTRY, 100, "short").unwrap();
        assert_eq!(read(&keys, ENTRY).unwrap().as_deref(), Some("short"));
        assert_eq!(keys.entries.borrow().get(ENTRY).unwrap(), "short");
        write(&keys, ENTRY, 100, &texts[1]).unwrap();
        for _ in 0..2 {
            remove(&keys, ENTRY).unwrap();
            assert!(keys.entries.borrow().is_empty());
        }
    }

    #[test]
    fn the_tokens_are_neither_printed_nor_kept_after_signing_out() {
        let mut login = Login {
            host: "urn:uuid:1".into(),
            client_id: "client".into(),
            subject: "somebody".into(),
            email: "a@example.com".into(),
            id_token: "secret-id".into(),
            access_token: "secret-access".into(),
            refresh_token: "secret-refresh".into(),
            expires: 1,
            plan_allowed: true,
            since: 1,
        };
        assert!(!format!("{login:?}").contains("secret"));
        assert!(login.pays());
        login.sign_out();
        assert!(!login.signed_in());
        let text = serde_json::to_string(&login).unwrap();
        assert!(!text.contains("secret") && text.contains("somebody"));
    }

    #[test]
    fn a_file_keeps_it_beside_the_settings_for_the_user_alone() {
        let folder = std::env::temp_dir().join(format!("nexus-login-test-{}", std::process::id()));
        let logins = Logins::in_file(&folder.join("config.json"));
        assert_eq!(logins.load().unwrap(), Login::default());
        let login = Login {
            refresh_token: "made-up".into(),
            ..Login::default()
        };
        logins.save(&login).unwrap();
        assert_eq!(logins.load().unwrap(), login);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file = fs::metadata(folder.join("chatgpt.json")).unwrap();
            assert_eq!(file.permissions().mode() & 0o777, 0o600);
        }
        fs::remove_dir_all(folder).unwrap();
    }
}
