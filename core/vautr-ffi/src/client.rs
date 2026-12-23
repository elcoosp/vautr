//! UniFFI `VautrClient` surface for mobile (Swift/Kotlin). data.md, ADR-003.
//!
//! Secrets cross the bridge ONLY as opaque `u64` handles. `perform_action`
//! delegates the copy/autofill to a native `PlatformActionHandler` (registered
//! by the Turbo Module) so the secret string never enters the JS/Kotlin heap.
//! `read_secret` is desktop-gated (data.md §1 rule 4) and is compiled out of
//! the mobile artifact — asserted by `scripts/check-restricted-api.sh`.
//!
//! ## Mobile boot surface (build-env-deploy.md §3.1)
//! `initialize` links the core into the app (runs migrations on a fresh vault
//! DB); `unlock` recovers the 32-byte SVK from the OS keystore (biometrics) or
//! `unlock_with_password` re-derives it from the master password; `list_overviews`
//! / `reveal_secret` / `lock` / `sync` drive the Lock/List/Detail screens.
//! `SecureEnclaveBridge` is the native Keychain/Android-Keystore adapter that
//! persists the SVK under biometric protection so unlock never re-prompts for a
//! master password. `read_secret` remains desktop-only (build-env-deploy.md §2.5
//! keeps `read_secret` out of mobile via the `desktop-api` gate).

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use uniffi::{Enum, Object};
use uuid::Uuid;
use zeroize::Zeroizing;

use vautr_app_state::handles::{CoreAction as CoreCoreAction, PlatformAdapter};
use vautr_app_state::worker::TaskOutcome;
use vautr_app_state::VautrClient;

use vautr_auth::state;
use vautr_crypto::{kdf, key_tree, recovery};
use vautr_keyring::wrap;

use serde::{Deserialize, Serialize};

/// Opaque handle to a decrypted secret (u64). ADR-003.
pub type SecretHandle = u64;

/// FFI-safe action enum mirroring `vautr_app_state::handles::CoreAction`.
#[derive(Clone, Debug, Enum)]
pub enum CoreAction {
    CopyToClipboard {
        handle: SecretHandle,
    },
    Autofill {
        handle: SecretHandle,
    },
    /// Render the secret in the native overlay view. The plaintext is delivered
    /// only to the native `PlatformActionHandler` (never JS); the overlay calls
    /// `release_secret` on unmount (VTR-048, ADR-003).
    RenderInOverlay {
        handle: SecretHandle,
    },
}

impl From<CoreAction> for CoreCoreAction {
    fn from(a: CoreAction) -> Self {
        match a {
            CoreAction::CopyToClipboard { handle } => CoreCoreAction::CopyToClipboard { handle },
            CoreAction::Autofill { handle } => CoreCoreAction::Autofill { handle },
            CoreAction::RenderInOverlay { handle } => CoreCoreAction::RenderInOverlay { handle },
        }
    }
}

impl From<CoreCoreAction> for CoreAction {
    fn from(a: CoreCoreAction) -> Self {
        match a {
            CoreCoreAction::CopyToClipboard { handle } => CoreAction::CopyToClipboard { handle },
            CoreCoreAction::Autofill { handle } => CoreAction::Autofill { handle },
            CoreCoreAction::RenderInOverlay { handle } => CoreAction::RenderInOverlay { handle },
        }
    }
}

/// Error surfaced to the mobile layer.
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum FfiError {
    #[error("core error: {0}")]
    Core(String),
    #[error("invalid uuid: {0}")]
    Uuid(String),
    #[error("mutation rejected (read-only gate or conflict)")]
    Rejected,
}

/// Persisted local account material, stored as `<vault>.account.json` next to
/// the on-device sqlite DB. This is the mobile equivalent of the web client's
/// JS key store: it keeps the KDF salt + MP-wrapped SVK so a later `login` can
/// re-derive the vault key without re-registering. (VTR-104)
///
/// The recovery mnemonic is stored sealed under the KEK
/// (`aead::encrypt(kek, Uuid::nil(), 0, …)`, base64) whenever a KEK is
/// available at the save site; legacy files with a plaintext
/// `recovery_mnemonic` remain readable.
#[derive(Serialize, Deserialize)]
struct LocalAccount {
    /// Argon2id KDF salt (base64, 32 bytes).
    kdf_salt_b64: String,
    /// MP-wrapped SVK (base64).
    wrapped_svk_b64: String,
    /// 24-word BIP-39 recovery mnemonic (Emergency Kit). Empty when the
    /// sealed form is used.
    recovery_mnemonic: String,
    /// Recovery mnemonic sealed under the KEK (base64 AEAD envelope).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery_mnemonic_sealed_b64: Option<String>,
    /// Server's minimum encryption-key generation seen at registration.
    min_enc_key_gen: u64,
}

/// Native platform handler. The Turbo Module implements this and registers it
/// so the Core can invoke the OS clipboard / autofill natively (the secret
/// string never crosses into JS).
#[uniffi::export(with_foreign)]
pub trait PlatformActionHandler: Send + Sync {
    /// `secret` is the plaintext; the implementer writes it to the OS clipboard
    /// (or autofills) and must zeroize it immediately after.
    fn on_action(&self, action: CoreAction, secret: String);
}

/// Bridges the UniFFI foreign handler to the core `PlatformAdapter` trait.
struct MobilePlatformAdapter {
    handler: Arc<dyn PlatformActionHandler>,
}

impl PlatformAdapter for MobilePlatformAdapter {
    fn service_action(&self, action: CoreCoreAction, secret: &[u8]) {
        let secret = String::from_utf8_lossy(secret).into_owned();
        self.handler.on_action(action.into(), secret);
    }
}

/// OS-keystore biometrics storage of the 32-byte SVK (build-env-deploy §2.5,
/// crypto.md §6). Implemented natively (Keychain on iOS, Android Keystore via
/// the Turbo Module) and registered with `MobileClient::set_secure_enclave_bridge`
/// so a biometric unlock can recover the SVK without re-prompting for a master
/// password. The SVK bytes are handed back as `Vec<u8>`; they are never logged
/// and the implementer must zeroize any copy after unlock.
#[uniffi::export(with_foreign)]
pub trait SecureEnclaveBridge: Send + Sync {
    /// Persist the 32-byte SVK under biometric (or device-passcode) protection.
    fn save_svk(&self, svk: Vec<u8>) -> Result<(), FfiError>;

    /// Load the stored SVK. Returns `None` if absent or if biometric auth was
    /// cancelled/denied by the user.
    fn load_svk(&self) -> Result<Option<Vec<u8>>, FfiError>;

    /// Delete the stored SVK (e.g. on explicit lock or vault removal).
    fn delete_svk(&self) -> Result<(), FfiError>;

    /// Whether an SVK is currently stored and available for a biometric unlock.
    fn has_svk(&self) -> Result<bool, FfiError>;
}

/// Map a core `TaskOutcome` to an FFI result.
fn map_outcome(o: TaskOutcome) -> Result<(), FfiError> {
    match o {
        TaskOutcome::Committed(_) => Ok(()),
        TaskOutcome::Rejected { .. } => Err(FfiError::Rejected),
    }
}

