//! Only the Worker for this machine, from the signed component list.
use aws_lc_rs::{
    digest::{Context, SHA256},
    signature::{ED25519, UnparsedPublicKey},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::blocking::Client;
use serde_json::Value;
use std::{
    io::{Read, Write},
    path::Path,
    time::Duration,
};
use tempfile::TempPath;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub const VERSION: &str = match option_env!("NEXUS_WORKER_VERSION") {
    Some(v) if !v.is_empty() => v,
    _ => env!("CARGO_PKG_VERSION"),
};

pub fn address() -> Option<&'static str> {
    option_env!("NEXUS_UPDATE_URL").filter(|s| !s.trim().is_empty())
}

fn platform() -> Result<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Ok("worker-windows-x64"),
        ("macos", "aarch64") => Ok("worker-macos-arm64"),
        ("linux", "x86_64") => Ok("worker-linux-x64"),
        ("linux", "aarch64") => Ok("worker-linux-arm64"),
        _ => Err("no Worker releases for this platform".into()),
    }
}

fn numbers(version: &str) -> Result<[u64; 3]> {
    let mut parts = version.split('.');
    let mut next = || {
        parts
            .next()
            .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|n| n.parse().ok())
            .ok_or("invalid Worker version")
    };
    let parsed = [next()?, next()?, next()?];
    if parts.next().is_some() {
        return Err("invalid Worker version".into());
    }
    Ok(parsed)
}

fn contract() -> Result<u64> {
    let hook: Value = serde_json::from_str(include_str!("../../contract/hook.json"))?;
    hook["contractVersion"]
        .as_u64()
        .ok_or_else(|| "invalid hook contract".into())
}

pub struct Release {
    pub version: String,
    file: String,
    size: u64,
    sha256: String,
}

fn signed(raw: &[u8], signature: &[u8], key: &[u8], installed: &str) -> Result<Option<Release>> {
    let signature = STANDARD.decode(std::str::from_utf8(signature)?.trim())?;
    UnparsedPublicKey::new(&ED25519, key)
        .verify(raw, &signature)
        .map_err(|_| "invalid Worker release signature")?;
    let list: Value = serde_json::from_slice(raw)?;
    let Some(entry) = list
        .as_object()
        .ok_or("invalid release list")?
        .get(platform()?)
    else {
        return Ok(None);
    };
    let version = entry["version"].as_str().ok_or("missing Worker version")?;
    if numbers(version)? <= numbers(installed)? {
        return Ok(None);
    }
    if entry["contractVersion"].as_u64() != Some(contract()?) {
        return Err("incompatible Worker contract".into());
    }
    let file = entry["file"].as_str().ok_or("missing Worker file")?;
    let sha256 = entry["sha256"].as_str().ok_or("missing Worker digest")?;
    let size = entry["size"].as_u64().ok_or("missing Worker size")?;
    if size == 0
        || matches!(file, "" | "." | "..")
        || file.contains(['/', '\\', '?', '#', '%'])
        || sha256.len() != 64
        || !sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || !entry["notes"]["zh"].is_string()
        || !entry["notes"]["en"].is_string()
    {
        return Err("invalid Worker release".into());
    }
    Ok(Some(Release {
        version: version.into(),
        file: file.into(),
        size,
        sha256: sha256.into(),
    }))
}

pub struct Source {
    url: &'static str,
    client: Client,
}

