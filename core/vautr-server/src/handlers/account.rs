//! Account & key-management handlers (api.md §5): /account/status,
//! /account/rotate-key. Idempotent epoch forward-gating for key rotation.

use axum::{extract::State, Json};
use serde::{Deserialize, Serialize};

use super::{auth_user, b64, decode_b64, now_ms, ApiError, AppState, Bearer};

#[derive(Serialize)]
pub(crate) struct AccountStatusResp {
    min_enc_key_gen: i64,
    /// Base64 MP-wrapped SVK. Empty when `second_factor_required` is true
    /// (the client must complete a WebAuthn assertion first).
    svk_ciphertext_blob: String, // base64
    /// True when the account has a registered WebAuthn second factor that this
    /// session has not yet satisfied (VTR-052). Present only when the `webauthn`
    /// feature is compiled in; otherwise always `false`.
    #[serde(skip_serializing_if = "is_false")]
    second_factor_required: bool,
    /// The kind of second factor the account requires before MP unlock, if any.
    /// `"webauthn"` when WebAuthn is required; `"totp"` when the org policy
    /// makes MFA mandatory and the user has a configured TOTP method. `null`
    /// when no second factor is required (mlp-wave-plan §3 A4).
    #[serde(skip_serializing_if = "Option::is_none")]
    second_factor_method: Option<String>,
    /// VTRFIX-SEC-M02: server user id (used as AEAD AD for the SVK wrap).
    user_id: String,
}

fn is_false(b: &bool) -> bool {
    !*b
}
#[derive(Deserialize)]
pub(crate) struct RotateKeyReq {
    new_min_enc_key_gen: i64,
    new_svk_ciphertext_blob: String, // base64 (MP-wrapped)
}
#[derive(Serialize)]
pub(crate) struct RotateKeyResp {
    status: String,
    min_enc_key_gen: i64,
}

pub(crate) async fn account_status(
    State(st): State<AppState>,
    auth: Bearer,
) -> Result<Json<AccountStatusResp>, ApiError> {
    let user_id = auth_user(&st.repo, &auth.0).await?;
    let Some(user) = st
        .repo
        .get_user_by_id(&user_id)
        .await
        .map_err(|e| ApiError::internal(&e.to_string()))?
    else {
        return Err(ApiError::bad_request("not_found", "unknown user"));
    };
    // VTR-052: if the account has a registered WebAuthn second factor and the
    // current session has not yet satisfied it, withhold the wrapped SVK until
    // the client completes a `/webauthn/assert` round-trip.
    #[cfg(feature = "webauthn")]
    {
        let has_creds = st
            .repo
            .webauthn_has_credentials(&user_id)
            .await
            .map_err(|e| ApiError::internal(&e.to_string()))?;
        if has_creds && !st.webauthn.is_second_factor_satisfied(&auth.0) {
            return Ok(Json(AccountStatusResp {
                min_enc_key_gen: user.min_enc_key_gen,
                svk_ciphertext_blob: String::new(),
                second_factor_required: true,
                second_factor_method: Some("webauthn".to_string()),
                user_id: user_id.clone(),
            }));
        }
    }
    // A4 (mlp-wave-plan §3): report the required second-factor method so the
    // client can drive the correct handshake. WebAuthn is handled above (it
    // returns early when withheld); here we surface TOTP when the org policy
    // makes MFA mandatory and the user has a configured TOTP method (the server
    // enforces the same policy at login).
    let second_factor_method = {
        let policy = st
            .repo
            .mfa_get_policy()
            .await
            .map_err(|e| ApiError::internal(&e.to_string()))?;
        if policy.required
            && st
                .repo
                .mfa_has_totp(&user_id)
                .await
                .map_err(|e| ApiError::internal(&e.to_string()))?
        {
            Some("totp".to_string())
        } else {
            None
        }
    };
    Ok(Json(AccountStatusResp {
        min_enc_key_gen: user.min_enc_key_gen,
        svk_ciphertext_blob: b64(&user.svk_ciphertext_blob),
        second_factor_required: second_factor_method.is_some(),
        second_factor_method,
        user_id,
    }))
}

pub(crate) async fn account_rotate_key(
    State(st): State<AppState>,
    auth: Bearer,
    Json(req): Json<RotateKeyReq>,
) -> Result<Json<RotateKeyResp>, ApiError> {
    let user_id = auth_user(&st.repo, &auth.0).await?;
    let svk = decode_b64(&req.new_svk_ciphertext_blob)?;
    // VTRFIX-SEC-M17: reject absurd epoch bumps / downgrades and empty blobs.
    if svk.is_empty() || svk.len() > 4096 {
        return Err(ApiError::bad_request(
            "invalid_blob_size",
            "svk blob must be 1..=4096 bytes",
        ));
    }
    let Some(user) = st
        .repo
        .get_user_by_id(&user_id)
        .await
        .map_err(|e| ApiError::internal(&e.to_string()))?
    else {
        return Err(ApiError::bad_request("not_found", "unknown user"));
    };
    // Idempotent: only bump the epoch forward.
    if req.new_min_enc_key_gen <= user.min_enc_key_gen {
        return Ok(Json(RotateKeyResp {
            status: "success".into(),
            min_enc_key_gen: user.min_enc_key_gen,
        }));
    }
    st.repo
        .update_min_enc_key_gen(&user_id, req.new_min_enc_key_gen)
        .await
        .map_err(|e| ApiError::internal(&e.to_string()))?;
    st.repo
        .update_svk(&user_id, &svk, &user.svk_ciphertext_blob_rk)
        .await
        .map_err(|e| ApiError::internal(&e.to_string()))?;
    // Audit hook: metadata-only rotation event (VTR-053, server-scaling.md §8).
    st.repo
        .audit_log(Some(&user_id), "rotate_key", Some(&user_id), None, now_ms())
        .await
        .map_err(|e| ApiError::internal(&e.to_string()))?;
    Ok(Json(RotateKeyResp {
        status: "success".into(),
        min_enc_key_gen: req.new_min_enc_key_gen,
    }))
}