/// Mobile-facing client. Wraps `vautr_app_state::VautrClient`.
#[derive(Object)]
pub struct MobileClient {
    inner: Arc<VautrClient>,
    /// Native Keychain/Keystore SVK adapter (biometric unlock). Registered via
    /// `set_secure_enclave_bridge`; read by the app to recover the SVK.
    enclave: RwLock<Option<Arc<dyn SecureEnclaveBridge>>>,
    /// Persisted sharing secret key (base64), used by the sharing PKI surface.
    sharing_secret: RwLock<Option<String>>,
    /// Path to the on-device vault sqlite DB. Used to derive the companion
    /// local-account file that persists the KDF salt + recovery mnemonic between
    /// register and login (mirrors the web client's JS key store).
    db_path: String,
}

/// Resolve `db_path` to a connectable sqlite URL + a stored absolute path.
///
/// The mobile boot contract (`bootVautrCore('vautr.sqlite')`) passes a bare
/// filename; the native side is responsible for resolving it to a writable
/// location per-platform (see `apps/mobile/src/routes/__root.tsx`). On iOS
/// and Android the process CWD is not writable, so a relative path opened
/// as-is fails with SQLite `code: 14` (unable to open database file). We
/// join relative paths to `std::env::temp_dir()`, which is writable on both
/// platforms (mirrors `vautr-server`'s use of `temp_dir()` for dev DBs).
fn resolve_db_path(db_path: &str) -> (String, String) {
    if db_path.starts_with("sqlite://") {
        // Already a full URL — keep as-is; store the stripped path.
        let stripped = db_path
            .trim_start_matches("sqlite://")
            .split('?')
            .next()
            .unwrap_or(db_path)
            .to_string();
        (db_path.to_string(), stripped)
    } else if PathBuf::from(db_path).is_absolute() {
        (format!("sqlite://{db_path}?mode=rwc"), db_path.to_string())
    } else {
        let abs = std::env::temp_dir().join(db_path);
        let abs = abs.to_string_lossy().to_string();
        (format!("sqlite://{abs}?mode=rwc"), abs)
    }
}

#[uniffi::export]
impl MobileClient {
    /// Open (or create) the vault at `db_path` (sqlite file). The vault starts
    /// locked; call an unlock method before accessing secrets.
    #[uniffi::constructor]
    pub fn new(db_path: String) -> Result<Arc<Self>, FfiError> {
        let (url, db_path_owned) = resolve_db_path(&db_path);
        // Connect without `block_on` so this works whether or not we are already
        // inside a Tokio runtime. The uniffi/Expo bridge calls `initialize` from
        // within a runtime; a naive `Handle::current().block_on(...)` panics with
        // "Cannot start a runtime from within a runtime" on the runtime's driver
        // thread, which is exactly the register failure seen on device.
        let db = connect_db(&url)?;
        let client = VautrClient::new(db);
        Ok(Arc::new(Self {
            inner: Arc::new(client),
            enclave: RwLock::new(None),
            sharing_secret: RwLock::new(None),
            db_path: db_path_owned,
        }))
    }

    /// Link the core into the app (build-env-deploy §3.1 / skill matrix boot
    /// pattern). Opens the vault DB and runs schema migrations so a fresh vault
    /// is usable on first launch. The vault starts locked; call an unlock method
    /// (or `unlock_with_password`) before accessing secrets.
    #[uniffi::constructor]
    pub fn initialize(db_path: String) -> Result<Arc<Self>, FfiError> {
        block_on_ffi(async move {
            let (url, db_path_owned) = resolve_db_path(&db_path);
            let db = sea_orm::Database::connect(&url)
                .await
                .map_err(|e| FfiError::Core(format!("db connect: {e}")))?;
            vautr_db::migrate::init(&db)
                .await
                .map_err(|e| FfiError::Core(format!("migrate: {e}")))?;
            let client = VautrClient::new(db);
            Ok(Arc::new(Self {
                inner: Arc::new(client),
                enclave: RwLock::new(None),
                sharing_secret: RwLock::new(None),
                db_path: db_path_owned,
            }))
        })
    }

    /// Register the native OS-keystore SVK bridge (biometric unlock).
    pub fn set_secure_enclave_bridge(&self, bridge: Arc<dyn SecureEnclaveBridge>) {
        *self.enclave.write().unwrap() = Some(bridge);
    }

    /// The currently-registered Secure Enclave bridge, if any.
    pub fn secure_enclave_bridge(&self) -> Option<Arc<dyn SecureEnclaveBridge>> {
        self.enclave.read().unwrap().clone()
    }

    /// Register the native platform handler (clipboard / autofill).
    pub fn set_platform_handler(&self, handler: Arc<dyn PlatformActionHandler>) {
        block_on_ffi(async move {
            let adapter: Arc<dyn PlatformAdapter> = Arc::new(MobilePlatformAdapter { handler });
            self.inner.set_platform_adapter(adapter).await;
        })
    }

    // ── Native OPAQUE register / login (VTR-104) ──────────────────────────
    // Mirrors `apps/desktop/src/auth_client.rs` exactly, but persists the KDF
    // salt + wrapped SVK locally in a JSON companion file next to the vault DB
    // (the mobile equivalent of the web client's JS key store) so a later login
    // can re-derive the vault key without re-registering. Wire format matches
    // the live server (api.md §3). No server contract change vs web/desktop:
    // the SVK wrap AD is Uuid::nil() everywhere (crypto.md §2).

