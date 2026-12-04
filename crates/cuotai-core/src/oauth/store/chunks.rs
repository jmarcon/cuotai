//! A token larger than one vault entry, split across several entries.
//!
//! Windows Credential Manager keeps at most 2560 bytes per credential, and
//! `keyring` writes a password as UTF-16, so one entry holds at most 1280
//! UTF-16 units. A ChatGPT/Codex sign-in (an access token, an id token and a
//! refresh token, all JWT-sized) is larger than that. So a payload over the
//! limit is written as numbered chunk entries, and the entry under the
//! credential id holds only a manifest naming them. A payload that fits is
//! written as before, so existing entries stay readable.
//!
//! The chunks alternate between two slots (`a`, `b`): a save writes the new
//! chunks into the slot the current manifest does not use, then points the
//! manifest at them, then deletes the old slot. A save interrupted halfway
//! leaves the previous token whole, which matters when a refresh rotates
//! the refresh token.
//!
//! Chunk keys are `<id>.<slot><index>`. [`super::validate_id`] refuses a dot
//! in an id, so a chunk key never collides with a credential id. Every chunk
//! lives under the same vault service, so a service-wide erase removes them
//! too.

use super::{OAuthError, TOKEN_UNREADABLE};

/// UTF-16 units one Windows credential holds (2560 bytes / 2).
pub(super) const WINDOWS_ENTRY_UNITS: usize = 1280;

/// Most chunks a payload may use; a larger payload is refused as too large.
const MAX_CHUNKS: usize = 32;

/// Start of a manifest. A stored token is JSON and starts with `{`.
const MANIFEST_PREFIX: &str = "cuotai-chunks:1:";

/// Raw access to the entries of one vault service.
pub(super) trait Entries {
    fn get(&self, key: &str) -> Result<Option<String>, OAuthError>;
    fn set(&self, key: &str, value: &str) -> Result<(), OAuthError>;
    /// Removing a missing entry succeeds.
    fn remove(&self, key: &str) -> Result<(), OAuthError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Manifest {
    slot: char,
    count: usize,
}

impl Manifest {
    fn parse(raw: &str) -> Option<Self> {
        let rest = raw.strip_prefix(MANIFEST_PREFIX)?;
        let (slot, count) = rest.split_once(':')?;
        let slot = match slot {
            "a" => 'a',
            "b" => 'b',
            _ => return None,
        };
        let count = count.parse().ok()?;
        (1..=MAX_CHUNKS)
            .contains(&count)
            .then_some(Self { slot, count })
    }

    fn render(self) -> String {
        format!("{MANIFEST_PREFIX}{}:{}", self.slot, self.count)
    }

    fn keys(self, id: &str) -> impl Iterator<Item = String> + '_ {
        (0..self.count).map(move |index| chunk_key(id, self.slot, index))
    }
}

fn chunk_key(id: &str, slot: char, index: usize) -> String {
    format!("{id}.{slot}{index}")
}

/// Fixed text for a payload too large even when split.
pub(super) fn too_long() -> OAuthError {
    OAuthError::Storage(crate::text::Localized::fixed(
        "oauth_error.store.too_long",
        "This credential is too large for the system vault.",
    ))
}

fn unreadable() -> OAuthError {
    OAuthError::Storage(crate::text::Localized::fixed(
        TOKEN_UNREADABLE,
        "Stored OAuth token is unreadable; sign in again to relink the account.",
    ))
}

/// Split `payload` into pieces of at most `units` UTF-16 units, never
/// inside a character.
fn split(payload: &str, units: usize) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut start = 0;
    let mut used = 0;
    for (at, c) in payload.char_indices() {
        if used + c.len_utf16() > units {
            pieces.push(&payload[start..at]);
            start = at;
            used = 0;
        }
        used += c.len_utf16();
    }
    if start < payload.len() {
        pieces.push(&payload[start..]);
    }
    pieces
}

/// The manifest stored under `id`, if the entry holds one. A failed read is
/// an error; a missing entry or a plain token is `None`.
fn manifest(entries: &dyn Entries, id: &str) -> Result<Option<Manifest>, OAuthError> {
    Ok(entries.get(id)?.as_deref().and_then(Manifest::parse))
}