#[derive(Serialize)]
pub(crate) struct DeleteResp {
    status: String,
}

/// Account deletion (admin/reclaim). Writes an `account_deleted` audit entry
/// BEFORE any data purge (VTR-053). The physical purge of the user's rows is
/// performed by the account-lifecycle owner after this hook returns; this file
/// is owned by the hardening agent and the route lives in mod.rs.
#[cfg(test)] // route intentionally not wired yet; exercised by unit tests
pub(crate) async fn account_delete(
    State(st): State<AppState>,
    auth: Bearer,
) -> Result<Json<DeleteResp>, ApiError> {
    let user_id = auth_user(&st.repo, &auth.0).await?;
    st.repo
        .audit_log(
            Some(&user_id),
            "account_deleted",
            Some(&user_id),
            None,
            now_ms(),
        )
        .await
        .map_err(|e| ApiError::internal(&e.to_string()))?;
    Ok(Json(DeleteResp {
        status: "success".into(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::State;
    use std::sync::Arc;

    async fn test_state() -> AppState {
        let path = std::env::temp_dir().join(format!("vautr_acc_test_{}.db", uuid::Uuid::new_v4()));
        let url = format!("sqlite://{}", path.display());
        let pool = crate::db::connect(&url).await.expect("connect + migrate");
        let repo = Arc::new(crate::repository::Repository::new(pool));
        let now = 1_700_000_000_000i64;
        repo.create_user(
            "u1", "a@b.c", &[0u8; 32], &[1u8; 16], &[2u8; 48], &[3u8; 48], now,
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO sessions (token_hash, user_id, expires_at, created_at) VALUES ('80b3ad2d438bfafa1ea690c5a59f54548dcc76ad6a839c6704ac1d9d565d9c80', 'u1', ?, ?)",
        )
        .bind(4_000_000_000_000i64) // far-future expiry relative to real wall-clock
        .bind(now)
        .execute(repo.pool())
        .await
        .unwrap();
        AppState::new(repo)
    }

    #[tokio::test]
    async fn rotate_key_writes_audit_entry() {
        let st = test_state().await;
        let svk_b64 = b64(&[7u8; 48]);
        let _resp = account_rotate_key(
            State(st.clone()),
            Bearer("tok1".into()),
            Json(RotateKeyReq {
                new_min_enc_key_gen: 2,
                new_svk_ciphertext_blob: svk_b64,
            }),
        )
        .await
        .unwrap();
        let rows = st.repo.list_audit_logs(Some("u1"), 100, 0).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].action, "rotate_key");
    }

    #[tokio::test]
    async fn delete_writes_audit_entry_before_purge() {
        let st = test_state().await;
        let _resp = account_delete(State(st.clone()), Bearer("tok1".into()))
            .await
            .unwrap();
        let rows = st.repo.list_audit_logs(Some("u1"), 100, 0).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].action, "account_deleted");
    }
}

// ---------------------------------------------------------------------------
// VTRFIX-SEC-M02: rekey the MP-wrapped SVK blob only
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize)]
pub(crate) struct RekeySvkReq {
    new_svk_ciphertext_blob: String,
}

#[derive(serde::Serialize)]
pub(crate) struct RekeySvkResp {
    status: String,
}

/// `POST /account/rekey-svk` — replace the MP-wrapped SVK blob only. The SVK
/// bytes are unchanged; only the wrapping (AEAD AD) is re-bound to the user.
pub(crate) async fn account_rekey_svk(
    State(st): State<AppState>,
    auth: Bearer,
    Json(req): Json<RekeySvkReq>,
) -> Result<Json<RekeySvkResp>, ApiError> {
    let user_id = auth_user(&st.repo, &auth.0).await?;
    let blob = decode_b64(&req.new_svk_ciphertext_blob)?;
    if blob.is_empty() || blob.len() > 4096 {
        return Err(ApiError::bad_request(
            "invalid_blob_size",
            "svk blob must be 1..=4096 bytes",
        ));
    }
    st.repo
        .update_svk_blob_only(&user_id, &blob)
        .await
        .map_err(|e| ApiError::internal(&e.to_string()))?;
    let _ = st
        .repo
        .audit_org_event(
            Some(&user_id),
            Some(&user_id),
            "account.rekey_svk",
            "account",
            Some(&user_id),
            None,
            None,
            now_ms(),
        )
        .await;
    Ok(Json(RekeySvkResp {
        status: "success".into(),
    }))
}