    /// Register a new account on the live server using native OPAQUE. Returns the
    /// 24-word recovery mnemonic (display once to the user — it is the Emergency
    /// Kit). The KDF salt + MP-wrapped SVK are persisted locally so a later
    /// `login` can re-derive the vault key.
    pub fn register(
        &self,
        server_url: String,
        username: String,
        password: String,
    ) -> Result<String, FfiError> {
        block_on_ffi(async move {
            let base = format!("{}/auth", server_url.trim_end_matches('/'));

            // ── Local key material (crypto.md §2) ──
            let kdf_salt = kdf::generate_kdf_salt();
            let mk = kdf::derive_master_key(&Zeroizing::new(password.clone()), &kdf_salt)
                .map_err(|e| FfiError::Core(format!("mk derive: {e}")))?;
            let kek = key_tree::derive_kek(&mk)
                .map_err(|e| FfiError::Core(format!("kek derive: {e}")))?;
            let svk = key_tree::generate_svk();
            let svk_wrapped = wrap::wrap_svk(&kek, &svk);

            // Recovery Key (REQ-RECOVERY-02)
            let mnemonic = recovery::generate_recovery_mnemonic()
                .map_err(|e| FfiError::Core(format!("mnemonic: {e}")))?;
            let mnemonic_bytes = recovery::decode_recovery_mnemonic(&mnemonic)
                .map_err(|e| FfiError::Core(format!("decode mnemonic: {e}")))?;
            let kek_rk = recovery::derive_kek_rk(&mnemonic_bytes)
                .map_err(|e| FfiError::Core(format!("kek_rk derive: {e}")))?;
            let svk_rk_wrapped = recovery::wrap_svk_with_rk(&svk, &kek_rk, &Uuid::nil())
                .map_err(|e| FfiError::Core(format!("svk rk wrap: {e}")))?;

            // ── OPAQUE registration (api.md §3.1) ──
            let (cstate, creq) = state::registration_start(&Zeroizing::new(password.clone()))
                .map_err(|e| FfiError::Core(format!("opaque: {e}")))?;
            let start_resp: serde_json::Value = reqwest::Client::new()
                .post(format!("{base}/register/start"))
                .json(&serde_json::json!({
                    "username": username,
                    "registration_start": B64.encode(&creq),
                }))
                .send()
                .await
                .map_err(|e| FfiError::Core(format!("register/start request: {e}")))?
                .json()
                .await
                .map_err(|e| FfiError::Core(format!("register/start decode: {e}")))?;
            let sresp_b64 = start_resp
                .get("registration_response")
                .and_then(|v| v.as_str())
                .ok_or_else(|| FfiError::Core("missing registration_response".into()))?
                .to_string();
            let sresp = B64
                .decode(&sresp_b64)
                .map_err(|e| FfiError::Core(format!("registration_response b64: {e}")))?;
            // VTRFIX: echo the server's public key from register/start (the
            // server rejects the all-zero stub and mismatched keys).
            let server_public_key_b64 = start_resp
                .get("server_public_key")
                .and_then(|v| v.as_str())
                .ok_or_else(|| FfiError::Core("missing server_public_key".into()))?
                .to_string();
            let (_upload, _export_key, _st) = state::registration_finish(
                &cstate,
                &sresp,
                &Zeroizing::new(password.clone()),
                username.as_bytes(),
            )
            .map_err(|e| FfiError::Core(format!("opaque: {e}")))?;

            // VTRFIX: echo the server's key (was a fixed dummy — rejected).
            reqwest::Client::new()
                .post(format!("{base}/register/finish"))
                .json(&serde_json::json!({
                    "username": username,
                    "registration_finish": B64.encode(&_upload),
                    "server_public_key": &server_public_key_b64,
                    "kdf_salt": B64.encode(&kdf_salt),
                    "svk_ciphertext_blob": B64.encode(&svk_wrapped),
                    "svk_ciphertext_blob_rk": B64.encode(&svk_rk_wrapped),
                }))
                .send()
                .await
                .map_err(|e| FfiError::Core(format!("register/finish request: {e}")))?
                .error_for_status()
                .map_err(|e| FfiError::Core(format!("register/finish status: {e}")))?;

            self.save_local_account(
                B64.encode(&kdf_salt),
                B64.encode(&svk_wrapped),
                mnemonic.clone(),
                0,
                Some(&*kek),
            )?;

            // Registration does not mint a session token; the caller follows with
            // `login`. Return the recovery mnemonic (Emergency Kit) + null token as JSON.
            Ok(serde_json::json!({
                "recovery_mnemonic": mnemonic,
                "session_token": serde_json::Value::Null,
            })
            .to_string())
        })
    }

