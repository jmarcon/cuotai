//! Secure storage seam for OAuth tokens.
//!
//! `TokenStore` abstracts where refresh/access tokens live so the same core
//! can back the TUI today and the native macOS app later. The provided
//! `SystemTokenStore` writes to the platform-native secure store via the
//! `keyring` crate (macOS Keychain, Windows Credential Manager, Linux Secret
//! Service). There is deliberately **no** automatic plaintext fallback.
//! An explicit SQLite development store is available only with debug assertions;
//! release builds reject it before filesystem access.
//!
//! All methods are synchronous and may block on OS IPC; async callers must
//! run them via `tokio::task::spawn_blocking` (the manager does this).
//!
//! Security notes:
//! - Tokens are serialized to JSON internally; that payload and any parse
//!   error are never logged or surfaced. Store errors use fixed strings.
//! - `OAuthToken` intentionally has no `Debug` impl.
//! - On macOS, the first save/access may trigger a Keychain access prompt.

use super::{OAuthError, OAuthToken};

mod chunks;
#[cfg(debug_assertions)]
pub(crate) mod sqlite_dev;

/// A release build refuses every use of the development store with this
/// fixed text, before any filesystem access.
#[cfg(not(debug_assertions))]
pub(crate) fn development_only() -> crate::text::Localized {
    crate::text::Localized::fixed(
        "oauth_error.store.sqlite_dev_only",
        "Credential SQLite is allowed only in development builds; release requires the system vault.",
    )
}

/// Explicit plaintext development store; unavailable in release builds.
pub(crate) fn development_store(
    path: &std::path::Path,
) -> Result<std::sync::Arc<dyn TokenStore>, OAuthError> {
    #[cfg(debug_assertions)]
    {
        Ok(std::sync::Arc::new(sqlite_dev::SqliteDevStore::open(path)?))
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = path;
        Err(OAuthError::Configuration(development_only()))
    }
}

/// Keychain/credential-store service namespace for all Cuotai OAuth tokens.
const SERVICE_NAME: &str = "cuotai.oauth";

/// Maximum accepted length for a credential id. Ids are locally generated
/// random identifiers (UUID or hex), never user data and never a token.
const MAX_ID_LEN: usize = 128;

/// Synchronous, thread-safe storage for OAuth tokens.
///
/// Implementations must be usable from blocking threads (`Send + Sync`).
/// This seam lets the future macOS app share the same storage behavior.
pub trait TokenStore: Send + Sync {
    /// Load the token stored under `id`, or `Ok(None)` if no entry exists.
    fn load(&self, id: &str) -> Result<Option<OAuthToken>, OAuthError>;
    /// Persist `token` under `id`, replacing any existing entry.
    fn save(&self, id: &str, token: &OAuthToken) -> Result<(), OAuthError>;
    /// [`Self::save`] that also tells the vault index what the entry is and
    /// which file owns it (2026-11 re-validation F1/F2). Only
    /// [`super::vault_index::IndexedStore`] records the tag; a wrapper that
    /// does not forward it leaves the entry untagged, which is never pruned
    /// in bulk.
    fn save_tagged(
        &self,
        id: &str,
        token: &OAuthToken,
        tag: &super::vault_index::EntryTag,
    ) -> Result<(), OAuthError> {
        let _ = tag;
        self.save(id, token)
    }
    /// Remove the entry for `id`. Deleting a missing entry succeeds.
    fn delete(&self, id: &str) -> Result<(), OAuthError>;
}

/// Validate that `id` is a locally generated opaque identifier:
/// nonempty, bounded, alphanumeric plus `-` and `_` only. This keeps
/// Keychain account names well-formed and prevents arbitrary user input
/// (or, worst case, token material) from becoming a key.
pub(super) fn validate_id(id: &str) -> Result<&str, OAuthError> {
    let ok = !id.is_empty()
        && id.len() <= MAX_ID_LEN
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if ok {
        Ok(id)
    } else {
        Err(OAuthError::Configuration(crate::text::Localized::fixed(
            "oauth_error.store.invalid_credential_id",
            "OAuth credential id is missing or invalid; relink the account in the wizard.",
        )))
    }
}

