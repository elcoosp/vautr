//! `FileManifest`: the metadata describing an encrypted attachment.
//!
//! Lives inside an item's standard `DomainModel` payload (file-storage.md §2.3).
//! The manifest tracks chunk geometry and upload state so the `FileTransferWorker`
//! can resume interrupted transfers without re-reading the plaintext.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Chunk size for streaming encryption (file-storage.md §2.1).
pub const CHUNK_SIZE: u32 = 1 << 20; // 1 MiB

/// VTRFIX-SEC-H31: hard upper bound on a manifest's `chunk_size`.
///
/// Manifests arrive inside item payloads that the server relays verbatim —
/// i.e. authored by another (possibly malicious) tenant. Without a cap, a
/// hostile manifest with `chunk_size = u32::MAX` drove `decrypt_file_stream`
/// to `Vec::resize(chunk_len + TAG)` — a ~4 GiB allocation **before** reading
/// a single byte, OOM-aborting the receiving device (file-storage.md caps
/// server-side chunk uploads at 8 MiB, so 16 MiB keeps future server-side
/// headroom while making the OOM unreachable).
pub const MAX_CHUNK_SIZE: u32 = 16 * 1024 * 1024; // 16 MiB

/// Upload/sync lifecycle of an attachment (file-storage.md §2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AttachmentState {
    /// Local only; chunks are uploading to object storage. NOT synced to server.
    PendingUpload,
    /// Upload complete; chunks exist on object storage. Synced to server.
    Available,
}

/// Metadata describing a single encrypted attachment.
///
/// Mirrors `docs/architecture/file-storage.md` §2.3 `FileManifest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileManifest {
    pub file_uuid: Uuid,
    pub total_size: u64,
    pub chunk_size: u32,
    pub total_chunks: u32,
    pub enc_key_gen: u64,
    pub content_type: String,
    pub last_modified: i64,
    pub status: AttachmentState,
    /// VTRFIX-SEC-M10: the per-file FEK wrapped under the SVK, so attachments
    /// survive an SVK rotation (the FEK itself does not change; only the
    /// wrapper does). `None` on legacy manifests, which fall back to the
    /// original HKDF-derived FEK (`derive_fek`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fek_wrapped: Option<Vec<u8>>,
}

impl FileManifest {
    /// Build a manifest for a file of `total_size` bytes.
    ///
    /// `total_chunks` is `ceil(total_size / chunk_size)`, with a 0-byte file
    /// occupying exactly one (empty) chunk so the chunk index space is never
    /// empty.
    pub fn new(
        file_uuid: Uuid,
        total_size: u64,
        enc_key_gen: u64,
        content_type: String,
        last_modified: i64,
    ) -> Self {
        let chunk_size = CHUNK_SIZE;
        let total_chunks = total_size.div_ceil(chunk_size as u64).max(1) as u32;
        Self {
            file_uuid,
            total_size,
            chunk_size,
            total_chunks,
            enc_key_gen,
            content_type,
            last_modified,
            status: AttachmentState::PendingUpload,
            fek_wrapped: None,
        }
    }

    /// Size in bytes of chunk `index` (0-based). The final chunk may be smaller
    /// than `chunk_size`; the last derived chunk for a whole file is always
    /// `total_size - index*chunk_size`.
    pub fn chunk_len(&self, index: u32) -> u64 {
        let chunk_size = self.chunk_size as u64;
        let offset = index as u64 * chunk_size;
        (self.total_size.saturating_sub(offset)).min(chunk_size)
    }

    /// Validate internal geometry (chunk_size, total_chunks, total_size agree).
    pub fn validate(&self) -> Result<(), crate::error::FileError> {
        if self.chunk_size == 0 {
            return Err(crate::error::FileError::ManifestGeometry(
                "chunk_size must be non-zero".into(),
            ));
        }
        // VTRFIX-SEC-H31: reject attacker-controlled oversized geometry before
        // any buffer sized from it is allocated (see [`MAX_CHUNK_SIZE`]).
        if self.chunk_size > MAX_CHUNK_SIZE {
            return Err(crate::error::FileError::ManifestGeometry(format!(
                "chunk_size {} exceeds the maximum {}",
                self.chunk_size, MAX_CHUNK_SIZE
            )));
        }
        let expected = self.total_size.div_ceil(self.chunk_size as u64).max(1) as u32;
        if self.total_chunks != expected {
            return Err(crate::error::FileError::ManifestGeometry(format!(
                "total_chunks {} != expected {} for total_size {} / chunk_size {}",
                self.total_chunks, expected, self.total_size, self.chunk_size
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// VTRFIX-SEC-H31 regression: a hostile manifest (server-relayed item
    /// payload) declaring a ~4 GiB chunk must be rejected by `validate`
    /// instead of passing and driving `decrypt_file_stream` into a ~4 GiB
    /// `Vec::resize` before any byte is read.
    #[test]
    fn hostile_oversized_chunk_size_is_rejected() {
        let m = FileManifest {
            file_uuid: Uuid::new_v4(),
            total_size: u32::MAX as u64,
            chunk_size: u32::MAX,
            total_chunks: 1,
            enc_key_gen: 1,
            content_type: "application/octet-stream".into(),
            last_modified: 0,
            status: AttachmentState::Available,
            fek_wrapped: None,
        };
        let err = m.validate().expect_err("oversized chunk_size must fail");
        assert!(err.to_string().contains("exceeds the maximum"));
    }

    /// The legitimate geometry (1 MiB chunks) still validates.
    #[test]
    fn legit_manifest_still_validates() {
        let m = FileManifest::new(
            Uuid::new_v4(),
            3 * CHUNK_SIZE as u64 + 5,
            1,
            "text/plain".into(),
            0,
        );
        assert!(m.validate().is_ok());
        assert_eq!(m.total_chunks, 4);
    }

    /// A chunk_size at the documented maximum is accepted; one byte more is not.
    #[test]
    fn max_chunk_boundary() {
        let total = MAX_CHUNK_SIZE as u64;
        let ok = FileManifest::new(
            Uuid::new_v4(),
            total,
            1,
            "application/octet-stream".into(),
            0,
        );
        assert!(ok.validate().is_ok(), "16 MiB chunks are legitimate");

        let mut over = FileManifest::new(
            Uuid::new_v4(),
            total,
            1,
            "application/octet-stream".into(),
            0,
        );
        over.chunk_size = MAX_CHUNK_SIZE + 1;
        over.total_chunks = 1;
        assert!(over.validate().is_err());
    }
}