    /// OPAQUE login → bearer token → fetch wrapped SVK → unlock the local vault.
    /// Returns the recovery mnemonic (so the caller can offer "recover vault key"
    /// if the password is correct but the local vault is missing).
    pub fn login(
        &self,
        server_url: String,
        username: String,
        password: String,
    ) -> Result<String, FfiError> {
        block_on_ffi(async move {
            let account = self.load_local_account(Some(&password))?;
            let kdf_salt_b64 = account.kdf_salt_b64.clone();
            let recovery_mnemonic = account.recovery_mnemonic.clone();
            let base = format!("{}/auth", server_url.trim_end_matches('/'));

            // ── OPAQUE login (api.md §3.2) ──
            let (cstate, lreq) = state::login_start(&Zeroizing::new(password.clone()))
                .map_err(|e| FfiError::Core(format!("opaque: {e}")))?;
            let start_resp: serde_json::Value = reqwest::Client::new()
                .post(format!("{base}/login/start"))
                .json(&serde_json::json!({
                    "username": username,
                    "login_start": B64.encode(&lreq),
                }))
                .send()
                .await
                .map_err(|e| FfiError::Core(format!("login/start request: {e}")))?
                .json()
                .await
                .map_err(|e| FfiError::Core(format!("login/start decode: {e}")))?;
            let sresp_b64 = start_resp
                .get("login_response")
                .and_then(|v| v.as_str())
                .ok_or_else(|| FfiError::Core("missing login_response".into()))?
                .to_string();
            let sresp = B64
                .decode(&sresp_b64)
                .map_err(|e| FfiError::Core(format!("login_response b64: {e}")))?;
            let (upload, _session_key, _st) = state::login_finish(
                &cstate,
                &sresp,
                &Zeroizing::new(password.clone()),
                username.as_bytes(),
            )
            .map_err(|e| FfiError::Core(format!("opaque: {e}")))?;

            let finish_resp: serde_json::Value = reqwest::Client::new()
                .post(format!("{base}/login/finish"))
                .json(&serde_json::json!({
                    "username": username,
                    "login_finish": B64.encode(&upload),
                }))
                .send()
                .await
                .map_err(|e| FfiError::Core(format!("login/finish request: {e}")))?
                .json()
                .await
                .map_err(|e| FfiError::Core(format!("login/finish decode: {e}")))?;

            // VTRFIX-SEC-C03: server withholds the session when a TOTP secret is
            // configured. Return a structured "pending MFA" envelope; the caller
            // must invoke `complete_login_totp` with the pending token + code.
            if let Some(mfa) = finish_resp.get("mfa_required") {
                let pending_token = mfa
                    .get("pending_token")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| FfiError::Core("mfa_required without pending_token".into()))?
                    .to_string();
                let methods: Vec<String> = mfa
                    .get("methods")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                let expires_at = mfa.get("expires_at").and_then(|v| v.as_i64()).unwrap_or(0);
                return Ok(serde_json::json!({
                    "recovery_mnemonic": recovery_mnemonic,
                    "session_token": serde_json::Value::Null,
                    "mfa_required": {
                        "pending_token": pending_token,
                        "methods": methods,
                        "expires_at": expires_at,
                    },
                })
                .to_string());
            }

            let token = finish_resp
                .get("session_token")
                .and_then(|v| v.as_str())
                .ok_or_else(|| FfiError::Core("missing session_token".into()))?
                .to_string();

            // ── Fetch wrapped SVK (api.md §5) ──
            let status: serde_json::Value = reqwest::Client::new()
                .get(format!(
                    "{}/account/status",
                    server_url.trim_end_matches('/')
                ))
                .bearer_auth(&token)
                .send()
                .await
                .map_err(|e| FfiError::Core(format!("account/status request: {e}")))?
                .json()
                .await
                .map_err(|e| FfiError::Core(format!("account/status decode: {e}")))?;
            let wrapped_svk_b64 = status
                .get("svk_ciphertext_blob")
                .and_then(|v| v.as_str())
                .ok_or_else(|| FfiError::Core("missing svk_ciphertext_blob".into()))?
                .to_string();
            let min_enc_key_gen = status
                .get("min_enc_key_gen")
                .and_then(|v| v.as_i64())
                .unwrap_or(0) as u64;

            // ── Unlock locally (AD = Uuid::nil(), mirrors desktop/web) ──
            self.unlock_with_password(
                password,
                kdf_salt_b64,
                wrapped_svk_b64,
                Uuid::nil().to_string(),
                min_enc_key_gen,
            )?;

            // Connect sync transport (server user_id is nil per data.md).
            self.connect_sync(server_url, token.clone(), Uuid::nil().to_string())?;

            // Return the recovery mnemonic (Emergency Kit) + the session token as JSON.
            Ok(serde_json::json!({
                "recovery_mnemonic": recovery_mnemonic,
                "session_token": token,
            })
            .to_string())
        })
    }

    /// Complete a login that paused for TOTP (VTRFIX-SEC-C03).
    ///
    /// The caller passes the pending token returned by `login()` and a fresh
    /// 6-digit code. On success a full session is minted, the SVK is unwrapped
    /// locally, and the sync transport is connected.
    pub fn complete_login_totp(
        &self,
        server_url: String,
        username: String,
        password: String,
        pending_token: String,
        code: String,
    ) -> Result<String, FfiError> {
        block_on_ffi(async move {
            let account = self.load_local_account(Some(&password))?;
            let kdf_salt_b64 = account.kdf_salt_b64.clone();
            let recovery_mnemonic = account.recovery_mnemonic.clone();
            let base = format!("{}/mfa/totp", server_url.trim_end_matches('/'));

            let resp: serde_json::Value = reqwest::Client::new()
                .post(format!("{base}/verify-login"))
                .json(&serde_json::json!({
                    "pending_token": pending_token,
                    "code": code,
                }))
                .send()
                .await
                .map_err(|e| FfiError::Core(format!("verify-login request: {e}")))?
                .json()
                .await
                .map_err(|e| FfiError::Core(format!("verify-login decode: {e}")))?;

            let token = resp
                .get("session_token")
                .and_then(|v| v.as_str())
                .ok_or_else(|| FfiError::Core("verify-login missing session_token".into()))?
                .to_string();

            let status: serde_json::Value = reqwest::Client::new()
                .get(format!(
                    "{}/account/status",
                    server_url.trim_end_matches('/')
                ))
                .bearer_auth(&token)
                .send()
                .await
                .map_err(|e| FfiError::Core(format!("account/status request: {e}")))?
                .json()
                .await
                .map_err(|e| FfiError::Core(format!("account/status decode: {e}")))?;
            let wrapped_svk_b64 = status
                .get("svk_ciphertext_blob")
                .and_then(|v| v.as_str())
                .ok_or_else(|| FfiError::Core("missing svk_ciphertext_blob".into()))?
                .to_string();
            let min_enc_key_gen = status
                .get("min_enc_key_gen")
                .and_then(|v| v.as_i64())
                .unwrap_or(0) as u64;

            self.unlock_with_password(
                password,
                kdf_salt_b64,
                wrapped_svk_b64,
                Uuid::nil().to_string(),
                min_enc_key_gen,
            )?;

            self.connect_sync(server_url, token.clone(), Uuid::nil().to_string())?;

            Ok(serde_json::json!({
                "recovery_mnemonic": recovery_mnemonic,
                "session_token": token,
            })
            .to_string())
        })
    }

    /// Unlock with a raw 32-byte SVK recovered from the OS keystore (biometric
    /// unlock, crypto.md §6). `local_gen` is the local vault key generation.
    /// VTRFIX-FEAT-H02: sign the server-issued recovery challenge nonce with
    /// the Ed25519 key derived from the 24-word mnemonic. Returns base64.
    pub fn sign_recovery_nonce(
        &self,
        mnemonic: String,
        nonce_b64: String,
    ) -> Result<String, FfiError> {
        use base64::Engine;
        let m = vautr_crypto::recovery::decode_recovery_mnemonic(&mnemonic)
            .map_err(|e| FfiError::Core(format!("mnemonic: {e}")))?;
        let nonce = base64::engine::general_purpose::STANDARD
            .decode(nonce_b64)
            .map_err(|e| FfiError::Core(format!("nonce b64: {e}")))?;
        let sig = vautr_crypto::recovery::sign_recovery_nonce(&m, &nonce)
            .map_err(|e| FfiError::Core(format!("sign: {e}")))?;
        Ok(base64::engine::general_purpose::STANDARD.encode(sig))
    }

    /// VTRFIX-FEAT-H02: derive the recovery public key (bytes) from a mnemonic.
    pub fn recovery_public_key(&self, mnemonic: String) -> Result<Vec<u8>, FfiError> {
        let m = vautr_crypto::recovery::decode_recovery_mnemonic(&mnemonic)
            .map_err(|e| FfiError::Core(format!("mnemonic: {e}")))?;
        vautr_crypto::recovery::recovery_public_key(&m)
            .map(|pk| pk.to_vec())
            .map_err(|e| FfiError::Core(format!("pk: {e}")))
    }

    /// VTRFIX-FEAT-H02: unwrap the SVK from the server-stored RK blob using
    /// the recovery mnemonic. Returns the raw 32-byte SVK.
    pub fn recover_svk(
        &self,
        mnemonic: String,
        svk_rk_wrapped_b64: String,
        server_user_id: String,
    ) -> Result<Vec<u8>, FfiError> {
        use base64::Engine;
        let m = vautr_crypto::recovery::decode_recovery_mnemonic(&mnemonic)
            .map_err(|e| FfiError::Core(format!("mnemonic: {e}")))?;
        let wrapped = base64::engine::general_purpose::STANDARD
            .decode(svk_rk_wrapped_b64)
            .map_err(|e| FfiError::Core(format!("svk b64: {e}")))?;
        let uid = uuid::Uuid::parse_str(&server_user_id)
            .map_err(|e| FfiError::Core(format!("user id: {e}")))?;
        let kek_rk = vautr_crypto::recovery::derive_kek_rk(&m)
            .map_err(|e| FfiError::Core(format!("kek_rk: {e}")))?;
        // TODO(vtrfix): switch to `vautr_crypto::recovery::unwrap_svk_with_rk_any`
        // once it lands in vautr-crypto (tries (user_id, 0) then (nil, 0)).
        // Inline equivalent below: registration wrapped the SVK with
        // AD = Uuid::nil() on some paths, older/other clients with the real
        // user id — accept either so kit recovery works for both.
        let svk = vautr_crypto::recovery::unwrap_svk_with_rk(&wrapped, &kek_rk, &uid)
            .or_else(|_| {
                vautr_crypto::recovery::unwrap_svk_with_rk(&wrapped, &kek_rk, &Uuid::nil())
            })
            .map_err(|e| FfiError::Core(format!("unwrap: {e}")))?;
        Ok(svk.to_vec())
    }

    /// VTRFIX-FEAT-H02: complete the Emergency Recovery Kit flow end-to-end.
    ///
    /// Given the saved 24-word kit and a new master password, this:
    ///   1. requests a challenge and signs it with the mnemonic-derived key,
    ///   2. exchanges the signature for a one-time recovery token,
    ///   3. fetches the RK-wrapped SVK + server user id,
    ///   4. unwraps the SVK locally with the mnemonic,
    ///   5. derives fresh KEK (new password) + fresh Recovery Key,
    ///   6. re-registers OPAQUE with the new password,
    ///   7. posts /account/recover/complete with all new blobs,
    ///   8. persists the new local account and returns the new mnemonic.
    pub fn complete_recovery_kit(
        &self,
        server_url: String,
        username: String,
        old_mnemonic: String,
        new_password: String,
    ) -> Result<String, FfiError> {
        block_on_ffi(async move {
            let base = server_url.trim_end_matches('/').to_string();

            // 1. Challenge.
            let challenge: serde_json::Value = reqwest::Client::new()
                .post(format!("{base}/account/recover/challenge"))
                .json(&serde_json::json!({ "email": username }))
                .send()
                .await
                .map_err(|e| FfiError::Core(format!("challenge req: {e}")))?
                .json()
                .await
                .map_err(|e| FfiError::Core(format!("challenge decode: {e}")))?;
            let nonce_b64 = challenge
                .get("nonce")
                .and_then(|v| v.as_str())
                .ok_or_else(|| FfiError::Core("missing nonce".into()))?
                .to_string();

            // 2. Sign with the mnemonic-derived key.
            let m_old = vautr_crypto::recovery::decode_recovery_mnemonic(&old_mnemonic)
                .map_err(|e| FfiError::Core(format!("mnemonic: {e}")))?;
            let nonce_bytes = {
                use base64::Engine;
                base64::engine::general_purpose::STANDARD
                    .decode(&nonce_b64)
                    .map_err(|e| FfiError::Core(format!("nonce b64: {e}")))?
            };
            let sig_bytes = vautr_crypto::recovery::sign_recovery_nonce(&m_old, &nonce_bytes)
                .map_err(|e| FfiError::Core(format!("sign: {e}")))?;
            let sig_b64 = {
                use base64::Engine;
                base64::engine::general_purpose::STANDARD.encode(sig_bytes)
            };

            // 3. Verify → recovery token.
            let verify: serde_json::Value = reqwest::Client::new()
                .post(format!("{base}/account/recover/verify"))
                .json(&serde_json::json!({
                    "email": username,
                    "signature": sig_b64,
                }))
                .send()
                .await
                .map_err(|e| FfiError::Core(format!("verify req: {e}")))?
                .json()
                .await
                .map_err(|e| FfiError::Core(format!("verify decode: {e}")))?;
            let recovery_token = verify
                .get("recovery_token")
                .and_then(|v| v.as_str())
                .ok_or_else(|| FfiError::Core("missing recovery_token".into()))?
                .to_string();

            // 4. Fetch the RK-wrapped SVK + server user id.
            let info: serde_json::Value = reqwest::Client::new()
                .post(format!("{base}/account/recover/info"))
                .json(&serde_json::json!({ "recovery_token": recovery_token }))
                .send()
                .await
                .map_err(|e| FfiError::Core(format!("info req: {e}")))?
                .json()
                .await
                .map_err(|e| FfiError::Core(format!("info decode: {e}")))?;
            let svk_rk_b64 = info
                .get("svk_ciphertext_blob_rk")
                .and_then(|v| v.as_str())
                .ok_or_else(|| FfiError::Core("missing svk_ciphertext_blob_rk".into()))?
                .to_string();
            let user_id_str = info
                .get("user_id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| FfiError::Core("missing user_id".into()))?
                .to_string();
            let user_id = Uuid::parse_str(&user_id_str)
                .map_err(|e| FfiError::Core(format!("user id parse: {e}")))?;

            // 5. Unwrap the SVK locally.
            let svk_rk_bytes = {
                use base64::Engine;
                base64::engine::general_purpose::STANDARD
                    .decode(&svk_rk_b64)
                    .map_err(|e| FfiError::Core(format!("svk b64: {e}")))?
            };
            let kek_rk_old = vautr_crypto::recovery::derive_kek_rk(&m_old)
                .map_err(|e| FfiError::Core(format!("kek_rk: {e}")))?;
            // TODO(vtrfix): switch to `vautr_crypto::recovery::unwrap_svk_with_rk_any`
            // once it lands in vautr-crypto (tries (user_id, 0) then (nil, 0)).
            // Inline equivalent below: registration wrapped the SVK with
            // AD = Uuid::nil(), but this flow previously unwrapped with the real
            // user id — a mismatch that made kit recovery always fail. Accept
            // either AD so both old and new registrations recover.
            let svk =
                vautr_crypto::recovery::unwrap_svk_with_rk(&svk_rk_bytes, &kek_rk_old, &user_id)
                    .or_else(|_| {
                        vautr_crypto::recovery::unwrap_svk_with_rk(
                            &svk_rk_bytes,
                            &kek_rk_old,
                            &Uuid::nil(),
                        )
                    })
                    .map_err(|e| FfiError::Core(format!("unwrap svk: {e}")))?;

            // 6. Fresh MP wrap + fresh RK.
            let kdf_salt = kdf::generate_kdf_salt();
            let mk = kdf::derive_master_key(&Zeroizing::new(new_password.clone()), &kdf_salt)
                .map_err(|e| FfiError::Core(format!("mk derive: {e}")))?;
            let kek_new = key_tree::derive_kek(&mk)
                .map_err(|e| FfiError::Core(format!("kek derive: {e}")))?;
            let svk_wrapped_new = vautr_keyring::wrap::wrap_svk(&kek_new, &svk);

            let new_mnemonic = recovery::generate_recovery_mnemonic()
                .map_err(|e| FfiError::Core(format!("new mnemonic: {e}")))?;
            let new_mnemonic_decoded = recovery::decode_recovery_mnemonic(&new_mnemonic)
                .map_err(|e| FfiError::Core(format!("decode new: {e}")))?;
            let kek_rk_new = recovery::derive_kek_rk(&new_mnemonic_decoded)
                .map_err(|e| FfiError::Core(format!("kek_rk new: {e}")))?;
            let svk_rk_wrapped_new = recovery::wrap_svk_with_rk(&svk, &kek_rk_new, &user_id)
                .map_err(|e| FfiError::Core(format!("wrap rk new: {e}")))?;
            let new_pk = vautr_crypto::recovery::recovery_public_key(&new_mnemonic_decoded)
                .map_err(|e| FfiError::Core(format!("pk new: {e}")))?;

            // 7. Re-register OPAQUE under the new password.
            let (cstate, creq) = state::registration_start(&Zeroizing::new(new_password.clone()))
                .map_err(|e| FfiError::Core(format!("opaque: {e}")))?;
            let start_resp: serde_json::Value = reqwest::Client::new()
                .post(format!("{base}/auth/register/start"))
                .json(&serde_json::json!({
                    "username": username,
                    "registration_start": B64.encode(&creq),
                }))
                .send()
                .await
                .map_err(|e| FfiError::Core(format!("register/start: {e}")))?
                .json()
                .await
                .map_err(|e| FfiError::Core(format!("register/start decode: {e}")))?;
            let sresp_b64 = start_resp
                .get("registration_response")
                .and_then(|v| v.as_str())
                .ok_or_else(|| FfiError::Core("missing registration_response".into()))?
                .to_string();
            let sresp = B64
                .decode(&sresp_b64)
                .map_err(|e| FfiError::Core(format!("registration_response b64: {e}")))?;
            let (upload, _export, _st) = state::registration_finish(
                &cstate,
                &sresp,
                &Zeroizing::new(new_password.clone()),
                username.as_bytes(),
            )
            .map_err(|e| FfiError::Core(format!("opaque: {e}")))?;

            // 8. Complete: server atomically replaces creds.
            reqwest::Client::new()
                .post(format!("{base}/account/recover/complete"))
                .json(&serde_json::json!({
                    "recovery_token": recovery_token,
                    "opaque_record": B64.encode(&upload),
                    "kdf_salt": B64.encode(&kdf_salt),
                    "svk_ciphertext_blob": B64.encode(&svk_wrapped_new),
                    "svk_ciphertext_blob_rk": B64.encode(&svk_rk_wrapped_new),
                    "rk_public_key": B64.encode(&new_pk),
                }))
                .send()
                .await
                .map_err(|e| FfiError::Core(format!("recover/complete: {e}")))?
                .error_for_status()
                .map_err(|e| FfiError::Core(format!("recover/complete status: {e}")))?;

            // 9. Persist the new local account.
            self.save_local_account(
                B64.encode(&kdf_salt),
                B64.encode(&svk_wrapped_new),
                new_mnemonic.clone(),
                0,
                Some(&*kek_new),
            )?;

            Ok(new_mnemonic)
        })
    }

    pub fn unlock(&self, raw_key: Vec<u8>, local_gen: u64) -> Result<(), FfiError> {
        block_on_ffi(async move {
            if raw_key.len() != 32 {
                return Err(FfiError::Core("raw key must be 32 bytes".into()));
            }
            let mut key = [0u8; 32];
            key.copy_from_slice(&raw_key);
            self.inner
                .unlock_with_raw_key(Zeroizing::new(key), local_gen)
                .await;
            Ok(())
        })
    }

    /// List all overviews (most-recently-used first) as a JSON array of
    /// `DecryptedOverview`. Mirrors the web worker's empty-query search.
    pub fn list_overviews(&self) -> Result<String, FfiError> {
        block_on_ffi(async move {
            let items = self.inner.search("").await.map_err(FfiError::Core)?;
            serde_json::to_string(&items).map_err(|e| FfiError::Core(format!("serialize: {e}")))
        })
    }

    /// Unlock with the master password. `kdf_salt_b64` / `wrapped_svk_b64` come
    /// from the server auth bootstrap; `user_id` is the server user uuid.
    pub fn unlock_with_password(
        &self,
        mp: String,
        kdf_salt_b64: String,
        wrapped_svk_b64: String,
        user_id: String,
        local_gen: u64,
    ) -> Result<(), FfiError> {
        block_on_ffi(async move {
            let kdf_salt = base64::engine::general_purpose::STANDARD
                .decode(&kdf_salt_b64)
                .map_err(|e| FfiError::Core(format!("kdf_salt b64: {e}")))?;
            // VTRFIX: a wrong-length salt previously panicked in
            // `copy_from_slice` (aborting the mobile app). Fail closed instead.
            if kdf_salt.len() != 32 {
                return Err(FfiError::Core("kdf_salt must be 32 bytes".into()));
            }
            let wrapped_svk = base64::engine::general_purpose::STANDARD
                .decode(&wrapped_svk_b64)
                .map_err(|e| FfiError::Core(format!("wrapped_svk b64: {e}")))?;
            let mut salt = [0u8; 32];
            salt.copy_from_slice(&kdf_salt);
            let uid = Uuid::parse_str(&user_id).map_err(|e| FfiError::Uuid(e.to_string()))?;
            self.inner
                .unlock_with_password(Zeroizing::new(mp), &salt, &wrapped_svk, uid, local_gen)
                .await
                .map_err(FfiError::Core)
        })
    }

    /// Unlock directly with a raw 32-byte vault key + the local key generation.
    pub fn unlock_with_raw_key(&self, raw_key: Vec<u8>, local_gen: u64) -> Result<(), FfiError> {
        block_on_ffi(async move {
            if raw_key.len() != 32 {
                return Err(FfiError::Core("raw key must be 32 bytes".into()));
            }
            let mut key = [0u8; 32];
            key.copy_from_slice(&raw_key);
            self.inner
                .unlock_with_raw_key(Zeroizing::new(key), local_gen)
                .await;
            Ok(())
        })
    }

    /// Lock the vault (zeroizes keys + in-memory secrets).
    pub fn lock(&self) {
        block_on_ffi(async move { self.inner.lock().await })
    }

    /// Whether the vault is currently locked.
    pub fn is_locked(&self) -> bool {
        self.inner.is_locked()
    }

    /// FTS5 search. Returns JSON-encoded `Vec<DecryptedOverview>`.
    pub fn search(&self, query: String) -> Result<String, FfiError> {
        block_on_ffi(async move {
            let items = self.inner.search(&query).await.map_err(FfiError::Core)?;
            serde_json::to_string(&items).map_err(|e| FfiError::Core(format!("serialize: {e}")))
        })
    }

    /// Get a single overview by uuid string. Returns JSON `DecryptedOverview`.
    pub fn get_overview(&self, uuid: String) -> Result<String, FfiError> {
        block_on_ffi(async move {
            let uuid = Uuid::parse_str(&uuid).map_err(|e| FfiError::Uuid(e.to_string()))?;
            let ov = self
                .inner
                .get_overview(uuid)
                .await
                .map_err(FfiError::Core)?;
            serde_json::to_string(&ov).map_err(|e| FfiError::Core(format!("serialize: {e}")))
        })
    }

    /// Reveal a secret, returning an opaque handle (secret stays in Rust).
    pub fn reveal_secret(&self, uuid: String) -> Result<SecretHandle, FfiError> {
        block_on_ffi(async move {
            let uuid = Uuid::parse_str(&uuid).map_err(|e| FfiError::Uuid(e.to_string()))?;
            self.inner.reveal_secret(uuid).await.map_err(FfiError::Core)
        })
    }

    /// Delegate copy/autofill to the native platform handler.
    pub fn perform_action(&self, action: CoreAction) -> Result<(), FfiError> {
        block_on_ffi(async move {
            self.inner
                .perform_action(action.into())
                .await
                .map_err(FfiError::Core)
        })
    }

    /// Explicitly release a handle (zeroizes the in-memory secret).
    pub fn release_secret(&self, handle: SecretHandle) -> Result<(), FfiError> {
        self.inner.release_secret(handle);
        Ok(())
    }

    /// Render a revealed secret in the native overlay view (VTR-048, ADR-003).
    ///
    /// Delegates to `PlatformActionHandler::on_action(RenderInOverlay, secret)`
    /// so the plaintext is delivered **only to native code** (the overlay view)
    /// and never crosses into the JS heap. The overlay component is responsible
    /// for calling `release_secret` when it unmounts.
    pub fn render_secret_in_overlay(&self, handle: SecretHandle) -> Result<(), FfiError> {
        block_on_ffi(async move {
            self.inner
                .perform_action(CoreCoreAction::RenderInOverlay { handle })
                .await
                .map_err(FfiError::Core)
        })
    }

    /// Save an item. `payload` is the pre-encrypted ciphertext blob; `enc_key_gen`
    /// is the vault key generation that encrypted it.
    pub fn save_item(
        &self,
        uuid: String,
        enc_key_gen: u64,
        payload: Vec<u8>,
    ) -> Result<(), FfiError> {
        block_on_ffi(async move {
            let uuid = Uuid::parse_str(&uuid).map_err(|e| FfiError::Uuid(e.to_string()))?;
            let item = vautr_domain::DomainModel {
                uuid,
                enc_key_gen,
                overview: vautr_domain::DecryptedOverview {
                    uuid,
                    title: String::new(),
                    subtitle: String::new(),
                    icon_key: String::new(),
                    urls: vec![],
                    updated_at: 0,
                },
                secret: vautr_domain::DecryptedSecret {
                    password: Zeroizing::new(String::new()),
                    totp: None,
                    notes: Zeroizing::new(String::new()),
                    fields: vec![],
                },
                metadata: vautr_domain::ItemMetadata {
                    created_at: 0,
                    updated_at: 0,
                    trashed: false,
                },
            };
            map_outcome(self.inner.save_item(item, payload).await)
        })
    }

    /// Delete an item by uuid.
    pub fn delete_item(&self, uuid: String) -> Result<(), FfiError> {
        block_on_ffi(async move {
            let uuid = Uuid::parse_str(&uuid).map_err(|e| FfiError::Uuid(e.to_string()))?;
            map_outcome(self.inner.delete_item(uuid).await)
        })
    }

    /// Connect sync transport to the server.
    pub fn connect_sync(
        &self,
        base_url: String,
        token: String,
        user_id: String,
    ) -> Result<(), FfiError> {
        block_on_ffi(async move {
            let user_id = Uuid::parse_str(&user_id).map_err(|e| FfiError::Uuid(e.to_string()))?;
            self.inner.connect_sync(&base_url, &token, user_id).await;
            Ok(())
        })
    }

    /// Run a metadata-first sync pull + selective payload download.
    pub fn sync(&self) -> Result<(), FfiError> {
        block_on_ffi(async move { self.inner.sync().await.map_err(FfiError::Core) })
    }

    /// Rotate the vault key to `new_gen`.
    pub fn rotate_key(&self, new_gen: u64) -> Result<(), FfiError> {
        block_on_ffi(async move { self.inner.rotate_key(new_gen).await.map_err(FfiError::Core) })
    }

    // ── Sharing PKI (ADR-007 / sharing-pki.md §6) ───────────────────────
    // These delegate to the uniffi sharing surface in `crate::sharing`. Plaintext
    // secret bytes are produced only inside Rust and handed back to the native
    // caller; they never sit in the JS heap (zero-knowledge invariant).

    /// Ensure a sharing keypair exists; generates + persists one on first use,
    /// returning the public key (base64) for publishing to the server PKI.
    pub fn ensure_sharing_key(&self) -> Result<String, FfiError> {
        let mut guard = self.sharing_secret.write().unwrap();
        if let Some(existing) = guard.as_ref() {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(existing)
                .map_err(|e| FfiError::Core(format!("stored sharing secret: {e}")))?;
            if bytes.len() != 32 {
                return Err(FfiError::Core("stored sharing secret not 32 bytes".into()));
            }
            let mut sk = [0u8; 32];
            sk.copy_from_slice(&bytes);
            return Ok(base64::engine::general_purpose::STANDARD
                .encode(vautr_crypto::sharing::SharingKeyPair::from_secret(sk).public));
        }
        let kp = vautr_crypto::sharing::SharingKeyPair::generate();
        let secret_b64 = base64::engine::general_purpose::STANDARD.encode(kp.secret_bytes());
        let public_b64 = base64::engine::general_purpose::STANDARD.encode(kp.public);
        *guard = Some(secret_b64);
        Ok(public_b64)
    }

    /// Persist the sharing secret key (base64) loaded from the OS secure store.
    pub fn set_sharing_secret(&self, secret_b64: Option<String>) -> Result<(), FfiError> {
        if let Some(s) = secret_b64.as_ref() {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(s)
                .map_err(|e| FfiError::Core(format!("sharing secret b64: {e}")))?;
            if bytes.len() != 32 {
                return Err(FfiError::Core("sharing secret must be 32 bytes".into()));
            }
        }
        *self.sharing_secret.write().unwrap() = secret_b64;
        Ok(())
    }

    /// The persisted sharing secret key (base64), if any.
    pub fn sharing_secret(&self) -> Option<String> {
        self.sharing_secret.read().unwrap().clone()
    }

    /// Build a 1:1 share bundle for `recipient_pubkey_b64`.
    pub fn share_item(
        &self,
        sender_uuid: String,
        recipient_uuid: String,
        item_uuid: String,
        recipient_pubkey_b64: String,
        plaintext: Vec<u8>,
    ) -> Result<crate::sharing::FfiShareBundle, FfiError> {
        crate::sharing::ffi_share_item(
            sender_uuid,
            recipient_uuid,
            item_uuid,
            recipient_pubkey_b64,
            plaintext,
        )
    }

    /// Decrypt an incoming 1:1 share using the persisted sharing secret.
    pub fn accept_share(&self, incoming_json: String) -> Result<Vec<u8>, FfiError> {
        let secret =
            self.sharing_secret.read().unwrap().clone().ok_or_else(|| {
                FfiError::Core("no sharing secret; call ensure_sharing_key".into())
            })?;
        crate::sharing::ffi_accept_share(incoming_json, secret)
    }

    /// Create a sharing group (admin). Returns the admin's `{ group, secret }`.
    pub fn create_group(
        &self,
        name: String,
        admin_uuid: String,
    ) -> Result<crate::sharing::FfiGroupKey, FfiError> {
        crate::sharing::ffi_create_group(name, admin_uuid)
    }

    /// Wrap the Group SIK for a new member.
    pub fn add_group_member(
        &self,
        group_json: String,
        member_uuid: String,
        member_pubkey_b64: String,
    ) -> Result<crate::sharing::FfiWrappedGroupKey, FfiError> {
        crate::sharing::ffi_add_group_member(group_json, member_uuid, member_pubkey_b64)
    }

    /// Member-side: decapsulate the Group SIK from an inbox entry.
    pub fn unwrap_group_key(&self, inbox_json: String) -> Result<String, FfiError> {
        let secret =
            self.sharing_secret.read().unwrap().clone().ok_or_else(|| {
                FfiError::Core("no sharing secret; call ensure_sharing_key".into())
            })?;
        crate::sharing::ffi_unwrap_group_key(inbox_json, secret)
    }

    /// Encrypt a vault item's payload for a group.
    pub fn encrypt_group_item(
        &self,
        group_json: String,
        item_uuid: String,
        plaintext: Vec<u8>,
    ) -> Result<String, FfiError> {
        crate::sharing::ffi_encrypt_group_item(group_json, item_uuid, plaintext)
    }

    /// Decrypt a group item's payload.
    pub fn decrypt_group_item(
        &self,
        group_json: String,
        item_uuid: String,
        ct_b64: String,
    ) -> Result<Vec<u8>, FfiError> {
        crate::sharing::ffi_decrypt_group_item(group_json, item_uuid, ct_b64)
    }
}