/// Serialize a token for storage. Failure to serialize a well-formed struct
/// is an internal error, not user-recoverable.
fn encode(token: &OAuthToken) -> Result<String, OAuthError> {
    serde_json::to_string(token).map_err(|_| {
        OAuthError::Storage(crate::text::Localized::fixed(
            "oauth_error.store.token_encode_failed",
            "Failed to encode the OAuth token.",
        ))
    })
}

/// Note id of a stored token that no longer decodes. Unlike a vault failure,
/// a new login can replace it.
pub(super) const TOKEN_UNREADABLE: &str = "oauth_error.store.token_unreadable";

/// Deserialize a stored token. The raw payload and the parser's error text
/// are intentionally discarded so no token material can leak via messages.
fn decode(raw: &str) -> Result<OAuthToken, OAuthError> {
    serde_json::from_str(raw).map_err(|_| {
        OAuthError::Storage(crate::text::Localized::fixed(
            TOKEN_UNREADABLE,
            "Stored OAuth token is unreadable; sign in again to relink the account.",
        ))
    })
}

/// Token store backed by the platform-native secure credential store.
///
/// Compile-time platform gating: `SystemTokenStore` only exists on targets
/// where a real secure backend is compiled in. Other targets get no
/// implementation, so the failure surfaces at build time rather than as a
/// runtime plaintext fallback.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemTokenStore;

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
impl SystemTokenStore {
    pub fn new() -> Self {
        SystemTokenStore
    }

    /// Validate `id` and verify the native credential store initialized
    /// successfully. Backend error text is never surfaced.
    fn checked(id: &str) -> Result<&str, OAuthError> {
        let id = validate_id(id)?;
        if keyring::v1::Entry::store_status().is_err() {
            return Err(storage_error());
        }
        Ok(id)
    }

    /// PRD 0052 RF5.4: delete every entry of the vault service `service`
    /// (`cuotai.oauth`, `cuotai.serve`), found by the platform vault's own
    /// search, so entries no configuration or index names go too. Returns
    /// how many were deleted; `Err` when the vault is unavailable or cannot
    /// search (nothing is then reported as erased). No id or value is read
    /// or returned.
    pub fn delete_service(service: &str) -> Result<usize, OAuthError> {
        let entries = Self::search_service(service)?;
        let mut deleted = 0;
        for entry in entries {
            // Only entries whose service is exactly `service` (a Windows
            // pattern could match a longer name).
            if entry
                .get_specifiers()
                .is_some_and(|(found, _)| found == service)
            {
                match entry.delete_credential() {
                    Ok(()) => deleted += 1,
                    Err(keyring_core::Error::NoEntry) => {}
                    Err(_) => return Err(storage_error()),
                }
            }
        }
        Ok(deleted)
    }

    /// PRD 0046 RF4.1: whether the platform vault initialized, without
    /// opening, searching or reading any entry.
    pub fn available() -> bool {
        keyring::v1::Entry::store_status().is_ok()
    }

    /// PRD 0052 RF5.4 preflight: whether the vault can enumerate `service`.
    pub fn can_search(service: &str) -> bool {
        Self::search_service(service).is_ok()
    }

    fn search_service(service: &str) -> Result<Vec<keyring_core::Entry>, OAuthError> {
        if keyring::v1::Entry::store_status().is_err() {
            return Err(storage_error());
        }
        let pattern = format!(r"\.{}$", regex::escape(service));
        let mut spec = std::collections::HashMap::new();
        if cfg!(target_os = "windows") {
            // Windows targets read `<user>.<service>`.
            spec.insert("pattern", pattern.as_str());
        } else {
            spec.insert("service", service);
        }
        keyring_core::Entry::search(&spec).map_err(|_| storage_error())
    }
}

