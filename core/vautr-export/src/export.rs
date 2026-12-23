//! Streaming, offline export to CSV or JSON (VTR-058).
//!
//! The writer consumes an iterator of [`ExportRow`] one at a time and flushes
//! each row to disk immediately, so peak memory is bounded by a single row
//! regardless of vault size (TDD #3: no OOM on 10k items).
//!
//! VTRFIX-SEC-H33: an export contains every password/notes/TOTP seed the vault
//! holds, so the file is created with mode `0600` on unix and written to a
//! sibling temp file that is `sync_all`-ed and atomically renamed onto the
//! target path. A crash mid-export can no longer leave a torn *plaintext*
//! vault at the final path, and the file is never world-readable.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::error::ExportError;
use crate::format::ExportFormat;
use crate::report::ExportReport;
use crate::row::ExportRow;

/// Create (exclusively) a 0600 temp sibling of `final_path` for an export.
fn open_private_temp(final_path: &Path) -> Result<(std::fs::File, PathBuf), ExportError> {
    let mut tmp_name = final_path.as_os_str().to_owned();
    tmp_name.push(".vautr-tmp");
    let tmp_path = PathBuf::from(tmp_name);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts
        .open(&tmp_path)
        .map_err(|e| ExportError::Io(format!("create export temp {}: {e}", tmp_path.display())))?;
    Ok((file, tmp_path))
}