/// Atomic file write with restrictive permissions: content is written to a
/// unique temp file (0o600 on unix) in the same directory, then renamed over
/// `path` so readers never observe a torn write. Mirrors the CLI config
/// pattern (`apps/cli/src/config.rs` save).
fn atomic_write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => std::path::PathBuf::from("."),
    };
    std::fs::create_dir_all(&dir)?;
    let stem = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = dir.join(format!(
        ".{}.tmp.{}.{}",
        stem,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    ));
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all().ok();
    }
    #[cfg(not(unix))]
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all().ok();
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Non-exported helpers for the native OPAQUE register/login flow. Kept in a
/// separate `impl` block (no `#[uniffi::export]`) so UniFFI never tries to
/// generate bindings for them — they are an internal implementation detail.
impl MobileClient {
    fn account_path(&self) -> String {
        let p = PathBuf::from(&self.db_path);
        let mut name = p.file_name().map(|n| n.to_os_string()).unwrap_or_default();
        name.push(".account.json");
        p.with_file_name(name).to_string_lossy().into_owned()
    }

    /// Persist the local account companion file.
    ///
    /// # Security
    /// When a KEK is provided (both current call sites have one) the plaintext
    /// recovery mnemonic is **sealed** with
    /// `vautr_crypto::aead::encrypt(kek, &Uuid::nil(), 0, …)` and stored
    /// base64 in `recovery_mnemonic_sealed_b64`; the plaintext field is left
    /// empty. The matching `load_local_account` unseals it with the KEK
    /// re-derived from the master password + the account's KDF salt, falling
    /// back to legacy plaintext files. The write itself is atomic and 0o600.
    fn save_local_account(
        &self,
        kdf_salt_b64: String,
        wrapped_svk_b64: String,
        recovery_mnemonic: String,
        min_enc_key_gen: u64,
        kek: Option<&[u8; 32]>,
    ) -> Result<(), FfiError> {
        let (mnemonic_field, sealed_field) = match kek {
            Some(kek) => {
                let sealed =
                    vautr_crypto::aead::encrypt(kek, &Uuid::nil(), 0, recovery_mnemonic.as_bytes())
                        .map_err(|e| FfiError::Core(format!("seal mnemonic: {e}")))?;
                (String::new(), Some(B64.encode(&sealed)))
            }
            None => (recovery_mnemonic, None),
        };
        let acct = LocalAccount {
            kdf_salt_b64,
            wrapped_svk_b64,
            recovery_mnemonic: mnemonic_field,
            recovery_mnemonic_sealed_b64: sealed_field,
            min_enc_key_gen,
        };
        let json = serde_json::to_string(&acct)
            .map_err(|e| FfiError::Core(format!("ser account: {e}")))?;
        atomic_write_private(std::path::Path::new(&self.account_path()), json.as_bytes())
            .map_err(|e| FfiError::Core(format!("write account: {e}")))
    }

