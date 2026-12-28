//! `TokenStore`: the app's [`TokenProvider`] (PROTOCOL.md section 1.1, decision D11).
//!
//! The refresh credential lives in Windows Credential Manager through `keyring` (service `IronMemo Recorder`,
//! account `refresh-token`) together with its kind ([`TokenKind`]): a sign-in of the IronMemo sign-in server is stored as
//! `stapel:<credential>`, an OAuth one as it is (`oauth:<credential>` only when it would otherwise read as a prefixed
//! value), so the kind is written and read in one piece with the credential and a value stored before kinds existed
//! counts as OAuth. A credential blob holds at most 2560 bytes (1280 UTF-16 units), so a longer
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
//!
//! A renewal goes to the server that issued the sign-in ([`Refresher`], [`RefreshRoutes`]): `token/refresh/` with
//! rotation for a stapel sign-in, the OAuth token endpoint for an OAuth one. A refusal removes the stored sign-in; when it
//! says the sign-in ran out ([`GrantRefusal::Expired`]) the store raises the session-expired flag first
//! ([`TokenProvider::session_expired`], founder answer 30), and only a new sign-in or an explicit sign-out clears it.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use audio_pipeline::{PipelineError, TokenProvider};
use sha2::{Digest, Sha256};

use super::http::{TokenEndpoint, TokenGrant};
use super::stapel::{self, StapelApi};
use super::{AuthError, GrantRefusal, TokenKind};
use crate::util::{lock, now_ms};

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
/// Stored-value prefix of a sign-in of the IronMemo sign-in server.
const STAPEL_PREFIX: &str = "stapel:";
/// Stored-value prefix of an OAuth credential that would otherwise read as a prefixed value.
const OAUTH_PREFIX: &str = "oauth:";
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

/// Process-memory store: tests, non-Windows builds, and explicit Windows test mode (nothing persists there).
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