/// `sync_all` + atomically rename the temp file onto `final_path`, then
/// enforce 0600 on the result (best-effort for filesystems that ignore the
/// create-time mode, e.g. some NFS setups).
fn private_atomic_commit(tmp_path: &Path, final_path: &Path) -> Result<(), ExportError> {
    let file = std::fs::File::open(tmp_path)
        .map_err(|e| ExportError::Io(format!("reopen export temp: {e}")))?;
    file.sync_all()
        .map_err(|e| ExportError::Io(format!("sync export temp: {e}")))?;
    drop(file);
    std::fs::rename(tmp_path, final_path)
        .map_err(|e| ExportError::Io(format!("publish export: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(final_path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Stream `rows` to `path` in the requested `format`.
///
/// - Writes one row at a time (bounded memory).
/// - Checks `cancel` between rows; if set, stops early and marks the report
///   `cancelled` (TDD #5).
/// - Invokes `progress(items_done, total)` after each row when `total` is known
///   (`0` means unknown/streaming).
/// VTRFIX-BUG-M14: streaming writer that lets the caller produce rows one at
/// a time instead of collecting them into a Vec. Reduces peak memory for large
/// vaults from O(vault) to O(1) rows.
pub struct ExportWriter {
    writer: std::io::BufWriter<std::fs::File>,
    format: ExportFormat,
    path: std::path::PathBuf,
    tmp_path: PathBuf,
    items_exported: u64,
    first_json: bool,
    finished: bool,
}

impl ExportWriter {
    /// Open `path` and write any required header (CSV header / JSON `[`).
    ///
    /// VTRFIX-SEC-H33: writes go to a 0600 temp sibling; [`ExportWriter::finish`]
    /// fsyncs and atomically renames it onto `path`.
    pub fn begin(path: impl AsRef<Path>, format: ExportFormat) -> Result<Self, ExportError> {
        let final_path = path.as_ref().to_path_buf();
        let (file, tmp_path) = open_private_temp(&final_path)?;
        let mut writer = std::io::BufWriter::new(file);
        match format {
            ExportFormat::Csv => {
                let mut csv = csv::Writer::from_writer(&mut writer);
                csv.write_record([
                    "uuid", "title", "username", "password", "urls", "notes", "totp",
                ])?;
                csv.flush()?;
            }
            ExportFormat::Json => {
                writer.write_all(b"[")?;
            }
        }
        Ok(Self {
            writer,
            format,
            path: final_path,
            tmp_path,
            items_exported: 0,
            first_json: true,
            finished: false,
        })
    }

    /// Append one row. Returns `Ok` even if the cancel flag is set; the caller
    /// checks the returned bool and can stop calling.
    pub fn write_row(&mut self, row: &ExportRow) -> Result<(), ExportError> {
        match self.format {
            ExportFormat::Csv => {
                let mut csv = csv::Writer::from_writer(&mut self.writer);
                write_csv_row(&mut csv, row)?;
                csv.flush()?;
            }
            ExportFormat::Json => {
                if !self.first_json {
                    self.writer.write_all(b",")?;
                }
                self.first_json = false;
                let json = serde_json::to_vec(row)?;
                self.writer.write_all(&json)?;
            }
        }
        self.items_exported += 1;
        Ok(())
    }

    /// Close the envelope and return the report.
    ///
    /// VTRFIX-SEC-H33: the temp file is fsynced and atomically renamed onto
    /// the final path; on failure the partial temp file is removed so no
    /// torn plaintext survives.
    pub fn finish(mut self) -> Result<ExportReport, ExportError> {
        if self.finished {
            return Err(ExportError::Io("already finished".into()));
        }
        let final_path = self.path.clone();
        let tmp_path = self.tmp_path.clone();
        let report = (|| -> Result<ExportReport, ExportError> {
            if matches!(self.format, ExportFormat::Json) {
                self.writer.write_all(b"]")?;
            }
            self.writer.flush()?;
            self.finished = true;
            let bytes_written = self
                .writer
                .into_inner()
                .map_err(|e| ExportError::Io(e.to_string()))?
                .metadata()
                .map(|m| m.len())
                .unwrap_or(0);
            private_atomic_commit(&tmp_path, &final_path)?;
            Ok(ExportReport {
                items_exported: self.items_exported,
                bytes_written,
                format: self.format,
                path: final_path,
                cancelled: false,
            })
        })();
        if report.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
        report
    }

    /// VTRFIX-BUG-M14: number of rows written so far.
    pub fn items_exported(&self) -> u64 {
        self.items_exported
    }
}

pub fn export_rows(
    rows: impl IntoIterator<Item = ExportRow>,
    format: ExportFormat,
    path: impl AsRef<Path>,
    cancel: &AtomicBool,
    progress: impl Fn(u64, u64),
) -> Result<ExportReport, ExportError> {
    let final_path = path.as_ref().to_path_buf();
    // VTRFIX-SEC-H33: write to a 0600 temp sibling, then fsync + atomic rename.
    // A cancelled export still publishes the partial file (documented TDD #5
    // behavior: the user may inspect/resume), but it lands as 0600 and complete
    // on disk (no torn final file from a crash mid-write).
    let (file, tmp_path) = open_private_temp(&final_path)?;
    let mut writer = std::io::BufWriter::new(file);

    let report = (|| -> Result<ExportReport, ExportError> {
        let mut items_exported: u64 = 0;
        let mut cancelled = false;

        match format {
            ExportFormat::Csv => {
                let mut csv = csv::Writer::from_writer(&mut writer);
                // Header row.
                csv.write_record([
                    "uuid", "title", "username", "password", "urls", "notes", "totp",
                ])?;
                for row in rows {
                    if cancel.load(Ordering::Relaxed) {
                        cancelled = true;
                        break;
                    }
                    write_csv_row(&mut csv, &row)?;
                    items_exported += 1;
                    progress(items_exported, 0);
                }
                csv.flush()?;
            }
            ExportFormat::Json => {
                // Streaming JSON array: open, write each object with separators,
                // close. Avoids building the whole array in memory.
                writer.write_all(b"[")?;
                let mut first = true;
                for row in rows {
                    if cancel.load(Ordering::Relaxed) {
                        cancelled = true;
                        break;
                    }
                    if !first {
                        writer.write_all(b",")?;
                    }
                    first = false;
                    let json = serde_json::to_vec(&row)?;
                    writer.write_all(&json)?;
                    items_exported += 1;
                    progress(items_exported, 0);
                }
                writer.write_all(b"]")?;
                writer.flush()?;
            }
        }

        let bytes_written = writer
            .into_inner()
            .map_err(|e| ExportError::Io(e.to_string()))?
            .metadata()
            .map(|m| m.len())
            .unwrap_or(0);
        private_atomic_commit(&tmp_path, &final_path)?;
        Ok(ExportReport {
            items_exported,
            bytes_written,
            format,
            path: final_path,
            cancelled,
        })
    })();
    if report.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    report
}

fn write_csv_row(
    csv: &mut csv::Writer<&mut std::io::BufWriter<std::fs::File>>,
    row: &ExportRow,
) -> Result<(), ExportError> {
    let totp = row
        .totp
        .as_ref()
        .map(|t| {
            format!(
                "otpauth://totp/{}?secret={}",
                row.title,
                t.secret_base32.as_str()
            )
        })
        .unwrap_or_default();
    // csv::Writer auto-quotes/escapes fields with delimiters, quotes, or
    // newlines (RFC 4180), so pass raw values and let it handle quoting.
    // VTRFIX-BUG-M13 (wired): RFC quoting alone does NOT neutralize formula
    // injection — a title starting with `=`/`+`/`-`/`@` executes as a
    // spreadsheet formula on open. Every text cell goes through
    // `sanitize_csv_cell` (the uuid is hex and cannot start a formula).
    let record = [
        row.uuid.to_string(),
        sanitize_csv_cell(&row.title),
        sanitize_csv_cell(&row.username),
        sanitize_csv_cell(row.password.as_str()),
        sanitize_csv_cell(&row.urls.join(" | ")),
        sanitize_csv_cell(row.notes.as_str()),
        sanitize_csv_cell(&totp),
    ];
    csv.write_record(record)?;
    Ok(())
}

/// Convenience: build a shared cancel flag.
pub fn cancel_flag() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}

/// Total items in an iterator without consuming it (for progress totals).
pub fn count_total(rows: &[ExportRow]) -> u64 {
    rows.len() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::row::TotpExport;
    use std::io::Read;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tempfile::NamedTempFile;
    use uuid::Uuid;
    use zeroize::Zeroizing;

    fn sample_row(i: u64) -> ExportRow {
        ExportRow {
            uuid: Uuid::new_v4(),
            title: format!("Site {i}"),
            username: format!("user{i}@example.com"),
            password: Zeroizing::new(format!("pass-{i}-secret")),
            urls: vec![
                format!("https://site{i}.example.com"),
                format!("https://m{i}.example.com"),
            ],
            notes: Zeroizing::new(format!("notes for {i}")),
            totp: Some(TotpExport {
                algorithm: "Sha1".into(),
                digits: 6,
                period: 30,
                secret_base32: Zeroizing::new("JBSWY3DPEHPK3PXP".into()),
            }),
        }
    }

    // TDD #1: 100 items -> CSV, then re-parse the CSV and assert fields match.
    #[test]
    fn tdd1_csv_roundtrip_preserves_all_fields() {
        let rows: Vec<ExportRow> = (0..100).map(sample_row).collect();
        let expected = rows.clone();

        let file = NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        let no_cancel = AtomicBool::new(false);
        let report =
            export_rows(rows, ExportFormat::Csv, path, &no_cancel, |_, _| {}).expect("export csv");
        assert_eq!(report.items_exported, 100);

        let mut buf = String::new();
        std::fs::File::open(path)
            .unwrap()
            .read_to_string(&mut buf)
            .unwrap();
        let mut rdr = csv::Reader::from_reader(buf.as_bytes());
        let parsed: Vec<csv::StringRecord> = rdr.records().map(|r| r.unwrap()).collect();
        assert_eq!(parsed.len(), 100, "100 data rows");
        for (i, rec) in parsed.iter().enumerate() {
            assert_eq!(rec.get(1).unwrap(), expected[i].title);
            assert_eq!(rec.get(2).unwrap(), expected[i].username);
            assert_eq!(rec.get(3).unwrap(), expected[i].password.as_str());
            assert_eq!(rec.get(4).unwrap(), expected[i].urls.join(" | "));
            assert_eq!(rec.get(5).unwrap(), expected[i].notes.as_str());
            assert!(rec.get(6).unwrap().contains("JBSWY3DPEHPK3PXP"));
        }
    }

    // TDD #2: JSON export validates the schema (uuid, title, username, password,
    // urls, notes, totp).
    #[test]
    fn tdd2_json_schema_has_required_fields() {
        let rows = vec![sample_row(1)];
        let file = NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        let no_cancel = AtomicBool::new(false);
        export_rows(rows, ExportFormat::Json, path, &no_cancel, |_, _| {}).unwrap();

        let mut buf = String::new();
        std::fs::File::open(path)
            .unwrap()
            .read_to_string(&mut buf)
            .unwrap();
        let parsed: Vec<serde_json::Value> = serde_json::from_str(&buf).unwrap();
        assert_eq!(parsed.len(), 1);
        let obj = &parsed[0];
        for key in [
            "uuid", "title", "username", "password", "urls", "notes", "totp",
        ] {
            assert!(obj.get(key).is_some(), "missing field {key}");
        }
        assert!(obj["urls"].is_array());
        assert!(obj["totp"].get("secret_base32").is_some());
    }

    // TDD #3: 10k items export via a streaming iterator (no holding all in a
    // Vec) and complete; the writer consumes one row at a time.
    #[test]
    fn tdd3_streaming_export_10k_items() {
        let file = NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        let no_cancel = AtomicBool::new(false);
        let report = export_rows(
            (0..10_000).map(sample_row),
            ExportFormat::Csv,
            path,
            &no_cancel,
            |_, _| {},
        )
        .expect("export 10k");
        assert_eq!(report.items_exported, 10_000);

        let mut buf = String::new();
        std::fs::File::open(path)
            .unwrap()
            .read_to_string(&mut buf)
            .unwrap();
        let lines = buf.lines().count();
        assert_eq!(lines, 10_001, "header + 10k rows");
        assert!(report.bytes_written > 0);
    }

    // TDD #5: cancellation flag stops the export early and marks it cancelled.
    #[test]
    fn tdd5_cancel_flag_stops_export() {
        let file = NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        let cancel = AtomicBool::new(false);

        let progress = |done: u64, _total: u64| {
            if done >= 10 {
                cancel.store(true, Ordering::Relaxed);
            }
        };

        let report = export_rows(
            (0..10_000).map(sample_row),
            ExportFormat::Csv,
            path,
            &cancel,
            progress,
        )
        .expect("export with cancel");
        assert!(report.cancelled, "report marked cancelled");
        assert!(report.items_exported < 10_000, "stopped early");
        assert!(
            report.items_exported >= 10,
            "got at least up to the cancel point"
        );
    }

    // VTRFIX-SEC-H33: the exported plaintext file must be 0600 on unix and
    // published atomically — no `.vautr-tmp` residue at the final path.
    #[cfg(unix)]
    #[test]
    fn export_file_is_private_0600_and_atomic() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("vault.json");
        let no_cancel = AtomicBool::new(false);
        let report = export_rows(
            (0..5).map(sample_row),
            ExportFormat::Json,
            &path,
            &no_cancel,
            |_, _| {},
        )
        .expect("export");

        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "export must not be world-readable");
        assert!(!path.with_extension("json.vautr-tmp").exists());
        assert!(!dir.path().join("vault.json.vautr-tmp").exists());
        assert_eq!(report.items_exported, 5);
        // Content intact after the atomic rename.
        let buf = std::fs::read_to_string(&path).unwrap();
        assert!(buf.starts_with('[') && buf.ends_with(']'));
    }

    // VTRFIX-SEC-H33: a cancelled export still publishes its (0600) partial
    // file via the atomic commit — the TDD #5 inspect/resume contract holds.
    #[cfg(unix)]
    #[test]
    fn cancelled_export_publishes_partial_0600_without_tmp_residue() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("partial.csv");
        let cancel = AtomicBool::new(false);
        let progress = |done: u64, _total: u64| {
            if done >= 10 {
                cancel.store(true, Ordering::Relaxed);
            }
        };
        let report = export_rows(
            (0..10_000).map(sample_row),
            ExportFormat::Csv,
            &path,
            &cancel,
            progress,
        )
        .expect("cancelled export");
        assert!(report.cancelled);

        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(!dir.path().join("partial.csv.vautr-tmp").exists());
        let buf = std::fs::read_to_string(&path).unwrap();
        assert!(buf.lines().count() >= 11, "header + partial rows kept");
    }

    // CSV cell escaping (RFC 4180): comma, quote, newline.
    #[test]
    fn csv_cell_escaping_handles_special_chars() {
        let row = ExportRow {
            uuid: Uuid::new_v4(),
            title: "He said \"hello\", world".into(),
            username: "a,b".into(),
            password: Zeroizing::new("p".into()),
            urls: vec![],
            notes: Zeroizing::new("line1\nline2".into()),
            totp: None,
        };
        let file = NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        let no_cancel = AtomicBool::new(false);
        export_rows(vec![row], ExportFormat::Csv, path, &no_cancel, |_, _| {}).unwrap();

        let mut buf = String::new();
        std::fs::File::open(path)
            .unwrap()
            .read_to_string(&mut buf)
            .unwrap();
        let mut rdr = csv::Reader::from_reader(buf.as_bytes());
        let rec = rdr.records().next().unwrap().unwrap();
        assert_eq!(rec.get(1).unwrap(), "He said \"hello\", world");
        assert_eq!(rec.get(2).unwrap(), "a,b");
        assert_eq!(rec.get(5).unwrap(), "line1\nline2");
    }
}

/// VTRFIX-BUG-M13: prefix dangerous leading characters so a spreadsheet does
/// not interpret a vault field as a formula. Standard mitigation: prepend a
/// single quote when the cell starts with =, +, -, @, tab or CR.
pub fn sanitize_csv_cell(raw: &str) -> String {
    let first = raw.chars().next();
    match first {
        Some('=') | Some('+') | Some('-') | Some('@') | Some('\t') | Some('\r') => {
            format!("'{}", raw)
        }
        _ => raw.to_string(),
    }
}
