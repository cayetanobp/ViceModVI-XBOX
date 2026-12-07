//! Change journals for archive copies written by ViceModVI.
//!
//! A writer records which catalog entries it changed, the byte ranges it
//! rewrote, and the fingerprints of the source before and of the copy after.
//! When that copy later replaces a cataloged source, [`crate::reconcile`]
//! finds the journal by the copy's length and sampled hash, confirms the
//! rewritten ranges against their recorded SHA-256, and refreshes only the
//! listed entries instead of rescanning the archive. The range hashes matter
//! because a small in-place edit usually misses every sampled block, which
//! leaves the copy's sampled hash equal to the original's.
//!
//! Journals live in the local application data folder, not beside the copy,
//! so a copy that is renamed or moved over the original still finds its
//! journal. They hold no game data: only identifiers, offsets and hashes.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{
    catalog::{ByteRange, Fingerprint},
    files, Error, Result,
};

pub const VERSION: i32 = 1;

/// One changed catalog entry. `entry` is the asset id without its source id
/// prefix (`dictionary:1010`, `ttpf:12`), because the source id depends on
/// the catalog that reads the archive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JournalEntry {
    pub entry: String,
    #[serde(default)]
    pub native_key: Option<String>,
    /// Byte ranges of the archive that the writer rewrote for this entry.
    /// Empty when the writer moved data, as the TTPF writer does.
    #[serde(default)]
    pub ranges: Vec<ByteRange>,
    /// SHA-256 of the bytes in `ranges`, joined in order, in the source.
    #[serde(default)]
    pub before_sha256: Option<String>,
    /// The same hash in the copy.
    #[serde(default)]
    pub after_sha256: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeJournal {
    pub version: i32,
    /// `rpf9` or `ttpf`.
    pub format: String,
    /// Fingerprint of the source the copy was made from.
    pub before: Fingerprint,
    /// Fingerprint of the copy as written, including its full SHA-256.
    pub after: Fingerprint,
    /// Whether every byte outside `entries[].ranges` is identical to the
    /// source, so entry offsets did not move.
    pub layout_preserved: bool,
    pub entries: Vec<JournalEntry>,
}

impl ChangeJournal {
    /// The journal's entry suffix for an asset id of source `source_id`.
    pub fn entry_of(source_id: &str, asset_id: &str) -> String {
        asset_id.strip_prefix(source_id).and_then(|tail| tail.strip_prefix(':')).unwrap_or(asset_id).to_string()
    }
}

/// A folder of journals keyed by the copy's length and sampled hash.
#[derive(Clone, Debug)]
pub struct JournalStore {
    folder: PathBuf,
}

impl JournalStore {
    /// The store in the local application data folder.
    pub fn local() -> Option<Self> {
        Some(Self { folder: crate::cache::data_folder()?.join("ViceModVI").join("change-journal") })
    }

    pub fn at(folder: &Path) -> Self {
        Self { folder: folder.to_path_buf() }
    }

    /// File name prefix shared by every copy with this length and sampled
    /// hash. Several copies of one original can share it.
    fn prefix(length: i64, samples_sha256: &str) -> Option<String> {
        let valid = !samples_sha256.is_empty() && samples_sha256.bytes().all(|b| b.is_ascii_hexdigit());
        valid.then(|| format!("{length:016X}-{}-", samples_sha256.to_ascii_uppercase()))
    }

    /// Saves `journal` and returns its path.
    pub fn record(&self, journal: &ChangeJournal) -> Result<PathBuf> {
        let prefix = Self::prefix(journal.after.length, &journal.after.samples_sha256)
            .ok_or_else(|| Error::invalid("The journal has no sampled hash."))?;
        let hash = &journal.after.sha256;
        if !journal.after.has_full_hash() || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::invalid("The journal has no full hash of the copy."));
        }
        std::fs::create_dir_all(&self.folder)?;
        let path = self.folder.join(format!("{prefix}{}.json", &hash[..hash.len().min(16)]));
        files::save(&path, journal, true)?;
        Ok(path)
    }

    /// Journals of copies with this length and sampled hash.
    pub fn find(&self, length: i64, samples_sha256: &str) -> Vec<ChangeJournal> {
        let Some(prefix) = Self::prefix(length, samples_sha256) else { return Vec::new() };
        let Ok(entries) = std::fs::read_dir(&self.folder) else { return Vec::new() };
        let mut found: Vec<ChangeJournal> = entries
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
            .filter_map(|entry| files::load::<ChangeJournal>(&entry.path()).ok())
            .filter(|journal| {
                journal.version == VERSION
                    && journal.after.length == length
                    && journal.after.samples_sha256.eq_ignore_ascii_case(samples_sha256)
                    && journal.after.has_full_hash()
            })
            .collect();
        found.sort_by(|a, b| a.after.sha256.cmp(&b.after.sha256));
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn print(length: i64, sha: &str, samples: &str) -> Fingerprint {
        Fingerprint {
            length,
            sha256: sha.into(),
            samples_sha256: samples.into(),
            last_write_utc: chrono::DateTime::from_timestamp(0, 0).unwrap(),
        }
    }

    #[test]
    fn records_and_finds_by_length_and_samples() {
        let dir = tempfile::tempdir().unwrap();
        let store = JournalStore::at(dir.path());
        let journal = ChangeJournal {
            version: VERSION,
            format: "rpf9".into(),
            before: print(10, "AA", "BB"),
            after: print(10, "CC", "DD"),
            layout_preserved: true,
            entries: vec![JournalEntry {
                entry: "dictionary:1010".into(),
                native_key: None,
                ranges: vec![ByteRange::new(16, 4)],
                before_sha256: None,
                after_sha256: None,
            }],
        };
        store.record(&journal).unwrap();
        let mut second = journal.clone();
        second.after.sha256 = "EE".into();
        store.record(&second).unwrap();
        assert_eq!(store.find(10, "DD"), [journal, second]);
        assert!(store.find(11, "DD").is_empty());
        assert!(store.find(10, "BB").is_empty());
        assert!(store.find(10, "../x").is_empty());
        assert_eq!(ChangeJournal::entry_of("12", "12:dictionary:1010:texture:0"), "dictionary:1010:texture:0");
    }
}