    /// Load the local account companion file. `mp` is the master password,
    /// used to re-derive the KEK when the recovery mnemonic is stored sealed;
    /// unsealing failure is **non-fatal** (a wrong password must still reach
    /// the OPAQUE handshake, which reports invalid credentials properly) —
    /// the mnemonic is simply returned empty.
    fn load_local_account(&self, mp: Option<&str>) -> Result<LocalAccount, FfiError> {
        let json = std::fs::read_to_string(self.account_path())
            .map_err(|e| FfiError::Core(format!("read account (register first): {e}")))?;
        let mut acct: LocalAccount = serde_json::from_str(&json)
            .map_err(|e| FfiError::Core(format!("parse account: {e}")))?;
        if let (Some(sealed_b64), Some(mp)) = (&acct.recovery_mnemonic_sealed_b64, mp) {
            let unsealed = (|| -> Option<String> {
                let sealed = B64.decode(sealed_b64).ok()?;
                let salt = B64.decode(&acct.kdf_salt_b64).ok()?;
                if salt.len() != 32 {
                    return None;
                }
                let mut s = [0u8; 32];
                s.copy_from_slice(&salt);
                let mk = kdf::derive_master_key(mp, &s).ok()?;
                let kek = key_tree::derive_kek(&mk).ok()?;
                let pt = vautr_crypto::aead::decrypt(&kek, &Uuid::nil(), 0, &sealed).ok()?;
                // FFI/JSON boundary: the mnemonic leaves Rust-land here, so
                // transfer the buffer out of its `Zeroizing` guard.
                // FFI/JSON boundary: transfer the mnemonic bytes out of the guard.
                String::from_utf8(vautr_crypto::aead::into_vec(pt)).ok()
            })();
            if let Some(m) = unsealed {
                acct.recovery_mnemonic = m;
            }
        }
        Ok(acct)
    }
}