/// Best-effort removal of chunks no manifest points at any more.
fn remove_chunks(entries: &dyn Entries, id: &str, manifest: Manifest) {
    for key in manifest.keys(id) {
        let _ = entries.remove(&key);
    }
}

/// Read the payload stored under `id`, joining its chunks when it was split.
pub(super) fn load(entries: &dyn Entries, id: &str) -> Result<Option<String>, OAuthError> {
    let Some(raw) = entries.get(id)? else {
        return Ok(None);
    };
    if !raw.starts_with(MANIFEST_PREFIX) {
        return Ok(Some(raw));
    }
    let manifest = Manifest::parse(&raw).ok_or_else(unreadable)?;
    let mut payload = String::new();
    for key in manifest.keys(id) {
        payload.push_str(&entries.get(&key)?.ok_or_else(unreadable)?);
    }
    Ok(Some(payload))
}

/// Store `payload` under `id`. With `limit` (UTF-16 units per entry), a
/// payload over it is split; without one it is always one entry.
pub(super) fn save(
    entries: &dyn Entries,
    id: &str,
    payload: &str,
    limit: Option<usize>,
) -> Result<(), OAuthError> {
    let old = manifest(entries, id).unwrap_or(None);
    let fits = limit.is_none_or(|units| payload.encode_utf16().count() <= units);
    if fits {
        entries.set(id, payload)?;
        if let Some(old) = old {
            remove_chunks(entries, id, old);
        }
        return Ok(());
    }
    let units = limit.unwrap_or(usize::MAX);
    let pieces = split(payload, units);
    if pieces.len() > MAX_CHUNKS {
        return Err(too_long());
    }
    let new = Manifest {
        slot: if old.is_some_and(|old| old.slot == 'a') {
            'b'
        } else {
            'a'
        },
        count: pieces.len(),
    };
    for (index, piece) in pieces.iter().enumerate() {
        if let Err(error) = entries.set(&chunk_key(id, new.slot, index), piece) {
            remove_chunks(entries, id, new);
            return Err(error);
        }
    }
    if let Err(error) = entries.set(id, &new.render()) {
        remove_chunks(entries, id, new);
        return Err(error);
    }
    if let Some(old) = old {
        remove_chunks(entries, id, old);
    }
    Ok(())
}

