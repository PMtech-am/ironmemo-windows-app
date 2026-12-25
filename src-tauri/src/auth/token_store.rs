//! `TokenStore`: the app's [`TokenProvider`] (PROTOCOL.md section 1.1, decision D11).
//!
//! The refresh credential lives in Windows Credential Manager through `keyring` (service `IronMemo Recorder`,
//! account `refresh-token`). A credential blob holds at most 2560 bytes (1280 UTF-16 units), so a longer
//! value is split into `refresh-token.0..N` and the main entry holds the marker `ironmemo-chunks:N:LEN:HASH`
//! (character count and a SHA-256 prefix of the whole value, so a torn overwrite that mixes old and new chunks is
//! detected instead of being sent as a credential). The access credential is kept only in memory and refreshed
//! shortly before it expires. `clear` (logout) deletes every entry. A refresh that was already on the network
//! when the user signed out or signed in again is discarded (sign-in generation counter). Credential Manager sits
//! behind [`CredentialBackend`]; tests use [`MemoryBackend`] and never touch the real store.
//!
//! A renewal keeps the new grant in memory first and then writes the rotated refresh credential (D106): when
//! Credential Manager refuses the write, the server has already retired the old credential, so the new one stays in
//! memory, the next renewal sends it, and it is written again before that renewal and at quit. A renewal the sign-in
//! server answers with something unusable (not a network failure, not a refused grant) is retried as a transient
//! failure [`RENEWAL_FAILURES_BEFORE_SIGN_IN`] times, then reported as "sign in again" (LB15). Whether the account is
//! signed in is read from Credential Manager once and then kept by every write and removal (LB15).

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use audio_pipeline::{PipelineError, TokenProvider};
use sha2::{Digest, Sha256};

use super::http::{TokenEndpoint, TokenGrant};
use super::AuthError;
use crate::util::lock;

/// Credential Manager service name.
pub const KEYRING_SERVICE: &str = "IronMemo Recorder";
/// Main account name.
pub const KEYRING_ACCOUNT: &str = "refresh-token";
/// Largest chunk in UTF-16 code units (2560-byte blob limit).
pub const CHUNK_UTF16_UNITS: usize = 1280;
/// Upper bound of chunks (80 KiB of credential text).
pub const MAX_CHUNKS: usize = 64;
/// Main-entry value announcing a chunked credential.
const CHUNK_MARKER_PREFIX: &str = "ironmemo-chunks:";
/// The access credential is renewed this long before it expires.
const EXPIRY_MARGIN: Duration = Duration::from_secs(60);
/// Longest access-credential lifetime believed from the server (`expires_in` is not bounded by the protocol).
const MAX_ACCESS_LIFETIME: Duration = Duration::from_secs(24 * 3600);
/// Hex characters of the SHA-256 prefix kept in the chunk marker.
const MARKER_HASH_HEX: usize = 16;
/// Renewals in a row the sign-in server answered with something unusable (LB15) before the uploads are told to wait
/// for a new sign-in instead of retrying as if offline.
pub const RENEWAL_FAILURES_BEFORE_SIGN_IN: u32 = 3;

/// Credential store failure (no secret in the message).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("credential store unavailable: {0}")]
pub struct CredentialError(pub String);

/// Minimal secret store: one string per account name.
pub trait CredentialBackend: Send + Sync {
    /// Read an entry; `Ok(None)` when it does not exist.
    fn get(&self, account: &str) -> Result<Option<String>, CredentialError>;
    /// Create or overwrite an entry.
    fn set(&self, account: &str, secret: &str) -> Result<(), CredentialError>;
    /// Delete an entry; deleting a missing entry succeeds.
    fn delete(&self, account: &str) -> Result<(), CredentialError>;
}

/// Windows Credential Manager (generic credentials) through `keyring`.
#[cfg(windows)]
pub struct KeyringBackend;

#[cfg(windows)]
impl KeyringBackend {
    fn entry(account: &str) -> Result<keyring::Entry, CredentialError> {
        keyring::Entry::new(KEYRING_SERVICE, account).map_err(|e| CredentialError(e.to_string()))
    }
}

#[cfg(windows)]
impl CredentialBackend for KeyringBackend {
    fn get(&self, account: &str) -> Result<Option<String>, CredentialError> {
        match Self::entry(account)?.get_password() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(CredentialError(e.to_string())),
        }
    }

    fn set(&self, account: &str, secret: &str) -> Result<(), CredentialError> {
        Self::entry(account)?.set_password(secret).map_err(|e| CredentialError(e.to_string()))
    }

    fn delete(&self, account: &str) -> Result<(), CredentialError> {
        match Self::entry(account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(CredentialError(e.to_string())),
        }
    }
}

/// Process-memory store: tests, and non-Windows builds (nothing persists there).
#[cfg(any(test, not(windows)))]
#[derive(Default)]
pub struct MemoryBackend {
    entries: Mutex<std::collections::BTreeMap<String, String>>,
}

#[cfg(any(test, not(windows)))]
impl MemoryBackend {
    /// Account names currently stored.
    pub fn accounts(&self) -> Vec<String> {
        lock(&self.entries).keys().cloned().collect()
    }

    /// Raw value of an entry.
    pub fn raw(&self, account: &str) -> Option<String> {
        lock(&self.entries).get(account).cloned()
    }
}

#[cfg(any(test, not(windows)))]
impl CredentialBackend for MemoryBackend {
    fn get(&self, account: &str) -> Result<Option<String>, CredentialError> {
        Ok(lock(&self.entries).get(account).cloned())
    }