/// Restricted API — Desktop only. Defined in a non-exported `impl` block so it
/// is compiled out of the mobile artifact entirely (data.md §1 rule 4 / client.md
/// §2). The desktop (GPUI) build enables `desktop-api` and calls this directly;
/// the UniFFI Turbo Module never sees it (CI symbol-check asserts absence).
#[cfg(feature = "desktop-api")]
impl MobileClient {
    /// Read the secret string for `handle`. ONLY available on Desktop.
    pub fn read_secret(&self, handle: SecretHandle) -> Result<String, FfiError> {
        self.inner
            .read_secret(handle)
            .map(|s| s.to_string())
            .map_err(FfiError::Core)
    }

    /// Export the entire vault as decrypted JSON (ZK boundary: the plaintext
    /// bytes are returned to the desktop process only — never to JS/web). The
    /// caller is responsible for writing the bytes to disk and zeroizing them.
    /// ONLY available on Desktop (`desktop-api` feature).
    pub fn export_vault(&self) -> Result<Vec<u8>, FfiError> {
        block_on_ffi(async move { self.inner.export_to_json().await.map_err(FfiError::Core) })
    }
}

/// Connect to the vault DB, safe to call from either a synchronous context or
/// from inside an existing Tokio runtime (any flavor — see [`block_on_ffi`]).
///
/// `MobileClient::new` is synchronous but must open the DB. A naive
/// `Handle::current().block_on(...)` panics with "Cannot start a runtime from
/// within a runtime" when called from the uniffi/Expo async bridge — that panic
/// was the root cause of the empty/opaque error on mobile register. Routing
/// through [`block_on_ffi`] picks a safe blocking strategy for every runtime
/// flavor (multi-thread → `block_in_place`, current-thread/none → FFI runtime).
fn connect_db(url: &str) -> Result<sea_orm::DatabaseConnection, FfiError> {
    block_on_ffi(async move {
        sea_orm::Database::connect(url)
            .await
            .map_err(|e| FfiError::Core(format!("db connect: {e}")))
    })
}