/// Remove the entry under `id` and its chunks.
pub(super) fn delete(entries: &dyn Entries, id: &str) -> Result<(), OAuthError> {
    if let Ok(Some(manifest)) = manifest(entries, id) {
        for key in manifest.keys(id) {
            entries.remove(&key)?;
        }
    }
    entries.remove(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    /// An in-memory vault that refuses values over `limit` UTF-16 units,
    /// like Windows Credential Manager, and can fail the n-th write.
    struct Vault {
        map: RefCell<BTreeMap<String, String>>,
        limit: usize,
        fail_write: RefCell<Option<usize>>,
    }

    impl Vault {
        fn new(limit: usize) -> Self {
            Self {
                map: RefCell::new(BTreeMap::new()),
                limit,
                fail_write: RefCell::new(None),
            }
        }
        fn keys(&self) -> Vec<String> {
            self.map.borrow().keys().cloned().collect()
        }
    }

    impl Entries for Vault {
        fn get(&self, key: &str) -> Result<Option<String>, OAuthError> {
            Ok(self.map.borrow().get(key).cloned())
        }
        fn set(&self, key: &str, value: &str) -> Result<(), OAuthError> {
            let mut fail = self.fail_write.borrow_mut();
            if let Some(n) = fail.as_mut() {
                if *n == 0 {
                    return Err(too_long());
                }
                *n -= 1;
            }
            if value.encode_utf16().count() > self.limit {
                return Err(too_long());
            }
            self.map.borrow_mut().insert(key.into(), value.into());
            Ok(())
        }
        fn remove(&self, key: &str) -> Result<(), OAuthError> {
            self.map.borrow_mut().remove(key);
            Ok(())
        }
    }

    fn big(len: usize) -> String {
        let mut s = String::from("{\"access_token\":\"");
        while s.len() < len {
            s.push_str("abcdefghéij€klmnop");
        }
        s.push_str("\"}");
        s
    }

    #[test]
    fn a_small_payload_is_one_plain_entry() {
        let vault = Vault::new(100);
        save(&vault, "id", "{\"a\":1}", Some(100)).unwrap();
        assert_eq!(vault.keys(), vec!["id"]);
        assert_eq!(load(&vault, "id").unwrap().as_deref(), Some("{\"a\":1}"));
    }

    #[test]
    fn a_large_payload_round_trips_in_chunks_within_the_limit() {
        let vault = Vault::new(100);
        let payload = big(1000);
        save(&vault, "id", &payload, Some(100)).unwrap();
        assert!(vault.keys().len() > 2);
        assert_eq!(load(&vault, "id").unwrap(), Some(payload));
    }

    #[test]
    fn a_codex_sized_payload_fits_the_windows_limit() {
        let vault = Vault::new(WINDOWS_ENTRY_UNITS);
        let payload = big(6000);
        save(&vault, "id", &payload, Some(WINDOWS_ENTRY_UNITS)).unwrap();
        assert_eq!(load(&vault, "id").unwrap(), Some(payload));
    }

    #[test]
    fn saves_alternate_slots_and_leave_no_stale_chunks() {
        let vault = Vault::new(100);
        save(&vault, "id", &big(1000), Some(100)).unwrap();
        assert!(vault.keys().iter().any(|k| k == "id.a0"));
        save(&vault, "id", &big(300), Some(100)).unwrap();
        assert!(vault.keys().iter().all(|k| !k.starts_with("id.a")));
        assert!(vault.keys().iter().any(|k| k == "id.b0"));
        save(&vault, "id", "{}", Some(100)).unwrap();
        assert_eq!(vault.keys(), vec!["id"]);
    }

    #[test]
    fn an_interrupted_save_keeps_the_previous_token() {
        let vault = Vault::new(100);
        let first = big(500);
        save(&vault, "id", &first, Some(100)).unwrap();
        *vault.fail_write.borrow_mut() = Some(2);
        assert!(save(&vault, "id", &big(900), Some(100)).is_err());
        *vault.fail_write.borrow_mut() = None;
        assert_eq!(load(&vault, "id").unwrap(), Some(first));
        assert!(vault.keys().iter().all(|k| !k.starts_with("id.b")));
    }

    #[test]
    fn delete_removes_the_chunks() {
        let vault = Vault::new(100);
        save(&vault, "id", &big(1000), Some(100)).unwrap();
        save(&vault, "other", "{}", Some(100)).unwrap();
        delete(&vault, "id").unwrap();
        assert_eq!(vault.keys(), vec!["other"]);
        assert_eq!(load(&vault, "id").unwrap(), None);
    }

    #[test]
    fn a_missing_chunk_reads_as_unreadable() {
        let vault = Vault::new(100);
        save(&vault, "id", &big(1000), Some(100)).unwrap();
        vault.remove("id.a1").unwrap();
        let Err(OAuthError::Storage(text)) = load(&vault, "id") else {
            panic!("a storage error");
        };
        assert_eq!(text.id, TOKEN_UNREADABLE);
    }

    #[test]
    fn a_payload_over_the_chunk_budget_is_too_long() {
        let vault = Vault::new(10);
        let Err(OAuthError::Storage(text)) = save(&vault, "id", &big(1000), Some(10)) else {
            panic!("a storage error");
        };
        assert_eq!(text.id, "oauth_error.store.too_long");
        assert!(vault.keys().is_empty());
    }

    #[test]
    fn without_a_limit_the_payload_is_never_split() {
        let vault = Vault::new(usize::MAX);
        save(&vault, "id", &big(5000), None).unwrap();
        assert_eq!(vault.keys(), vec!["id"]);
    }

    #[test]
    fn split_never_cuts_a_character_and_respects_units() {
        let payload = "a€😀b".repeat(50);
        for piece in split(&payload, 7) {
            assert!(piece.encode_utf16().count() <= 7);
        }
        assert_eq!(split(&payload, 7).concat(), payload);
    }
}