    fn set(&self, account: &str, secret: &str) -> Result<(), CredentialError> {
        lock(&self.entries).insert(account.to_string(), secret.to_string());
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<(), CredentialError> {
        lock(&self.entries).remove(account);
        Ok(())
    }
}

/// The platform credential backend.
pub fn platform_backend() -> Box<dyn CredentialBackend> {
    #[cfg(windows)]
    {
        Box::new(KeyringBackend)
    }
    #[cfg(not(windows))]
    {
        Box::new(MemoryBackend::default())
    }
}

/// Length in UTF-16 code units (what the Credential Manager blob limit counts).
pub fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// Split into pieces of at most `max_units` UTF-16 units without breaking a character.
pub fn split_utf16_chunks(s: &str, max_units: usize) -> Vec<String> {
    let max_units = max_units.max(2);
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut units = 0;
    for c in s.chars() {
        let n = c.len_utf16();
        if units + n > max_units {
            chunks.push(std::mem::take(&mut current));
            units = 0;
        }
        current.push(c);
        units += n;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn chunk_account(index: usize) -> String {
    format!("{KEYRING_ACCOUNT}.{index}")
}

/// Chunk marker: `ironmemo-chunks:<chunks>:<characters>:<sha256 prefix>`.
#[derive(Debug, PartialEq, Eq)]
struct ChunkMarker {
    count: usize,
    chars: usize,
    hash: String,
}

fn value_hash(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    let mut hex = String::with_capacity(MARKER_HASH_HEX);
    for byte in digest.iter().take(MARKER_HASH_HEX / 2) {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

fn marker_for(value: &str, count: usize) -> String {
    format!("{CHUNK_MARKER_PREFIX}{count}:{}:{}", value.chars().count(), value_hash(value))
}

/// `Some` when `value` is a chunk marker (a malformed marker is `Some` with `count == 0`: never a credential).
fn parse_marker(value: &str) -> Option<ChunkMarker> {
    let rest = value.strip_prefix(CHUNK_MARKER_PREFIX)?;
    let mut parts = rest.splitn(3, ':');
    let count = parts.next().and_then(|n| n.parse::<usize>().ok()).filter(|n| (1..=MAX_CHUNKS).contains(n));
    let chars = parts.next().and_then(|n| n.parse::<usize>().ok());
    let hash = parts.next().filter(|h| h.len() == MARKER_HASH_HEX && h.bytes().all(|b| b.is_ascii_hexdigit()));
    Some(match (count, chars, hash) {
        (Some(count), Some(chars), Some(hash)) => ChunkMarker { count, chars, hash: hash.to_ascii_lowercase() },
        _ => ChunkMarker { count: 0, chars: 0, hash: String::new() },
    })
}

struct AccessCredential {
    value: String,
    renew_at: Instant,
}

/// Refresh credential in the OS store, access credential in memory.
///
/// Lock order: `refresh_serial` (held across the network refresh) before `writes` (held only while the stores
/// change) before `access`, `unsaved` and `signed_in` (each held alone, never two at once).
pub struct TokenStore {
    backend: Box<dyn CredentialBackend>,
    endpoint: Option<Arc<dyn TokenEndpoint>>,
    access: Mutex<Option<AccessCredential>>,
    refresh_serial: Mutex<()>,
    writes: Mutex<()>,
    /// Bumped by every sign-in and logout (before the stores change); a refresh result from an older generation is
    /// dropped, and the uploader parks an upload that started under another generation (decision D47).
    generation: AtomicU64,
    /// A rotated refresh credential Credential Manager did not take (D106): the valid one, sent by the next renewal and
    /// written again before it and at quit. Changed under `writes`.
    unsaved: Mutex<Option<String>>,
    /// Whether a refresh credential is stored, as far as this process knows (LB15); `None` until the first read and
    /// after a write or removal that failed half-way. Changed under `writes`.
    signed_in: Mutex<Option<bool>>,
    /// Renewals in a row the sign-in server answered with something unusable (LB15).
    renewal_failures: AtomicU32,
}

impl TokenStore {
    /// Store over `backend`; `endpoint` is `None` when sign-in is not configured (no refresh possible).
    pub fn new(backend: Box<dyn CredentialBackend>, endpoint: Option<Arc<dyn TokenEndpoint>>) -> Self {
        Self {
            backend,
            endpoint,
            access: Mutex::new(None),
            refresh_serial: Mutex::new(()),
            writes: Mutex::new(()),
            generation: AtomicU64::new(0),
            unsaved: Mutex::new(None),
            signed_in: Mutex::new(None),
            renewal_failures: AtomicU32::new(0),
        }
    }

    /// The configured token endpoint.
    pub fn endpoint(&self) -> Option<Arc<dyn TokenEndpoint>> {
        self.endpoint.clone()
    }

    /// Changes with every sign-in and sign-out (also when an expired sign-in is removed), never with a refresh: the
    /// uploader compares it to park uploads that started under another sign-in. A new sign-in moves it before the
    /// new credential is written.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Write the refresh credential (chunked when longer than [`CHUNK_UTF16_UNITS`]). The marker is written
    /// last; leftover chunks of a longer previous value are removed afterwards (best effort: `clear` removes any
    /// orphan at logout).
    pub fn save_refresh_token(&self, value: &str) -> Result<(), CredentialError> {
        let saved = self.write_refresh_token(value);
        // A failed write may have left the store half-written: it is read again when asked (LB15).
        *lock(&self.signed_in) = saved.is_ok().then_some(true);
        saved
    }

    fn write_refresh_token(&self, value: &str) -> Result<(), CredentialError> {
        let previous_chunks = self.backend.get(KEYRING_ACCOUNT)?.as_deref().and_then(parse_marker).map_or(0, |m| m.count);
        let chunk_count = if utf16_len(value) <= CHUNK_UTF16_UNITS && !value.starts_with(CHUNK_MARKER_PREFIX) {
            self.backend.set(KEYRING_ACCOUNT, value)?;
            0
        } else {
            let chunks = split_utf16_chunks(value, CHUNK_UTF16_UNITS);
            if chunks.len() > MAX_CHUNKS {
                return Err(CredentialError("credential is too long to store".to_string()));
            }
            for (index, chunk) in chunks.iter().enumerate() {
                self.backend.set(&chunk_account(index), chunk)?;
            }
            self.backend.set(KEYRING_ACCOUNT, &marker_for(value, chunks.len()))?;
            chunks.len()
        };
        for index in chunk_count..previous_chunks {
            if let Err(err) = self.backend.delete(&chunk_account(index)) {
                tracing::warn!(error = %err, "a leftover part of the previous sign-in could not be removed");
            }
        }
        Ok(())
    }

    /// Read the refresh credential; an incomplete or mixed chunk set counts as absent.
    pub fn load_refresh_token(&self) -> Result<Option<String>, CredentialError> {
        let Some(main) = self.backend.get(KEYRING_ACCOUNT)? else {
            return Ok(None);
        };
        let Some(marker) = parse_marker(&main) else {
            return Ok(Some(main).filter(|v| !v.is_empty()));
        };
        let mut value = String::new();
        for index in 0..marker.count {
            match self.backend.get(&chunk_account(index))? {
                Some(chunk) => value.push_str(&chunk),
                None => {
                    tracing::warn!("stored sign-in credential is incomplete; treated as signed out");
                    return Ok(None);
                }
            }
        }
        if marker.count == 0 || value.chars().count() != marker.chars || value_hash(&value) != marker.hash {
            tracing::warn!("stored sign-in credential is damaged; treated as signed out");
            return Ok(None);
        }
        Ok(Some(value))
    }

    /// A refresh credential is stored, or a renewed one waits in memory for its write (D106): the account counts as
    /// signed in. Credential Manager is read once; afterwards every write and removal keeps the answer (LB15). A read
    /// that fails is not kept.
    pub fn is_signed_in(&self) -> bool {
        if lock(&self.unsaved).is_some() {
            return true;
        }
        if let Some(known) = *lock(&self.signed_in) {
            return known;
        }
        let _writes = lock(&self.writes);
        if let Some(known) = *lock(&self.signed_in) {
            return known;
        }
        match self.read_stored() {
            Ok(value) => value.is_some(),
            Err(err) => {
                tracing::warn!(error = %err, "the stored sign-in could not be read");
                false
            }
        }
    }

    /// The stored refresh credential; the answer also settles [`Self::is_signed_in`]. The caller holds `writes`.
    fn read_stored(&self) -> Result<Option<String>, CredentialError> {
        let value = self.load_refresh_token()?;
        *lock(&self.signed_in) = Some(value.is_some());
        Ok(value)
    }

    /// Keep the result of a code exchange (a new sign-in: refreshes still on the network are discarded). A sign-in
    /// Credential Manager did not take fails and leaves nothing of it in memory.
    pub fn store_grant(&self, grant: &TokenGrant) -> Result<(), CredentialError> {
        let _writes = lock(&self.writes);
        // Before the write: an upload that reads the new credential must already see the new generation.
        self.next_generation();
        let stored = self.write_grant(grant);
        if stored.is_err() {
            *lock(&self.unsaved) = None;
            *lock(&self.access) = None;
        }
        stored
    }

    /// Move the account generation and drop the access credential in one step (D71): whoever sees the new generation
    /// can no longer get the previous sign-in's access credential from memory. A renewed credential of the previous
    /// sign-in still waiting for its write goes with it (D106). The caller holds `writes`.
    fn next_generation(&self) {
        *lock(&self.unsaved) = None;
        self.renewal_failures.store(0, Ordering::SeqCst);
        let mut access = lock(&self.access);
        *access = None;
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// Keep a refresh result unless a sign-in or logout happened since `generation` was read; `false` when it was
    /// dropped. A rotated refresh credential Credential Manager did not take stays in memory (D106): the server has
    /// retired the old one, so the next renewal must send the new one.
    fn store_refreshed(&self, grant: &TokenGrant, generation: u64) -> bool {
        let _writes = lock(&self.writes);
        if self.generation.load(Ordering::SeqCst) != generation {
            return false;
        }
        if let Err(err) = self.write_grant(grant) {
            tracing::warn!(error = %err, "the renewed sign-in could not be stored; it is kept in memory and stored later");
        }
        true
    }

    /// Keep a grant: memory first (the access credential, a rotated refresh credential as `unsaved`), then the refresh
    /// credential to Credential Manager (D106). A failed write leaves it in `unsaved` and is returned; the caller
    /// decides (a sign-in fails, a renewal goes on). The caller holds `writes`.
    fn write_grant(&self, grant: &TokenGrant) -> Result<(), CredentialError> {
        let lifetime = grant.expires_in.min(MAX_ACCESS_LIFETIME).saturating_sub(EXPIRY_MARGIN).max(Duration::from_secs(5));
        let now = Instant::now();
        let renew_at = now.checked_add(lifetime).unwrap_or(now);
        *lock(&self.access) = Some(AccessCredential { value: grant.access_token.clone(), renew_at });
        let Some(refresh) = grant.refresh_token.as_deref().filter(|r| !r.is_empty()) else {
            return Ok(());
        };
        *lock(&self.unsaved) = Some(refresh.to_string());
        self.save_refresh_token(refresh)?;
        *lock(&self.unsaved) = None;
        Ok(())
    }

    /// Write a rotated refresh credential Credential Manager did not take before (D106) and return it, stored or still
    /// waiting, for the renewal; `None` when none waits. The caller holds `writes`.
    fn store_unsaved_locked(&self) -> Option<String> {
        let value = lock(&self.unsaved).clone()?;
        match self.save_refresh_token(&value) {
            Ok(()) => {
                *lock(&self.unsaved) = None;
                tracing::info!("the renewed sign-in was stored");
            }
            Err(err) => tracing::warn!(error = %err, "the renewed sign-in still cannot be stored; it stays in memory"),
        }
        Some(value)
    }

    /// One more write of a renewed sign-in that still waits in memory (quit, the end of the Windows session), so it
    /// survives the restart (D106).
    pub fn store_pending(&self) {
        let _writes = lock(&self.writes);
        self.store_unsaved_locked();
    }

    /// LB15: a renewal the sign-in server answered with something unusable. Retried as a transient failure a few times
    /// in a row, then reported as "sign in again": the uploads park with that message instead of waiting as if
    /// offline for ever.
    fn renewal_failed(&self, err: &AuthError) -> PipelineError {
        let failures = self.renewal_failures.fetch_add(1, Ordering::SeqCst).saturating_add(1);
        if failures >= RENEWAL_FAILURES_BEFORE_SIGN_IN {
            tracing::warn!(error = %err, failures, "the sign-in cannot be renewed; the uploads wait for a new sign-in");
            PipelineError::AuthRequired
        } else {
            tracing::info!(error = %err, failures, "the sign-in could not be renewed; trying again");
            PipelineError::Network(err.to_string())
        }
    }

    /// Logout: delete the main entry and every chunk (also orphans of an interrupted write), drop the access
    /// credential, and discard refreshes still on the network.
    pub fn clear(&self) -> Result<(), CredentialError> {
        let _writes = lock(&self.writes);
        self.clear_locked()
    }

    /// The expired sign-in of `generation` is removed unless a newer sign-in replaced it meanwhile.
    fn clear_expired(&self, generation: u64) -> Result<(), CredentialError> {
        let _writes = lock(&self.writes);
        if self.generation.load(Ordering::SeqCst) != generation {
            return Ok(());
        }
        self.clear_locked()
    }

    fn clear_locked(&self) -> Result<(), CredentialError> {
        self.next_generation();
        let mut first_error = None;
        for index in 0..MAX_CHUNKS {
            if let Err(e) = self.backend.delete(&chunk_account(index)) {
                first_error.get_or_insert(e);
            }
        }
        if let Err(e) = self.backend.delete(KEYRING_ACCOUNT) {
            first_error.get_or_insert(e);
        }
        // A removal that failed half-way is read again when asked (LB15).
        *lock(&self.signed_in) = first_error.is_none().then_some(false);
        first_error.map_or(Ok(()), Err)
    }

    fn fresh_access(&self) -> Option<String> {
        lock(&self.access).as_ref().filter(|a| Instant::now() < a.renew_at).map(|a| a.value.clone())
    }

    /// The access credential reaches its renewal time now (tests).
    #[cfg(test)]
    fn expire_access(&self) {
        *lock(&self.access) = None;
    }
}

impl TokenProvider for TokenStore {
    fn access_token(&self) -> audio_pipeline::Result<Option<String>> {
        if let Some(value) = self.fresh_access() {
            return Ok(Some(value));
        }
        let _serial = lock(&self.refresh_serial);
        if let Some(value) = self.fresh_access() {
            return Ok(Some(value));
        }
        // The generation and the stored refresh credential are read together, under `writes` (D71): while a sign-in
        // is being written the generation has already moved but the store may still hold the previous account's
        // credential, and refreshing that one would store it under the new generation, over the new sign-in.
        let (generation, refresh) = {
            let _writes = lock(&self.writes);
            if let Some(value) = self.fresh_access() {
                return Ok(Some(value));
            }
            let generation = self.generation.load(Ordering::SeqCst);
            // D106: a rotated credential that is not stored yet is the valid one; it is written again first.
            let refresh = match self.store_unsaved_locked() {
                Some(unsaved) => Some(unsaved),
                None => self.read_stored().map_err(|e| PipelineError::Storage(e.to_string()))?,
            };
            (generation, refresh)
        };
        let Some(refresh) = refresh else {
            return Ok(None);
        };
        let Some(endpoint) = &self.endpoint else {
            return Ok(None);
        };
        match endpoint.refresh(&refresh) {
            Ok(grant) => {
                self.renewal_failures.store(0, Ordering::SeqCst);
                if self.store_refreshed(&grant, generation) {
                    Ok(Some(grant.access_token))
                } else {
                    // Signed out or signed in again while the refresh was on the network.
                    Ok(self.fresh_access())
                }
            }
            Err(AuthError::InvalidGrant) => {
                tracing::info!("sign-in expired or was revoked; signed out");
                if let Err(err) = self.clear_expired(generation) {
                    tracing::warn!(error = %err, "could not remove the expired sign-in");
                }
                Ok(self.fresh_access())
            }
            Err(AuthError::Network(message)) => Err(PipelineError::Network(message)),
            Err(other) => Err(self.renewal_failed(&other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct SharedBackend(Arc<MemoryBackend>);

    impl CredentialBackend for SharedBackend {
        fn get(&self, account: &str) -> Result<Option<String>, CredentialError> {
            self.0.get(account)
        }
        fn set(&self, account: &str, secret: &str) -> Result<(), CredentialError> {
            self.0.set(account, secret)
        }
        fn delete(&self, account: &str) -> Result<(), CredentialError> {
            self.0.delete(account)
        }
    }

    struct FakeEndpoint {
        calls: AtomicUsize,
        refuse: bool,
    }

    impl TokenEndpoint for FakeEndpoint {
        fn exchange_code(&self, _code: &str, _verifier: &str) -> Result<TokenGrant, AuthError> {
            Err(AuthError::Protocol("unused".into()))
        }
        fn refresh(&self, old: &str) -> Result<TokenGrant, AuthError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if self.refuse {
                return Err(AuthError::InvalidGrant);
            }
            Ok(TokenGrant {
                access_token: format!("access-{n}"),
                refresh_token: Some(format!("{old}-rotated")),
                expires_in: Duration::from_secs(3600),
            })
        }
    }

    fn store_with(endpoint: Option<Arc<dyn TokenEndpoint>>) -> (TokenStore, Arc<MemoryBackend>) {
        let memory = Arc::new(MemoryBackend::default());
        (TokenStore::new(Box::new(SharedBackend(memory.clone())), endpoint), memory)
    }

    #[test]
    fn token_store_chunks_long_refresh_token() {
        let (store, memory) = store_with(None);
        let long: String = (0..3000).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
        store.save_refresh_token(&long).unwrap();
        let marker = memory.raw(KEYRING_ACCOUNT).unwrap();
        assert!(marker.starts_with("ironmemo-chunks:3:3000:"), "{marker}");
        let chunks: Vec<String> = (0..3).map(|i| memory.raw(&chunk_account(i)).unwrap()).collect();
        assert!(chunks.iter().all(|c| utf16_len(c) <= CHUNK_UTF16_UNITS));
        assert_eq!(chunks.iter().map(|c| c.len()).collect::<Vec<_>>(), vec![1280, 1280, 440]);
        assert_eq!(store.load_refresh_token().unwrap().as_deref(), Some(long.as_str()));
        assert!(store.is_signed_in());

        store.save_refresh_token("short-value").unwrap();
        assert_eq!(memory.accounts(), vec![KEYRING_ACCOUNT.to_string()], "stale chunks are removed");
        assert_eq!(store.load_refresh_token().unwrap().as_deref(), Some("short-value"));

        let exactly = "x".repeat(CHUNK_UTF16_UNITS);
        store.save_refresh_token(&exactly).unwrap();
        assert_eq!(memory.raw(KEYRING_ACCOUNT), Some(exactly));

        store.save_refresh_token(&long).unwrap();
        memory.delete(&chunk_account(1)).unwrap();
        assert_eq!(store.load_refresh_token().unwrap(), None, "a torn chunk set is not a credential");

        store.save_refresh_token(&long).unwrap();
        let other: String = (0..3000).map(|i| char::from(b'A' + (i % 26) as u8)).collect();
        memory.set(&chunk_account(0), &split_utf16_chunks(&other, CHUNK_UTF16_UNITS)[0]).unwrap();
        assert_eq!(store.load_refresh_token().unwrap(), None, "old and new chunks mixed by an interrupted write");
        memory.set(KEYRING_ACCOUNT, "ironmemo-chunks:3").unwrap();
        assert_eq!(store.load_refresh_token().unwrap(), None, "a malformed marker is not a credential");

        store.save_refresh_token(&long).unwrap();
        memory.set(&chunk_account(7), "orphan").unwrap();
        store.clear().unwrap();
        assert!(memory.accounts().is_empty(), "logout deletes every entry");
        assert!(!store.is_signed_in());
    }

    struct GatedEndpoint {
        entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
        refuse: bool,
    }

    impl TokenEndpoint for GatedEndpoint {
        fn exchange_code(&self, _code: &str, _verifier: &str) -> Result<TokenGrant, AuthError> {
            Err(AuthError::Protocol("unused".into()))
        }
        fn refresh(&self, _old: &str) -> Result<TokenGrant, AuthError> {
            if let Some(entered) = lock(&self.entered).take() {
                entered.send(()).unwrap();
            }
            lock(&self.release).recv().unwrap();
            if self.refuse {
                return Err(AuthError::InvalidGrant);
            }
            Ok(TokenGrant {
                access_token: "late-access".into(),
                refresh_token: Some("late-refresh".into()),
                expires_in: Duration::from_secs(3600),
            })
        }
    }

    /// Runs `access_token` on a thread, lets `meanwhile` act while the refresh is on the network, then releases it.
    fn race_refresh(refuse: bool, meanwhile: impl FnOnce(&TokenStore)) -> (Option<String>, Arc<MemoryBackend>, Arc<TokenStore>) {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let endpoint = Arc::new(GatedEndpoint { entered: Mutex::new(Some(entered_tx)), release: Mutex::new(release_rx), refuse });
        let (store, memory) = store_with(Some(endpoint));
        let store = Arc::new(store);
        store.save_refresh_token("old-refresh").unwrap();
        let worker = {
            let store = store.clone();
            std::thread::spawn(move || store.access_token().unwrap())
        };
        entered_rx.recv().unwrap();
        meanwhile(&store);
        release_tx.send(()).unwrap();
        (worker.join().unwrap(), memory, store)
    }

    #[test]
    fn a_refresh_finishing_after_logout_is_discarded() {
        let (access, memory, store) = race_refresh(false, |s| s.clear().unwrap());
        assert_eq!(access, None);
        assert!(memory.accounts().is_empty(), "the late refresh credential was not written back");
        assert!(!store.is_signed_in());
    }

    #[test]
    fn an_expired_refresh_does_not_sign_out_a_newer_sign_in() {
        let fresh = TokenGrant {
            access_token: "new-access".into(),
            refresh_token: Some("new-refresh".into()),
            expires_in: Duration::from_secs(3600),
        };
        let (access, memory, _store) = race_refresh(true, |s| s.store_grant(&fresh).unwrap());
        assert_eq!(access.as_deref(), Some("new-access"));
        assert_eq!(memory.raw(KEYRING_ACCOUNT).as_deref(), Some("new-refresh"));
    }

    #[test]
    fn an_unbounded_lifetime_does_not_panic() {
        let (store, _memory) = store_with(None);
        let grant = TokenGrant { access_token: "a".into(), refresh_token: None, expires_in: Duration::MAX };
        store.store_grant(&grant).unwrap();
        assert_eq!(store.fresh_access().as_deref(), Some("a"));
    }

    #[test]
    fn chunks_never_split_a_surrogate_pair() {
        let text = "😀".repeat(700); // 1400 UTF-16 units
        let chunks = split_utf16_chunks(&text, CHUNK_UTF16_UNITS);
        assert_eq!(chunks.len(), 2);
        assert_eq!(utf16_len(&chunks[0]), 1280);
        assert_eq!(chunks.concat(), text);
        assert!(split_utf16_chunks("", 10).is_empty());
    }

    #[test]
    fn access_credential_is_refreshed_and_cached_in_memory() {
        let endpoint = Arc::new(FakeEndpoint { calls: AtomicUsize::new(0), refuse: false });
        let (store, memory) = store_with(Some(endpoint.clone()));
        assert_eq!(store.access_token().unwrap(), None, "signed out without a stored credential");
        assert_eq!(endpoint.calls.load(Ordering::SeqCst), 0);

        store.save_refresh_token("r0").unwrap();
        assert_eq!(store.access_token().unwrap().as_deref(), Some("access-1"));
        assert_eq!(store.access_token().unwrap().as_deref(), Some("access-1"), "cached until it nears expiry");
        assert_eq!(endpoint.calls.load(Ordering::SeqCst), 1);
        assert_eq!(memory.raw(KEYRING_ACCOUNT).as_deref(), Some("r0-rotated"), "a rotated credential is stored");
    }

    #[test]
    fn a_refused_refresh_signs_out() {
        let endpoint = Arc::new(FakeEndpoint { calls: AtomicUsize::new(0), refuse: true });
        let (store, memory) = store_with(Some(endpoint));
        store.save_refresh_token("revoked").unwrap();
        assert_eq!(store.access_token().unwrap(), None);
        assert!(memory.accounts().is_empty());

        let (unconfigured, _memory) = store_with(None);
        unconfigured.save_refresh_token("kept").unwrap();
        assert_eq!(unconfigured.access_token().unwrap(), None, "no endpoint, no refresh");
        assert!(unconfigured.is_signed_in());
    }

    #[test]
    fn the_generation_follows_sign_in_and_sign_out_but_not_refresh() {
        let endpoint = Arc::new(FakeEndpoint { calls: AtomicUsize::new(0), refuse: false });
        let (store, _memory) = store_with(Some(endpoint));
        store.save_refresh_token("r0").unwrap();
        let start = store.generation();
        assert_eq!(store.access_token().unwrap().as_deref(), Some("access-1"));
        assert_eq!(store.generation(), start, "a refresh keeps the account");

        let grant = TokenGrant { access_token: "a2".into(), refresh_token: Some("r2".into()), expires_in: Duration::from_secs(300) };
        store.store_grant(&grant).unwrap();
        let signed_in = store.generation();
        assert_ne!(signed_in, start, "a sign-in moves it");
        assert_eq!(store.access_token().unwrap().as_deref(), Some("a2"));
        store.clear().unwrap();
        assert_ne!(store.generation(), signed_in, "a sign-out moves it");

        let refusing = Arc::new(FakeEndpoint { calls: AtomicUsize::new(0), refuse: true });
        let (expired, _memory) = store_with(Some(refusing));
        expired.save_refresh_token("revoked").unwrap();
        let before = expired.generation();
        assert_eq!(expired.access_token().unwrap(), None);
        assert_ne!(expired.generation(), before, "removing an expired sign-in moves it");
    }

    /// Holds the write of one value (the new sign-in's refresh credential) until released, like a slow Credential
    /// Manager.
    struct GatedBackend {
        inner: Arc<MemoryBackend>,
        gated_value: &'static str,
        entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl CredentialBackend for GatedBackend {
        fn get(&self, account: &str) -> Result<Option<String>, CredentialError> {
            self.inner.get(account)
        }
        fn set(&self, account: &str, secret: &str) -> Result<(), CredentialError> {
            if secret == self.gated_value {
                if let Some(entered) = lock(&self.entered).take() {
                    entered.send(()).unwrap();
                }
                let _ = lock(&self.release).recv_timeout(Duration::from_secs(10));
            }
            self.inner.set(account, secret)
        }
        fn delete(&self, account: &str) -> Result<(), CredentialError> {
            self.inner.delete(account)
        }
    }

    /// Account A signed in (with `a_access` cached when given); account B's sign-in is held inside its credential write
    /// while `reader` runs on another thread for 300 ms; returns what the reader got and what the store holds after.
    fn read_during_sign_in(a_access: bool) -> (Option<String>, Option<String>) {
        let memory = Arc::new(MemoryBackend::default());
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let backend = GatedBackend {
            inner: memory,
            gated_value: "refresh-b",
            entered: Mutex::new(Some(entered_tx)),
            release: Mutex::new(release_rx),
        };
        let endpoint = Arc::new(FakeEndpoint { calls: AtomicUsize::new(0), refuse: false });
        let store = Arc::new(TokenStore::new(Box::new(backend), Some(endpoint)));
        store.save_refresh_token("refresh-a").unwrap();
        if a_access {
            assert_eq!(store.access_token().unwrap().as_deref(), Some("access-1"), "account A's access credential is cached");
        }
        let b =
            TokenGrant { access_token: "access-b".into(), refresh_token: Some("refresh-b".into()), expires_in: Duration::from_secs(300) };
        let writer = {
            let store = store.clone();
            std::thread::spawn(move || store.store_grant(&b))
        };
        entered_rx.recv_timeout(Duration::from_secs(10)).expect("the sign-in write started");
        let reader = {
            let store = store.clone();
            std::thread::spawn(move || store.access_token().unwrap())
        };
        std::thread::sleep(Duration::from_millis(300));
        release_tx.send(()).unwrap();
        writer.join().unwrap().expect("sign-in stored");
        let got = reader.join().unwrap();
        (got, store.load_refresh_token().unwrap())
    }

    #[test]
    fn a_reader_during_a_sign_in_never_gets_the_previous_access_credential() {
        // D71: the generation moved before the write; account A's cached access credential must be gone with it.
        let (got, stored) = read_during_sign_in(true);
        assert_eq!(got.as_deref(), Some("access-b"), "the reader waits for the new sign-in");
        assert_eq!(stored.as_deref(), Some("refresh-b"));
    }

    #[test]
    fn a_refresh_during_a_sign_in_never_stores_the_previous_account() {
        // D71: without a cached access credential the reader refreshes; it must not refresh account A's stored credential
        // under the new generation and write it over account B's sign-in.
        let (got, stored) = read_during_sign_in(false);
        assert_ne!(stored.as_deref(), Some("refresh-a-rotated"), "account A came back over the new sign-in");
        assert_eq!(stored.as_deref(), Some("refresh-b"));
        assert_eq!(got.as_deref(), Some("access-b"));
    }

    /// Refuses the first `failures` writes (a busy or locked Credential Manager), then stores.
    struct FlakyBackend {
        inner: Arc<MemoryBackend>,
        failures: AtomicUsize,
    }

    impl CredentialBackend for FlakyBackend {
        fn get(&self, account: &str) -> Result<Option<String>, CredentialError> {
            self.inner.get(account)
        }
        fn set(&self, account: &str, secret: &str) -> Result<(), CredentialError> {
            if self.failures.load(Ordering::SeqCst) > 0 {
                self.failures.fetch_sub(1, Ordering::SeqCst);
                return Err(CredentialError("the credential store did not answer".into()));
            }
            self.inner.set(account, secret)
        }
        fn delete(&self, account: &str) -> Result<(), CredentialError> {
            self.inner.delete(account)
        }
    }

    /// Renews every credential it is sent (rotating it to `<old>+`) and keeps what it was sent.
    #[derive(Default)]
    struct RotatingEndpoint {
        sent: Mutex<Vec<String>>,
    }

    impl TokenEndpoint for RotatingEndpoint {
        fn exchange_code(&self, _code: &str, _verifier: &str) -> Result<TokenGrant, AuthError> {
            Err(AuthError::Protocol("unused".into()))
        }
        fn refresh(&self, old: &str) -> Result<TokenGrant, AuthError> {
            let mut sent = lock(&self.sent);
            sent.push(old.to_string());
            Ok(TokenGrant {
                access_token: format!("access-{}", sent.len()),
                refresh_token: Some(format!("{old}+")),
                expires_in: Duration::from_secs(3600),
            })
        }
    }

    /// Signed in with `r0`; Credential Manager refuses the next `failures` writes.
    fn flaky_store(failures: usize) -> (TokenStore, Arc<MemoryBackend>, Arc<RotatingEndpoint>) {
        let memory = Arc::new(MemoryBackend::default());
        memory.set(KEYRING_ACCOUNT, "r0").unwrap();
        let endpoint = Arc::new(RotatingEndpoint::default());
        let backend = FlakyBackend { inner: memory.clone(), failures: AtomicUsize::new(failures) };
        (TokenStore::new(Box::new(backend), Some(endpoint.clone())), memory, endpoint)
    }

    #[test]
    fn a_renewed_sign_in_the_store_refused_is_sent_by_the_next_renewal() {
        // D106: the server retired `r0` when it issued `r0+`; a lost `r0+` would end the sign-in at the next renewal.
        for failures in [1, 2] {
            let (store, memory, endpoint) = flaky_store(failures);
            assert_eq!(store.access_token().unwrap().as_deref(), Some("access-1"), "the renewal is used although its write failed");
            assert_eq!(memory.raw(KEYRING_ACCOUNT).as_deref(), Some("r0"), "Credential Manager refused the write");
            assert!(store.is_signed_in());
            store.expire_access();
            assert_eq!(store.access_token().unwrap().as_deref(), Some("access-2"));
            assert_eq!(
                *lock(&endpoint.sent),
                vec!["r0".to_string(), "r0+".to_string()],
                "{failures} refused write(s): the new one was sent"
            );
            assert_eq!(memory.raw(KEYRING_ACCOUNT).as_deref(), Some("r0++"), "stored once Credential Manager took it");
        }
    }

    #[test]
    fn a_renewed_sign_in_waiting_in_memory_is_stored_at_quit() {
        let (store, memory, _endpoint) = flaky_store(1);
        assert_eq!(store.access_token().unwrap().as_deref(), Some("access-1"));
        assert_eq!(memory.raw(KEYRING_ACCOUNT).as_deref(), Some("r0"));
        store.store_pending();
        assert_eq!(memory.raw(KEYRING_ACCOUNT).as_deref(), Some("r0+"), "written at quit");
        store.store_pending();
        assert_eq!(memory.raw(KEYRING_ACCOUNT).as_deref(), Some("r0+"), "nothing waits any more");
    }

    #[test]
    fn a_sign_in_the_store_refused_leaves_nothing_in_memory() {
        let memory = Arc::new(MemoryBackend::default());
        let store = TokenStore::new(Box::new(FlakyBackend { inner: memory.clone(), failures: AtomicUsize::new(1) }), None);
        let grant = TokenGrant { access_token: "a".into(), refresh_token: Some("r".into()), expires_in: Duration::from_secs(300) };
        assert!(store.store_grant(&grant).is_err());
        assert_eq!(store.fresh_access(), None);
        assert!(!store.is_signed_in());
        assert_eq!(store.access_token().unwrap(), None);
        store.store_grant(&grant).unwrap();
        assert!(store.is_signed_in());
        assert_eq!(store.access_token().unwrap().as_deref(), Some("a"));
        assert_eq!(memory.raw(KEYRING_ACCOUNT).as_deref(), Some("r"));
    }

    /// Answers every renewal with a protocol failure (`invalid_client`), or with a network failure while `offline`.
    #[derive(Default)]
    struct BrokenEndpoint {
        offline: std::sync::atomic::AtomicBool,
    }

    impl TokenEndpoint for BrokenEndpoint {
        fn exchange_code(&self, _code: &str, _verifier: &str) -> Result<TokenGrant, AuthError> {
            Err(AuthError::Protocol("unused".into()))
        }
        fn refresh(&self, _old: &str) -> Result<TokenGrant, AuthError> {
            if self.offline.load(Ordering::SeqCst) {
                return Err(AuthError::Network("timed out".into()));
            }
            Err(AuthError::Protocol("HTTP 400: invalid_client".into()))
        }
    }

    #[test]
    fn renewals_the_server_cannot_answer_end_in_a_request_to_sign_in() {
        let endpoint = Arc::new(BrokenEndpoint::default());
        let (store, _memory) = store_with(Some(endpoint.clone()));
        store.save_refresh_token("r0").unwrap();
        for attempt in 1..RENEWAL_FAILURES_BEFORE_SIGN_IN {
            assert!(matches!(store.access_token(), Err(PipelineError::Network(_))), "attempt {attempt} is retried as transient");
        }
        assert!(matches!(store.access_token(), Err(PipelineError::AuthRequired)), "then the uploads wait for a new sign-in");
        assert!(matches!(store.access_token(), Err(PipelineError::AuthRequired)));

        // A new sign-in starts over, and network failures never count.
        let grant = TokenGrant { access_token: "a".into(), refresh_token: Some("r1".into()), expires_in: Duration::from_secs(300) };
        store.store_grant(&grant).unwrap();
        store.expire_access();
        endpoint.offline.store(true, Ordering::SeqCst);
        for _ in 0..RENEWAL_FAILURES_BEFORE_SIGN_IN + 2 {
            assert!(matches!(store.access_token(), Err(PipelineError::Network(_))));
        }
        endpoint.offline.store(false, Ordering::SeqCst);
        assert!(matches!(store.access_token(), Err(PipelineError::Network(_))), "the first protocol failure after the sign-in");
        assert!(store.is_signed_in(), "nothing was removed");
    }

    /// Counts every read.
    struct CountingBackend {
        inner: Arc<MemoryBackend>,
        reads: Arc<AtomicUsize>,
    }

    impl CredentialBackend for CountingBackend {
        fn get(&self, account: &str) -> Result<Option<String>, CredentialError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.inner.get(account)
        }
        fn set(&self, account: &str, secret: &str) -> Result<(), CredentialError> {
            self.inner.set(account, secret)
        }
        fn delete(&self, account: &str) -> Result<(), CredentialError> {
            self.inner.delete(account)
        }
    }

    #[test]
    fn the_sign_in_state_is_read_from_credential_manager_once() {
        let memory = Arc::new(MemoryBackend::default());
        memory.set(KEYRING_ACCOUNT, "r0").unwrap();
        let reads = Arc::new(AtomicUsize::new(0));
        let store = TokenStore::new(Box::new(CountingBackend { inner: memory, reads: reads.clone() }), None);
        assert!(store.is_signed_in());
        let first = reads.load(Ordering::SeqCst);
        assert!(first >= 1, "the first answer is read");
        for _ in 0..10 {
            assert!(store.is_signed_in());
        }
        assert_eq!(reads.load(Ordering::SeqCst), first, "later answers come from memory");

        store.clear().unwrap();
        let cleared = reads.load(Ordering::SeqCst);
        assert!(!store.is_signed_in());
        assert_eq!(reads.load(Ordering::SeqCst), cleared, "a sign-out is known without a read");
        store.save_refresh_token("r1").unwrap();
        let saved = reads.load(Ordering::SeqCst);
        assert!(store.is_signed_in());
        assert_eq!(reads.load(Ordering::SeqCst), saved, "a sign-in is known without a read");
    }
}