/// Fixed, platform-appropriate message (PT-BR, user-facing) for when secure
/// storage is unavailable or a backend operation fails. Contains no server
/// output, no payload, and no backend error text: backend error strings can
/// contain store-specific detail we do not control, so they are never
/// propagated.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn storage_error() -> OAuthError {
    #[cfg(target_os = "macos")]
    {
        OAuthError::Storage(crate::text::Localized::fixed(
            "oauth_error.store.macos_keychain_unavailable",
            "macOS Keychain is unavailable or access was denied; unlock the login keychain and try again.",
        ))
    }
    #[cfg(target_os = "windows")]
    {
        OAuthError::Storage(crate::text::Localized::fixed(
            "oauth_error.store.windows_credential_manager_unavailable",
            "Windows Credential Manager is unavailable; check the service is running and try again.",
        ))
    }
    #[cfg(target_os = "linux")]
    {
        OAuthError::Storage(crate::text::Localized::fixed(
            "oauth_error.store.linux_secret_service_unavailable",
            "No Secret Service provider available; start GNOME Keyring or KWallet (with a D-Bus session) and try again.",
        ))
    }
}

/// A refused vault write: an entry larger than the vault accepts (Windows
/// Credential Manager keeps at most 2560 bytes, which [`chunks`] splits
/// around; this remains for a payload over its chunk budget) says so; anything else is
/// the vault being unavailable. Never carries the value.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn save_error(error: &keyring::v1::Error) -> OAuthError {
    match error {
        keyring::v1::Error::TooLong(..) => chunks::too_long(),
        _ => storage_error(),
    }
}

/// UTF-16 units one entry of the platform vault holds, when it is small
/// enough for a token to need splitting ([`chunks`]): only Windows.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
const ENTRY_UNITS: Option<usize> = if cfg!(target_os = "windows") {
    Some(chunks::WINDOWS_ENTRY_UNITS)
} else {
    None
};

/// The entries of [`SERVICE_NAME`] in the platform vault, by key. Keys are
/// a validated credential id or a chunk key derived from one.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
struct VaultEntries;

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
impl chunks::Entries for VaultEntries {
    fn get(&self, key: &str) -> Result<Option<String>, OAuthError> {
        let entry = keyring::v1::Entry::new(SERVICE_NAME, key).map_err(|_| storage_error())?;
        match entry.get_password() {
            Ok(raw) => Ok(Some(raw)),
            Err(keyring::v1::Error::NoEntry) => Ok(None),
            Err(_) => Err(storage_error()),
        }
    }

    fn set(&self, key: &str, value: &str) -> Result<(), OAuthError> {
        keyring::v1::Entry::new(SERVICE_NAME, key)
            .map_err(|_| storage_error())?
            .set_password(value)
            .map_err(|error| save_error(&error))
    }

    fn remove(&self, key: &str) -> Result<(), OAuthError> {
        let entry = keyring::v1::Entry::new(SERVICE_NAME, key).map_err(|_| storage_error())?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::v1::Error::NoEntry) => Ok(()),
            Err(_) => Err(storage_error()),
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
impl TokenStore for SystemTokenStore {
    fn load(&self, id: &str) -> Result<Option<OAuthToken>, OAuthError> {
        let id = Self::checked(id)?;
        match chunks::load(&VaultEntries, id)? {
            Some(raw) => decode(&raw).map(Some),
            None => Ok(None),
        }
    }

    fn save(&self, id: &str, token: &OAuthToken) -> Result<(), OAuthError> {
        let id = Self::checked(id)?;
        let payload = encode(token)?;
        chunks::save(&VaultEntries, id, &payload, ENTRY_UNITS)
    }