/// Process-wide Tokio runtime used to drive the (otherwise async) FFI surface
/// from synchronous Kotlin/Expo call sites. uniffi's `tokio` async executor
/// requires an ambient Tokio runtime on the calling thread (`Handle::current()`);
/// on Android the Expo bridge calls into the FFI from a plain Kotlin thread with
/// no Tokio runtime, surfacing as "there is no reactor running". Making every
/// FFI method synchronous and blocking on this runtime removes that requirement.
static FFI_RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();

fn ffi_runtime() -> &'static tokio::runtime::Runtime {
    FFI_RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("vautr-ffi: failed to build FFI Tokio runtime")
    })
}

fn block_on_ffi<F: std::future::Future>(fut: F) -> F::Output {
    // When a Tokio runtime is already present on the calling thread (e.g. a Rust
    // test harness), drive the future on it via `block_in_place` (which migrates
    // the task to the runtime's blocking pool so `block_on` is safe) — but ONLY
    // on a multi-threaded runtime: `block_in_place` panics with "can only be
    // called from a multi-threaded runtime" on a current-thread runtime, which
    // would abort a mobile/test call site. For that flavor (and when no runtime
    // is present — the common case for a synchronous Kotlin/Expo call site on
    // Android) block on the dedicated process-wide FFI runtime instead.
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::CurrentThread {
                return ffi_runtime().block_on(fut);
            }
            tokio::task::block_in_place(|| handle.block_on(fut))
        }
        Err(_) => ffi_runtime().block_on(fut),
    }
}
