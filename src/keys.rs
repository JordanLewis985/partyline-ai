//! The keys of AI services, in a file of their own, so that the settings can be
//! shown to someone without giving them away. On Windows they are encrypted for
//! this person's account. Elsewhere the file can only be read by its owner,
//! which is how the AIs' own programs keep their sign-in as well.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use crate::config;

static CHANGING: Mutex<()> = Mutex::new(());

fn path() -> PathBuf {
    config::home().join("keys.json")
}

fn all() -> Result<BTreeMap<String, String>> {
    match std::fs::read_to_string(path()) {
        Ok(text) => serde_json::from_str(&text).context("keys.json is damaged"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e).context("reading keys.json"),
    }
}

/// The key of an AI, if it has one.
pub fn get(id: &str) -> Result<Option<String>> {
    let Some(saved) = all()?.remove(id) else {
        return Ok(None);
    };
    let key = STANDARD.decode(saved).ok().and_then(|b| system::open(&b));
    let key = key.and_then(|b| String::from_utf8(b).ok());
    // It was encrypted on another computer or for another account.
    let key = key.context("its saved key cannot be read here, so please add the AI again")?;
    Ok(Some(key))
}

/// Saves the key of an AI, or removes it.
pub fn set(id: &str, key: Option<&str>) -> Result<()> {
    let _one = CHANGING.lock().unwrap_or_else(|e| e.into_inner());
    let mut keys = all()?;
    match key {
        Some(key) => {
            let Some(closed) = system::close(key.as_bytes()) else {
                bail!("the system could not encrypt the key");
            };
            keys.insert(id.into(), STANDARD.encode(closed));
        }
        None if keys.remove(id).is_none() => return Ok(()),
        None => {}
    }
    config::write_private(&path(), serde_json::to_string_pretty(&keys)?.as_bytes())
}

#[cfg(windows)]
mod system {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };

    fn run(bytes: &[u8], protect: bool) -> Option<Vec<u8>> {
        let given = CRYPT_INTEGER_BLOB {
            cbData: bytes.len().try_into().ok()?,
            pbData: bytes.as_ptr().cast_mut(),
        };
        let mut made = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        let change = if protect {
            |given: *const _, made: *mut _| {
                let none = std::ptr::null();
                // SAFETY: both point to blobs that live until the call is over,
                // and everything else may be left out.
                unsafe {
                    CryptProtectData(
                        given,
                        none,
                        none.cast(),
                        none.cast(),
                        none.cast(),
                        CRYPTPROTECT_UI_FORBIDDEN,
                        made,
                    )
                }
            }
        } else {
            |given: *const _, made: *mut _| {
                let none = std::ptr::null();
                // SAFETY: as above.
                unsafe {
                    CryptUnprotectData(
                        given,
                        std::ptr::null_mut(),
                        none,
                        none.cast(),
                        none.cast(),
                        CRYPTPROTECT_UI_FORBIDDEN,
                        made,
                    )
                }
            }
        };
        if change(&given, &mut made) == 0 || made.pbData.is_null() {
            return None;
        }
        // SAFETY: Windows filled the blob, and it is freed once, after copying.
        unsafe {
            let bytes = std::slice::from_raw_parts(made.pbData, made.cbData as usize).to_vec();
            LocalFree(made.pbData.cast());
            Some(bytes)
        }
    }

    pub fn close(bytes: &[u8]) -> Option<Vec<u8>> {
        run(bytes, true)
    }

    pub fn open(bytes: &[u8]) -> Option<Vec<u8>> {
        run(bytes, false)
    }
}

#[cfg(not(windows))]
mod system {
    pub fn close(bytes: &[u8]) -> Option<Vec<u8>> {
        Some(bytes.to_vec())
    }

    pub fn open(bytes: &[u8]) -> Option<Vec<u8>> {
        Some(bytes.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::system;

    #[test]
    fn a_key_comes_back_the_way_it_was() {
        let closed = system::close(b"not-a-real-key").unwrap();
        assert_eq!(system::open(&closed).unwrap(), b"not-a-real-key");
        #[cfg(windows)]
        {
            assert!(!closed.windows(4).any(|part| part == b"real"));
            assert!(system::open(b"not-a-real-key").is_none());
        }
    }
}