/// The platform credential backend. In explicit test mode (`IRONMEMO_TEST_MODE=1` + marker in
/// `IRONMEMO_DATA_DIR`), keep credentials in memory so a test run against a loopback mock server can
/// never read or overwrite the real production Windows Credential Manager entry (W-R4).
pub fn platform_backend() -> Box<dyn CredentialBackend> {
    if crate::paths::test_mode_of_this_run().is_ok() {
        return Box::new(MemoryBackend::default());
    }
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

/// The stored value of a refresh credential of `kind`.
pub fn encode_stored(kind: TokenKind, token: &str) -> String {
    match kind {
        TokenKind::Stapel => format!("{STAPEL_PREFIX}{token}"),
        TokenKind::Oauth if token.starts_with(STAPEL_PREFIX) || token.starts_with(OAUTH_PREFIX) => format!("{OAUTH_PREFIX}{token}"),
        TokenKind::Oauth => token.to_string(),
    }
}

/// The kind and the credential of a stored value; a value without a prefix is an OAuth credential stored before kinds
/// existed.
pub fn decode_stored(stored: &str) -> (TokenKind, &str) {
    if let Some(token) = stored.strip_prefix(STAPEL_PREFIX) {
        (TokenKind::Stapel, token)
    } else if let Some(token) = stored.strip_prefix(OAUTH_PREFIX) {
        (TokenKind::Oauth, token)
    } else {
        (TokenKind::Oauth, stored)
    }
}

/// Renews a stored sign-in at the server that issued it (a fake in tests).
pub trait Refresher: Send + Sync {
    /// Renew `refresh_token` of `kind`; a rotated refresh credential in the grant is of the same kind.
    fn refresh(&self, kind: TokenKind, refresh_token: &str) -> Result<TokenGrant, AuthError>;
}

/// The renewal routes of this build: a stapel sign-in at the sign-in server (`token/refresh/`, rotation, the access
/// lifetime read from the access credential), an OAuth one at the token endpoint. A kind without a route cannot be
/// renewed ([`AuthError::NotConfigured`]): the sign-in is kept, and no access credential is handed out.
#[derive(Clone, Default)]
pub struct RefreshRoutes {
    /// The IronMemo sign-in server.
    pub stapel: Option<Arc<dyn StapelApi>>,
    /// The OAuth token endpoint.
    pub oauth: Option<Arc<dyn TokenEndpoint>>,
}

impl Refresher for RefreshRoutes {
    fn refresh(&self, kind: TokenKind, refresh_token: &str) -> Result<TokenGrant, AuthError> {
        match kind {
            TokenKind::Stapel => {
                let api = self.stapel.as_ref().ok_or(AuthError::NotConfigured)?;
                let now_s = now_ms() / 1000;
                match api.refresh(refresh_token) {
                    Ok(renewed) => Ok(TokenGrant {
                        expires_in: stapel::access_lifetime(&renewed.access, now_s),
                        access_token: renewed.access,
                        refresh_token: renewed.refresh,
                    }),
                    Err(err) => {
                        tracing::info!(status = ?err.status, error_key = %err.key, detail = err.detail, "the sign-in was not renewed");
                        Err(stapel::refresh_refusal(&err, refresh_token, now_s))
                    }
                }
            }
            TokenKind::Oauth => self.oauth.as_ref().ok_or(AuthError::NotConfigured)?.refresh(refresh_token),
        }
    }
}

/// Told when a renewal the server refused removed the sign-in.
pub type SessionNotifier = Arc<dyn Fn() + Send + Sync>;

struct AccessCredential {
    value: String,
    renew_at: Instant,
}

/// Refresh credential in the OS store, access credential in memory.
///
/// Lock order: `refresh_serial` (held across the network refresh) before `writes` (held only while the stores
/// change) before `access`, `unsaved`, `signed_in` and `notifier` (each held alone, never two at once). The notifier is
/// called with no lock held.
pub struct TokenStore {
    backend: Box<dyn CredentialBackend>,
    refresher: Option<Arc<dyn Refresher>>,
    access: Mutex<Option<AccessCredential>>,
    refresh_serial: Mutex<()>,
    writes: Mutex<()>,
    /// Bumped by every sign-in and logout (before the stores change); a refresh result from an older generation is
    /// dropped, and the uploader parks an upload that started under another generation (decision D47).
    generation: AtomicU64,
    /// A rotated refresh credential Credential Manager did not take (D106): the valid one, sent by the next renewal and
    /// written again before it and at quit. Holds the stored value (kind prefix included). Changed under `writes`.
    unsaved: Mutex<Option<String>>,
    /// Whether a refresh credential is stored, as far as this process knows (LB15); `None` until the first read and
    /// after a write or removal that failed half-way. Changed under `writes`.
    signed_in: Mutex<Option<bool>>,
    /// Renewals in a row the sign-in server answered with something unusable (LB15).
    renewal_failures: AtomicU32,
    /// The last renewal was refused because the sign-in ran out (founder answer 30). Changed under `writes`.
    expired: AtomicBool,
    /// Told when a refused renewal removed the sign-in.
    notifier: Mutex<Option<SessionNotifier>>,
}

impl TokenStore {
    /// Store over `backend`; `refresher` is `None` when sign-in is not configured (no renewal possible).
    pub fn new(backend: Box<dyn CredentialBackend>, refresher: Option<Arc<dyn Refresher>>) -> Self {
        Self {
            backend,
            refresher,
            access: Mutex::new(None),
            refresh_serial: Mutex::new(()),
            writes: Mutex::new(()),
            generation: AtomicU64::new(0),
            unsaved: Mutex::new(None),
            signed_in: Mutex::new(None),
            renewal_failures: AtomicU32::new(0),
            expired: AtomicBool::new(false),
            notifier: Mutex::new(None),
        }
    }

    /// Tell `notifier` (with no lock held) when a renewal the server refused removed the sign-in, so the window learns
    /// that it is signed out and whether the session expired. A sign-in and a sign-out report their own snapshot.
    pub fn set_session_notifier(&self, notifier: SessionNotifier) {
        *lock(&self.notifier) = Some(notifier);
    }

    /// Changes with every sign-in and sign-out (also when an expired sign-in is removed), never with a refresh: the
    /// uploader compares it to park uploads that started under another sign-in. A new sign-in moves it before the
    /// new credential is written.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Write a refresh credential of `kind` (its kind is part of the stored value).
    pub fn save_credential(&self, kind: TokenKind, token: &str) -> Result<(), CredentialError> {
        self.save_stored(&encode_stored(kind, token))
    }

    /// Write an OAuth refresh credential: the stored form of every sign-in before kinds existed.
    pub fn save_refresh_token(&self, value: &str) -> Result<(), CredentialError> {
        self.save_credential(TokenKind::Oauth, value)
    }

    /// Write a stored value (chunked when longer than [`CHUNK_UTF16_UNITS`]). The marker is written last; leftover
    /// chunks of a longer previous value are removed afterwards (best effort: `clear` removes any orphan at logout).
    fn save_stored(&self, stored: &str) -> Result<(), CredentialError> {
        let saved = self.write_stored(stored);
        // A failed write may have left the store half-written: it is read again when asked (LB15).
        *lock(&self.signed_in) = saved.is_ok().then_some(true);
        saved
    }

    fn write_stored(&self, value: &str) -> Result<(), CredentialError> {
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

    /// Read the stored value; an incomplete or mixed chunk set, or a value without a credential, counts as absent.
    fn load_stored(&self) -> Result<Option<String>, CredentialError> {
        let Some(main) = self.backend.get(KEYRING_ACCOUNT)? else {
            return Ok(None);
        };
        let Some(marker) = parse_marker(&main) else {
            return Ok(Some(main).filter(|v| !decode_stored(v).1.is_empty()));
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
        Ok(Some(value).filter(|v| !decode_stored(v).1.is_empty()))
    }

    /// The stored refresh credential and its kind.
    pub fn load_credential(&self) -> Result<Option<(TokenKind, String)>, CredentialError> {
        Ok(self.load_stored()?.map(|stored| {
            let (kind, token) = decode_stored(&stored);
            (kind, token.to_string())
        }))
    }

    /// The stored refresh credential without its kind.
    pub fn load_refresh_token(&self) -> Result<Option<String>, CredentialError> {
        Ok(self.load_credential()?.map(|(_, token)| token))
    }

    /// The valid refresh credential and its kind: a renewed one still waiting for its write (D106) first, else the stored
    /// one; `None` when signed out or when Credential Manager cannot be read (logged). A sign-out reads it to end the
    /// sign-in at the server too.
    pub fn current_credential(&self) -> Option<(TokenKind, String)> {
        let _writes = lock(&self.writes);
        let unsaved = lock(&self.unsaved).clone();
        let stored = match unsaved {
            Some(value) => Some(value),
            None => self.read_stored().unwrap_or_else(|err| {
                tracing::warn!(error = %err, "the stored sign-in could not be read");
                None
            }),
        };
        stored.map(|stored| {
            let (kind, token) = decode_stored(&stored);
            (kind, token.to_string())
        })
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
        let value = self.load_stored()?;
        *lock(&self.signed_in) = Some(value.is_some());
        Ok(value)
    }

    /// Keep the result of an OAuth code exchange: [`Self::store_grant_as`] with [`TokenKind::Oauth`].
    pub fn store_grant(&self, grant: &TokenGrant) -> Result<(), CredentialError> {
        self.store_grant_as(TokenKind::Oauth, grant)
    }

    /// Keep a new sign-in of `kind` (refreshes still on the network are discarded); a kept sign-in clears the
    /// session-expired flag. A sign-in Credential Manager did not take fails and leaves nothing of it in memory.
    pub fn store_grant_as(&self, kind: TokenKind, grant: &TokenGrant) -> Result<(), CredentialError> {
        let _writes = lock(&self.writes);
        // Before the write: an upload that reads the new credential must already see the new generation.
        self.next_generation();
        let stored = self.write_grant(kind, grant);
        if stored.is_err() {
            *lock(&self.unsaved) = None;
            *lock(&self.access) = None;
        } else {
            self.expired.store(false, Ordering::SeqCst);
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
    fn store_refreshed(&self, kind: TokenKind, grant: &TokenGrant, generation: u64) -> bool {
        let _writes = lock(&self.writes);
        if self.generation.load(Ordering::SeqCst) != generation {
            return false;
        }
        if let Err(err) = self.write_grant(kind, grant) {
            tracing::warn!(error = %err, "the renewed sign-in could not be stored; it is kept in memory and stored later");
        }
        true
    }

    /// Keep a grant of `kind`: memory first (the access credential, a rotated refresh credential as `unsaved`), then the
    /// refresh credential to Credential Manager (D106). A failed write leaves it in `unsaved` and is returned; the caller
    /// decides (a sign-in fails, a renewal goes on). The caller holds `writes`.
    fn write_grant(&self, kind: TokenKind, grant: &TokenGrant) -> Result<(), CredentialError> {
        let lifetime = grant.expires_in.min(MAX_ACCESS_LIFETIME).saturating_sub(EXPIRY_MARGIN).max(Duration::from_secs(5));
        let now = Instant::now();
        let renew_at = now.checked_add(lifetime).unwrap_or(now);
        *lock(&self.access) = Some(AccessCredential { value: grant.access_token.clone(), renew_at });
        let Some(refresh) = grant.refresh_token.as_deref().filter(|r| !r.is_empty()) else {
            return Ok(());
        };
        let stored = encode_stored(kind, refresh);
        *lock(&self.unsaved) = Some(stored.clone());
        self.save_stored(&stored)?;
        *lock(&self.unsaved) = None;
        Ok(())
    }

    /// Write a rotated refresh credential Credential Manager did not take before (D106) and return it, stored or still
    /// waiting, for the renewal; `None` when none waits. The caller holds `writes`.
    fn store_unsaved_locked(&self) -> Option<String> {
        let value = lock(&self.unsaved).clone()?;
        match self.save_stored(&value) {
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
    /// credential, discard refreshes still on the network, and clear the session-expired flag (the person chose to sign
    /// out).
    pub fn clear(&self) -> Result<(), CredentialError> {
        let _writes = lock(&self.writes);
        self.expired.store(false, Ordering::SeqCst);
        self.clear_locked()
    }

    /// The sign-in of `generation` the server refused is removed unless a newer sign-in replaced it meanwhile; `true`
    /// when it was removed. One that ran out raises the session-expired flag first, so whoever finds the sign-in gone
    /// already reads why (founder answer 30).
    fn clear_refused(&self, generation: u64, refusal: GrantRefusal) -> bool {
        let _writes = lock(&self.writes);
        if self.generation.load(Ordering::SeqCst) != generation {
            return false;
        }
        self.expired.store(refusal == GrantRefusal::Expired, Ordering::SeqCst);
        if let Err(err) = self.clear_locked() {
            tracing::warn!(error = %err, "could not remove the refused sign-in");
        }
        true
    }

    /// Tell the notifier that a refusal removed the sign-in. No lock may be held.
    fn notify_session(&self) {
        let notifier = lock(&self.notifier).clone();
        if let Some(notifier) = notifier {
            notifier();
        }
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
        let serial = lock(&self.refresh_serial);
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
        let Some(stored) = refresh else {
            return Ok(None);
        };
        let Some(refresher) = &self.refresher else {
            return Ok(None);
        };
        let (kind, refresh) = decode_stored(&stored);
        match refresher.refresh(kind, refresh) {
            Ok(grant) => {
                self.renewal_failures.store(0, Ordering::SeqCst);
                if self.store_refreshed(kind, &grant, generation) {
                    Ok(Some(grant.access_token))
                } else {
                    // Signed out or signed in again while the refresh was on the network.
                    Ok(self.fresh_access())
                }
            }
            Err(AuthError::InvalidGrant(refusal)) => {
                tracing::info!(reason = %refusal, "the sign-in server refused the stored sign-in; signed out");
                let removed = self.clear_refused(generation, refusal);
                drop(serial);
                if removed {
                    self.notify_session();
                }
                Ok(self.fresh_access())
            }
            // No route for this kind in this build (an OAuth sign-in without an OAuth client): kept, not renewed.
            Err(AuthError::NotConfigured) => Ok(None),
            Err(AuthError::Network(message)) => Err(PipelineError::Network(message)),
            Err(other) => Err(self.renewal_failed(&other)),
        }
    }

    fn session_expired(&self) -> bool {
        self.expired.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::stapel::{
        Renewed, StapelError, KEY_ACCOUNT_DISABLED, KEY_REFRESH_INVALID, KEY_REFRESH_NOT_PROVIDED, KEY_REFRESH_REVOKED,
    };
    use crate::auth::testing::{jwt, now_s, refusal, FakeApi};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// The OAuth route only, as a build without the sign-in server has it.
    fn oauth_routes(endpoint: Arc<dyn TokenEndpoint>) -> Arc<dyn Refresher> {
        Arc::new(RefreshRoutes { stapel: None, oauth: Some(endpoint) })
    }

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
                return Err(AuthError::InvalidGrant(GrantRefusal::Expired));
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
        (TokenStore::new(Box::new(SharedBackend(memory.clone())), endpoint.map(oauth_routes)), memory)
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
                return Err(AuthError::InvalidGrant(GrantRefusal::Expired));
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
        let store = Arc::new(TokenStore::new(Box::new(backend), Some(oauth_routes(endpoint))));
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
        (TokenStore::new(Box::new(backend), Some(oauth_routes(endpoint.clone()))), memory, endpoint)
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

    /// Renews every credential of every kind, rotating it to `<old>+`, and keeps what it was sent.
    #[derive(Default)]
    struct KindRecorder {
        sent: Mutex<Vec<(TokenKind, String)>>,
    }

    impl Refresher for KindRecorder {
        fn refresh(&self, kind: TokenKind, refresh_token: &str) -> Result<TokenGrant, AuthError> {
            let mut sent = lock(&self.sent);
            sent.push((kind, refresh_token.to_string()));
            Ok(TokenGrant {
                access_token: format!("access-{}", sent.len()),
                refresh_token: Some(format!("{refresh_token}+")),
                expires_in: Duration::from_secs(3600),
            })
        }
    }

    #[test]
    fn legacy_tokens_without_a_kind_are_oauth() {
        // A value stored before kinds existed: OAuth, renewed at the OAuth route, and kept in the old form.
        let memory = Arc::new(MemoryBackend::default());
        memory.set(KEYRING_ACCOUNT, "legacy-refresh").unwrap();
        let recorder = Arc::new(KindRecorder::default());
        let store = TokenStore::new(Box::new(SharedBackend(memory.clone())), Some(recorder.clone()));
        assert_eq!(store.load_credential().unwrap(), Some((TokenKind::Oauth, "legacy-refresh".to_string())));
        assert_eq!(store.access_token().unwrap().as_deref(), Some("access-1"));
        assert_eq!(memory.raw(KEYRING_ACCOUNT).as_deref(), Some("legacy-refresh+"), "an OAuth credential keeps the old stored form");

        // A stapel sign-in carries its kind in the stored value and keeps it through the rotation.
        let grant = TokenGrant { access_token: "a-s".into(), refresh_token: Some("s-1".into()), expires_in: Duration::from_secs(300) };
        store.store_grant_as(TokenKind::Stapel, &grant).unwrap();
        assert_eq!(memory.raw(KEYRING_ACCOUNT).as_deref(), Some("stapel:s-1"));
        assert_eq!(store.load_credential().unwrap(), Some((TokenKind::Stapel, "s-1".to_string())));
        assert_eq!(store.load_refresh_token().unwrap().as_deref(), Some("s-1"));
        assert_eq!(store.current_credential(), Some((TokenKind::Stapel, "s-1".to_string())));
        store.expire_access();
        assert_eq!(store.access_token().unwrap().as_deref(), Some("access-2"));
        assert_eq!(memory.raw(KEYRING_ACCOUNT).as_deref(), Some("stapel:s-1+"), "the rotated credential keeps its kind");
        assert_eq!(
            *lock(&recorder.sent),
            vec![(TokenKind::Oauth, "legacy-refresh".to_string()), (TokenKind::Stapel, "s-1".to_string())],
            "each renewal went to the route of its kind, without the prefix"
        );

        // An OAuth credential that starts like a prefixed value is escaped, never read as a stapel one.
        store.save_credential(TokenKind::Oauth, "stapel:odd").unwrap();
        assert_eq!(memory.raw(KEYRING_ACCOUNT).as_deref(), Some("oauth:stapel:odd"));
        assert_eq!(store.load_credential().unwrap(), Some((TokenKind::Oauth, "stapel:odd".to_string())));
        for (kind, token) in
            [(TokenKind::Stapel, "x"), (TokenKind::Oauth, "oauth:y"), (TokenKind::Oauth, "plain"), (TokenKind::Stapel, "stapel:z")]
        {
            assert_eq!(decode_stored(&encode_stored(kind, token)), (kind, token), "round trip of {token}");
        }

        // A long stapel credential is chunked with its kind inside the checked value.
        let long: String = (0..3000).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
        store.save_credential(TokenKind::Stapel, &long).unwrap();
        assert!(memory.raw(KEYRING_ACCOUNT).unwrap().starts_with("ironmemo-chunks:3:3007:"), "the prefix is part of the hashed value");
        assert!(memory.raw(&chunk_account(0)).unwrap().starts_with(STAPEL_PREFIX));
        assert_eq!(store.load_credential().unwrap(), Some((TokenKind::Stapel, long)));

        // A prefix without a credential is no sign-in.
        store.clear().unwrap();
        memory.set(KEYRING_ACCOUNT, STAPEL_PREFIX).unwrap();
        let fresh = TokenStore::new(Box::new(SharedBackend(memory.clone())), None);
        assert_eq!(fresh.load_credential().unwrap(), None);
        assert!(!fresh.is_signed_in());
    }

    /// A store renewing at `api` only.
    fn stapel_store(api: &Arc<FakeApi>) -> (TokenStore, Arc<MemoryBackend>) {
        let memory = Arc::new(MemoryBackend::default());
        let routes: Arc<dyn Refresher> = Arc::new(RefreshRoutes { stapel: Some(api.clone()), oauth: None });
        (TokenStore::new(Box::new(SharedBackend(memory.clone())), Some(routes)), memory)
    }

    #[test]
    fn stapel_refresh_rotates_and_tells_expired_from_ended() {
        let now = now_s();
        let live = jwt(json!({ "token_type": "refresh", "exp": now + 86_400, "iat": now }));
        let live_2 = jwt(json!({ "token_type": "refresh", "exp": now + 86_400, "iat": now, "jti": "second" }));
        let ran_out = jwt(json!({ "token_type": "refresh", "exp": now - 5, "iat": now - 604_800 }));
        let access = jwt(json!({ "token_type": "access", "exp": now + 290, "iat": now - 10 }));
        let api = Arc::new(FakeApi::new());

        // The route: the rotated pair, the access lifetime read from the access credential itself.
        api.on_renew(vec![Ok(Renewed { access: access.clone(), refresh: Some("rotated".into()) })]);
        let routes = RefreshRoutes { stapel: Some(api.clone()), oauth: None };
        let grant = routes.refresh(TokenKind::Stapel, &live).unwrap();
        assert_eq!(grant.access_token, access);
        assert_eq!(grant.refresh_token.as_deref(), Some("rotated"));
        assert!((Duration::from_secs(285)..=Duration::from_secs(290)).contains(&grant.expires_in), "{:?}", grant.expires_in);
        assert_eq!(api.calls_of("refresh"), vec![format!("refresh {live}")]);
        assert!(matches!(routes.refresh(TokenKind::Oauth, "x"), Err(AuthError::NotConfigured)), "no OAuth route in this build");

        // What each refusal means.
        let refused = |answer: StapelError, refresh: &str| -> AuthError {
            api.on_renew(vec![Err(answer)]);
            routes.refresh(TokenKind::Stapel, refresh).err().expect("refused")
        };
        for key in [KEY_REFRESH_INVALID, KEY_REFRESH_REVOKED, KEY_REFRESH_NOT_PROVIDED] {
            let ended = refused(refusal(401, key), &live);
            assert!(matches!(ended, AuthError::InvalidGrant(GrantRefusal::Ended)), "{key} within the lifetime: {ended:?}");
            let expired = refused(refusal(401, key), &ran_out);
            assert!(matches!(expired, AuthError::InvalidGrant(GrantRefusal::Expired)), "{key} past the lifetime: {expired:?}");
        }
        let opaque = refused(refusal(401, KEY_REFRESH_INVALID), "opaque-value");
        assert!(matches!(opaque, AuthError::InvalidGrant(GrantRefusal::Ended)), "no lifetime to read: {opaque:?}");
        assert!(matches!(refused(refusal(401, KEY_ACCOUNT_DISABLED), &live), AuthError::InvalidGrant(GrantRefusal::Disabled)));
        for status in [408, 429, 500, 502, 503] {
            assert!(matches!(refused(refusal(status, ""), &live), AuthError::Network(_)), "HTTP {status}");
        }
        assert!(matches!(refused(StapelError::network("the connection failed"), &live), AuthError::Network(_)));
        assert!(matches!(refused(refusal(400, "error.400.validation_error"), &live), AuthError::Protocol(_)));
        assert!(matches!(refused(refusal(401, "error.401.something_else"), &live), AuthError::Protocol(_)));

        // Through the store: a renewal rotates the stored stapel credential...
        let (store, memory) = stapel_store(&api);
        store.save_credential(TokenKind::Stapel, &live).unwrap();
        api.on_renew(vec![Ok(Renewed { access: access.clone(), refresh: Some(live_2.clone()) })]);
        assert_eq!(store.access_token().unwrap(), Some(access.clone()));
        assert_eq!(memory.raw(KEYRING_ACCOUNT), Some(format!("stapel:{live_2}")));
        // ...busy servers remove nothing...
        store.expire_access();
        api.on_renew(vec![Err(refusal(503, "error.503.verification_unavailable"))]);
        assert!(matches!(store.access_token(), Err(PipelineError::Network(_))));
        assert!(store.is_signed_in());
        // ...a refusal within the lifetime ends the sign-in without "session expired"...
        api.on_renew(vec![Err(refusal(401, KEY_REFRESH_REVOKED))]);
        assert_eq!(store.access_token().unwrap(), None);
        assert!(!store.is_signed_in());
        assert!(!store.session_expired(), "signed out elsewhere is not an expired session");
        // ...and one past the lifetime with it.
        store.save_credential(TokenKind::Stapel, &ran_out).unwrap();
        api.on_renew(vec![Err(refusal(401, KEY_REFRESH_INVALID))]);
        assert_eq!(store.access_token().unwrap(), None);
        assert!(store.session_expired());

        // A stapel sign-in in a build without the sign-in server is kept but not renewed.
        let (no_route, _memory) = store_with(None);
        no_route.save_credential(TokenKind::Stapel, &live).unwrap();
        assert_eq!(no_route.access_token().unwrap(), None);
        assert!(no_route.is_signed_in());
    }

    /// Notes, at every removal of the main entry, whether the store already reported "session expired".
    struct WatchingBackend {
        inner: Arc<MemoryBackend>,
        watch: Arc<Watch>,
    }

    #[derive(Default)]
    struct Watch {
        store: std::sync::OnceLock<std::sync::Weak<TokenStore>>,
        at_removal: Mutex<Vec<bool>>,
    }

    impl CredentialBackend for WatchingBackend {
        fn get(&self, account: &str) -> Result<Option<String>, CredentialError> {
            self.inner.get(account)
        }
        fn set(&self, account: &str, secret: &str) -> Result<(), CredentialError> {
            self.inner.set(account, secret)
        }
        fn delete(&self, account: &str) -> Result<(), CredentialError> {
            if account == KEYRING_ACCOUNT {
                if let Some(store) = self.watch.store.get().and_then(std::sync::Weak::upgrade) {
                    lock(&self.watch.at_removal).push(store.session_expired());
                }
            }
            self.inner.delete(account)
        }
    }

    #[test]
    fn an_expired_refresh_sets_session_expired_until_the_next_sign_in() {
        let ran_out = jwt(json!({ "token_type": "refresh", "exp": now_s() - 5 }));
        let api = Arc::new(FakeApi::new());
        api.on_renew(vec![Err(refusal(401, KEY_REFRESH_INVALID))]);
        let watch = Arc::new(Watch::default());
        let routes: Arc<dyn Refresher> = Arc::new(RefreshRoutes { stapel: Some(api.clone()), oauth: None });
        let backend = WatchingBackend { inner: Arc::new(MemoryBackend::default()), watch: watch.clone() };
        let store = Arc::new(TokenStore::new(Box::new(backend), Some(routes)));
        assert!(watch.store.set(Arc::downgrade(&store)).is_ok());
        let told = Arc::new(AtomicUsize::new(0));
        {
            let told = told.clone();
            store.set_session_notifier(Arc::new(move || {
                told.fetch_add(1, Ordering::SeqCst);
            }));
        }

        store.save_credential(TokenKind::Stapel, &ran_out).unwrap();
        assert!(!store.session_expired());
        assert_eq!(store.access_token().unwrap(), None);
        assert!(store.session_expired(), "the sign-in ran out");
        assert!(!store.is_signed_in());
        assert_eq!(*lock(&watch.at_removal), vec![true], "raised before the sign-in was removed");
        assert_eq!(told.load(Ordering::SeqCst), 1, "the window is told");
        assert_eq!(store.access_token().unwrap(), None, "nothing is left to renew");
        assert!(store.session_expired(), "it stays until the next sign-in");
        assert_eq!(told.load(Ordering::SeqCst), 1, "told once");

        // A new sign-in clears it; it reports its own snapshot, so the store tells nobody.
        let grant = TokenGrant { access_token: "a".into(), refresh_token: Some(ran_out.clone()), expires_in: Duration::from_secs(300) };
        store.store_grant_as(TokenKind::Stapel, &grant).unwrap();
        assert!(!store.session_expired(), "a new sign-in clears it");
        // Expired once more, then an explicit sign-out clears it too.
        store.expire_access();
        assert_eq!(store.access_token().unwrap(), None);
        assert!(store.session_expired());
        store.clear().unwrap();
        assert!(!store.session_expired(), "an explicit sign-out clears it");
        assert_eq!(told.load(Ordering::SeqCst), 2);

        // A disabled account is signed out and the window is told, but the session did not expire.
        store.save_credential(TokenKind::Stapel, &ran_out).unwrap();
        api.on_renew(vec![Err(refusal(401, KEY_ACCOUNT_DISABLED))]);
        assert_eq!(store.access_token().unwrap(), None);
        assert!(!store.session_expired());
        assert_eq!(told.load(Ordering::SeqCst), 3);

        // A refusal that arrives after a newer sign-in replaced the refused one changes nothing (D71).
        let fresh = TokenGrant {
            access_token: "new-access".into(),
            refresh_token: Some("new-refresh".into()),
            expires_in: Duration::from_secs(3600),
        };
        let (access, memory, raced) = race_refresh(true, |s| s.store_grant(&fresh).unwrap());
        assert_eq!(access.as_deref(), Some("new-access"));
        assert!(!raced.session_expired(), "the newer sign-in did not expire");
        assert_eq!(memory.raw(KEYRING_ACCOUNT).as_deref(), Some("new-refresh"));
    }
}