impl Source {
    pub fn new() -> Result<Self> {
        let url = address().ok_or("this Worker was built without an update address")?;
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self {
            url: url.trim_end_matches('/'),
            client,
        })
    }

    fn get(&self, file: &str, seconds: u64) -> Result<impl Read> {
        Ok(self
            .client
            .get(format!("{}/{file}", self.url))
            .timeout(Duration::from_secs(seconds))
            .send()
            .and_then(|r| r.error_for_status())
            .map_err(|error| error.without_url())?)
    }

    pub fn check(&self, installed: &str) -> Result<Option<Release>> {
        let schema: Value = serde_json::from_str(include_str!("../../contract/release.json"))?;
        let key = STANDARD.decode(schema["publicKey"].as_str().ok_or("missing release key")?)?;
        let mut raw = vec![];
        let mut sig = vec![];
        self.get("release.json", 20)?
            .take(1 << 20)
            .read_to_end(&mut raw)?;
        self.get("release.json.sig", 20)?
            .take(1024)
            .read_to_end(&mut sig)?;
        signed(&raw, &sig, &key, installed)
    }

    pub fn download(&self, entry: &Release, exe: &Path) -> Result<TempPath> {
        entry.save(self.get(&entry.file, 300)?, exe)
    }
}

impl Release {
    fn save(&self, mut body: impl Read, exe: &Path) -> Result<TempPath> {
        let mut file = tempfile::Builder::new()
            .prefix(".worker-")
            .suffix(std::env::consts::EXE_SUFFIX)
            .tempfile_in(exe.parent().ok_or("missing Worker directory")?)?;
        let mut hash = Context::new(&SHA256);
        let mut left = self.size;
        let mut buf = [0; 64 * 1024];
        loop {
            let n = body.read(&mut buf)?;
            if n == 0 {
                break;
            }
            left = left
                .checked_sub(n as u64)
                .ok_or("Worker download too large")?;
            hash.update(&buf[..n]);
            file.write_all(&buf[..n])?;
        }
        let digest: String = hash
            .finish()
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if left != 0 || digest != self.sha256 {
            return Err("Worker size or SHA-256 mismatch".into());
        }
        #[cfg(unix)]
        file.as_file()
            .set_permissions(exe.metadata()?.permissions())?;
        file.as_file().sync_all()?;
        Ok(file.into_temp_path())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::{
        digest::digest,
        signature::{Ed25519KeyPair, KeyPair},
    };
    use serde_json::json;

    #[test]
    fn only_signed_compatible_newer_worker_bytes_are_executable() {
        let pair = Ed25519KeyPair::generate().unwrap();
        let data = b"next";
        let hash: String = digest(&SHA256, data)
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let platform = platform().unwrap();
        let mut list = json!({platform: {
            "version": "1.10.0", "file": "worker", "size": data.len(), "sha256": hash,
            "contractVersion": contract().unwrap(), "notes": {"zh": "", "en": ""}
        }});
        let key = pair.public_key().as_ref();
        let raw = serde_json::to_vec(&list).unwrap();
        let sign = |bytes: &[u8]| STANDARD.encode(pair.sign(bytes).as_ref()).into_bytes();
        let sig = sign(&raw);

        assert!(signed(b"{}", &sig, key, "1.9.0").is_err());
        assert!(signed(&raw, &sig, key, "1.10.0").unwrap().is_none());
        assert!(signed(&raw, &sig, key, "2.0.0").unwrap().is_none());
        let next = signed(&raw, &sig, key, "1.9.0").unwrap().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("nexus-worker");
        std::fs::write(&exe, b"old").unwrap();
        assert!(next.save(&data[..3], &exe).is_err());
        assert!(next.save(&b"xxxx"[..], &exe).is_err());
        assert!(next.save(&b"next!"[..], &exe).is_err());
        let staged = next.save(&data[..], &exe).unwrap();
        assert_eq!(std::fs::read(&staged).unwrap(), data);
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");

        for (field, value) in [
            ("file", json!("../bad")),
            ("version", json!("v1.10.0")),
            ("contractVersion", json!(contract().unwrap() + 1)),
        ] {
            let old = std::mem::replace(&mut list[platform][field], value);
            let bytes = serde_json::to_vec(&list).unwrap();
            assert!(signed(&bytes, &sign(&bytes), key, "1.9.0").is_err());
            list[platform][field] = old;
        }
    }
}