    fn delete(&self, id: &str) -> Result<(), OAuthError> {
        let id = Self::checked(id)?;
        chunks::delete(&VaultEntries, id) // absent: idempotent success
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-11 review (R-02): an entry too large for the vault says so
    /// instead of reporting the vault as unavailable; other refusals keep
    /// the unavailable text. Neither carries the value.
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    #[test]
    fn a_too_large_entry_is_named_as_such() {
        let OAuthError::Storage(text) =
            save_error(&keyring::v1::Error::TooLong("password".into(), 2560))
        else {
            panic!("a storage error");
        };
        assert_eq!(text.id, "oauth_error.store.too_long");
        let OAuthError::Storage(text) = save_error(&keyring::v1::Error::NoEntry) else {
            panic!("a storage error");
        };
        assert_ne!(text.id, "oauth_error.store.too_long");
    }

    /// PRD 0050 RF7.3: a release build refuses the plaintext development
    /// store before it touches the filesystem (the path is never created).
    // security-invariant: SEC-DEV-STORE
    #[test]
    fn the_development_store_is_refused_in_release_builds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cuotai-dev.sqlite3");
        let result = development_store(&path);
        if cfg!(debug_assertions) {
            assert!(result.is_ok(), "debug builds open the development store");
        } else {
            let Err(OAuthError::Configuration(text)) = result else {
                panic!("a release build must refuse the development store");
            };
            assert_eq!(text.id, "oauth_error.store.sqlite_dev_only");
            assert!(!path.exists(), "no filesystem access");
            // A path whose folder does not exist: nothing is created on the
            // way to the refusal either (CI's `release-profile` job).
            let nested = dir.path().join("never").join("cuotai-dev.sqlite3");
            assert!(development_store(&nested).is_err());
            assert!(!dir.path().join("never").exists(), "no folder created");
        }
    }

    /// PRD 0050 `SEC-DEV-VAULT` (S-04, R-01): a release build refuses the
    /// development choice for erase-all and for the local-server token
    /// before any filesystem access, and never calls the system factory in
    /// its place; a debug build opens the store without calling it either.
    /// Runs in CI's `release-profile` job (`--release --lib oauth::store`).
    // security-invariant: SEC-DEV-VAULT
    #[test]
    fn the_development_erase_and_serve_vaults_are_refused_in_release_builds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cuotai-dev.sqlite3");
        let nested = dir.path().join("never").join("cuotai-dev.sqlite3");
        let choice = super::super::StoreChoice::Development(path.clone());
        let erase = choice.erase_vault_with(|| panic!("the OS vault was reached"));
        #[cfg(feature = "serve")]
        let serve = choice.serve_vault_with(|| panic!("the OS vault was reached"));
        if cfg!(debug_assertions) {
            assert!(erase.is_ok(), "debug builds open the development store");
            #[cfg(feature = "serve")]
            assert!(serve.is_ok(), "debug builds keep the token in the store");
        } else {
            let Err(text) = erase else {
                panic!("a release build must refuse the development erase vault");
            };
            assert_eq!(text.id, "oauth_error.store.sqlite_dev_only");
            #[cfg(feature = "serve")]
            assert!(matches!(serve, Err(crate::serve::ServeError::Vault)));
            assert!(!path.exists(), "no filesystem access");
            let nested = super::super::StoreChoice::Development(nested);
            assert!(nested
                .erase_vault_with(|| panic!("the OS vault was reached"))
                .is_err());
            #[cfg(feature = "serve")]
            assert!(nested
                .serve_vault_with(|| panic!("the OS vault was reached"))
                .is_err());
            assert!(!dir.path().join("never").exists(), "no folder created");
        }
    }

    #[test]
    fn id_validation_accepts_uuid_and_hex_shapes() {
        assert!(validate_id("9b1d7c2e-4a3f-4e5b-8c6d-1a2b3c4d5e6f").is_ok());
        assert!(validate_id("deadBEEF0123").is_ok());
        assert!(validate_id("a").is_ok());
    }

    #[test]
    fn id_validation_rejects_empty_overlong_and_unsafe() {
        assert!(validate_id("").is_err());
        assert!(validate_id(&"x".repeat(MAX_ID_LEN + 1)).is_err());
        assert!(validate_id("has space").is_err());
        assert!(validate_id("slash/id").is_err());
        assert!(validate_id("unïcode").is_err());
        assert!(validate_id("with.dot").is_err());
    }

    #[test]
    fn decode_of_corrupt_payload_errs_without_echoing_payload() {
        let payload = "{\"access_token\":\"SECRET-DO-NOT-ECHO\"";
        let err = decode(payload).err().expect("corrupt payload must fail");
        let msg = err.to_string();
        assert!(!msg.contains("SECRET-DO-NOT-ECHO"));
        assert!(!msg.contains("access_token"));
    }
}
