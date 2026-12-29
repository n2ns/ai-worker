//! Where the system keeps the API keys: the Credential Manager of Windows or the keychain of macOS.

use crate::Error;
use std::path::Path;

/// A key that seems unused is not deleted: it may belong to settings that come back.
pub trait Keys {
    /// None if there is no entry of this name.
    fn get(&self, name: &str) -> Result<Option<String>, Error>;
    fn set(&self, name: &str, key: &str) -> Result<(), Error>;
    /// Only for a sign-in, and for an entry that was made a moment ago, when the settings that need it
    /// are not saved.
    fn remove(&self, name: &str) -> Result<(), Error>;
}

/// The keys that belong to this settings file. None on Linux, where the file holds them.
pub fn of(file: &Path, usual: bool) -> Option<Box<dyn Keys>> {
    // A copy with other settings, as in a test, has keys of its own.
    let service = if usual {
        "Nexus".into()
    } else {
        format!("Nexus {}", file.display())
    };
    system::open(service)
}

#[cfg(windows)]
mod system {
    use super::Keys;
    use crate::Error;
    use nexus_language::tr;
    use std::{io, ptr::null_mut, slice};
    use windows_sys::Win32::{
        Foundation::ERROR_NOT_FOUND,
        Security::Credentials::{
            CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC,
            CREDENTIALW, CredDeleteW, CredFree, CredReadW, CredWriteW,
        },
    };

    struct Credentials {
        service: String,
    }

    pub fn open(service: String) -> Option<Box<dyn Keys>> {
        Some(Box::new(Credentials { service }))
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    impl Credentials {
        /// `scripts/windows-test.sh` looks for this name.
        fn target(&self, name: &str) -> Vec<u16> {
            wide(&format!("{}/{name}", self.service))
        }
    }

    impl Keys for Credentials {
        fn get(&self, name: &str) -> Result<Option<String>, Error> {
            let target = self.target(name);
            let mut found: *mut CREDENTIALW = null_mut();
            // SAFETY: The name ends with a zero, and `found` is a place for the result.
            if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut found) } == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
                    return Ok(None);
                }
                return Err(error.into());
            }
            // SAFETY: After success it points to a credential, whose blob has this size. Both are
            // valid until they are freed, which happens once.
            let key = unsafe {
                let size = (*found).CredentialBlobSize as usize;
                let blob = if size == 0 {
                    &[]
                } else {
                    slice::from_raw_parts((*found).CredentialBlob, size)
                };
                let key = blob.to_vec();
                CredFree(found.cast());
                key
            };
            Ok(Some(String::from_utf8(key)?))
        }

        fn set(&self, name: &str, key: &str) -> Result<(), Error> {
            let most = CRED_MAX_CREDENTIAL_BLOB_SIZE as usize;
            // The error of the system does not say so.
            if key.len() > most {
                return Err(tr!(
                    "密钥太长，最多 {most} 字节",
                    "The key is too long. The limit is {most} bytes"
                )
                .into());
            }
            let mut target = self.target(name);
            let mut blob = key.as_bytes().to_vec();
            let credential = CREDENTIALW {
                Type: CRED_TYPE_GENERIC,
                TargetName: target.as_mut_ptr(),
                CredentialBlobSize: blob.len() as u32,
                CredentialBlob: blob.as_mut_ptr(),
                // Without a name of the user, which may not be as long as the target.
                Persist: CRED_PERSIST_LOCAL_MACHINE,
                ..Default::default()
            };
            // SAFETY: All pointers are valid during the call, and the texts end with a zero.
            if unsafe { CredWriteW(&credential, 0) } == 0 {
                return Err(io::Error::last_os_error().into());
            }
            Ok(())
        }

        fn remove(&self, name: &str) -> Result<(), Error> {
            let target = self.target(name);
            // SAFETY: The name ends with a zero.
            if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
                return Err(io::Error::last_os_error().into());
            }
            Ok(())
        }
    }
}

#[cfg(target_os = "macos")]
mod system {
    use super::Keys;
    use crate::Error;
    use security_framework::passwords::{
        delete_generic_password, get_generic_password, set_generic_password,
    };

    /// errSecItemNotFound
    const NOT_FOUND: i32 = -25300;

    struct Keychain {
        service: String,
    }

    pub fn open(service: String) -> Option<Box<dyn Keys>> {
        Some(Box::new(Keychain { service }))
    }

    impl Keys for Keychain {
        fn get(&self, name: &str) -> Result<Option<String>, Error> {
            match get_generic_password(&self.service, name) {
                Err(error) if error.code() == NOT_FOUND => Ok(None),
                key => Ok(Some(String::from_utf8(key?)?)),
            }
        }

        fn set(&self, name: &str, key: &str) -> Result<(), Error> {
            Ok(set_generic_password(&self.service, name, key.as_bytes())?)
        }

        fn remove(&self, name: &str) -> Result<(), Error> {
            Ok(delete_generic_password(&self.service, name)?)
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod system {
    use super::Keys;

    pub fn open(_service: String) -> Option<Box<dyn Keys>> {
        None
    }
}

#[cfg(all(test, any(windows, target_os = "macos")))]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn the_name_may_be_long_but_not_the_key() {
        let keys = of(
            Path::new(&format!("test-long-{}", std::process::id())),
            false,
        )
        .unwrap();
        let name = format!("one https://example.com/{}", "x".repeat(600));
        keys.set(&name, "made-up").unwrap();
        assert_eq!(keys.get(&name).unwrap().as_deref(), Some("made-up"));
        let error = keys.set(&name, &"k".repeat(2561)).unwrap_err().to_string();
        keys.set(&name, &"k".repeat(2560)).unwrap();
        keys.remove(&name).unwrap();
        assert!(error.contains("2560"), "{error}");
    }

    #[test]
    fn the_system_keeps_a_key() {
        let file = format!("test-{}", std::process::id());
        let keys = of(Path::new(&file), false).unwrap();
        for key in ["made-up", "密钥"] {
            keys.set("one https://example.com", key).unwrap();
            let kept = keys.get("one https://example.com").unwrap();
            assert_eq!(kept.as_deref(), Some(key));
        }
        assert!(keys.get("one").unwrap().is_none());
        let other = of(Path::new("another-test"), false).unwrap();
        assert!(other.get("one https://example.com").unwrap().is_none());
        keys.remove("one https://example.com").unwrap();
        assert!(keys.get("one https://example.com").unwrap().is_none());
    }
}
