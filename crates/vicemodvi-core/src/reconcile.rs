//! Reconciles a saved catalog with the files of the folder it is opened from.
//!
//! [`open_folder`] loads the catalog and runs the quick check on every
//! source: length, modified time and the sampled SHA-256 (eight 4 KiB
//! blocks). Unchanged sources are reused as they are. Changed, added and
//! missing sources are reported, and their entries wait for validation.
//!
//! A changed source is then refreshed on its own, never by rescanning the
//! folder:
//!
//! - [`refresh_partial`] reads only what the format allows. A TTPF pool's
//!   entries depend only on its RDS5 chunk table and ETPF texture tables, so
//!   those tables are read and no texture data. An RPF9 copy written by
//!   ViceModVI has a [change journal](crate::journal) that lists the
//!   rewritten byte ranges, so only those entries are revalidated.
//! - [`reindex`] rescans one source when no partial refresh is possible,
//!   for example an RPF9 archive changed by another tool.
//! - [`verify`] hashes one source in full, for when a sampled check is not
//!   certain enough.
//!
//! Each refresh returns a [`SourceRefresh`]; [`apply`] builds a new catalog
//! from the current one and a set of refreshes, so a canceled or failed
//! refresh never leaves a partially updated catalog.

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
    sync::atomic::{AtomicI64, Ordering},
};

use chrono::{DateTime, Utc};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{
    cache,
    catalog::{self, group_digits, Asset, ByteRange, Catalog, Fingerprint, Source},
    journal::{ChangeJournal, JournalStore},
    native::{pool::PoolIndex, scan},
    time,
    util::{hex_upper, path_text},
    xbox_assets::{self, Progress},
    Cancel, Error, Result,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SourceState {
    /// Length, modified time and sampled bytes match the catalog.
    Unchanged,
    /// The modified time changed, but the length and sampled bytes match.
    Modified,
    /// The length or the sampled bytes differ.
    Changed,
    /// The cataloged file is gone or unreadable.
    Missing,
    /// An RPF or TTPF file in the folder that the catalog does not list.
    Added,
}

impl SourceState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unchanged => "Unchanged",
            Self::Modified => "Modified time changed",
            Self::Changed => "Changed",
            Self::Missing => "Missing",
            Self::Added => "New",
        }
    }

    /// Whether the cataloged entries of a source in this state can be read.
    pub fn is_usable(self) -> bool {
        self == Self::Unchanged
    }
}

/// The quick check of one source.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceCheck {
    /// `None` for a file the catalog does not list.
    pub source_id: Option<String>,
    pub path: String,
    pub format: String,
    pub state: SourceState,
    pub detail: String,
    pub bytes_read: i64,
    pub length: Option<i64>,
    pub samples_sha256: Option<String>,
    #[serde(skip)]
    modified: Option<DateTime<Utc>>,
}

impl SourceCheck {
    pub fn file_name(&self) -> String {
        Path::new(&self.path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| self.path.clone())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Reconciliation {
    pub sources: Vec<SourceCheck>,
}

impl Reconciliation {
    pub fn bytes_read(&self) -> i64 {
        self.sources.iter().map(|s| s.bytes_read).sum()
    }

    pub fn count(&self, state: SourceState) -> usize {
        self.sources.iter().filter(|s| s.state == state).count()
    }

    /// True when every cataloged source is unchanged and no file was added.
    pub fn is_clean(&self) -> bool {
        self.sources.iter().all(|s| s.state == SourceState::Unchanged)
    }

    /// Sources that need a refresh, a verification or attention.
    pub fn pending(&self) -> impl Iterator<Item = &SourceCheck> {
        self.sources.iter().filter(|s| s.state != SourceState::Unchanged)
    }

    /// One line for a status bar.
    pub fn summary(&self) -> String {
        let total = self.sources.iter().filter(|s| s.source_id.is_some()).count();
        let unchanged = self.count(SourceState::Unchanged);
        let mut parts = vec![format!("{unchanged} of {total} sources unchanged")];
        for (state, word) in [
            (SourceState::Changed, "changed"),
            (SourceState::Modified, "with a new modified time"),
            (SourceState::Added, "new"),
            (SourceState::Missing, "missing"),
        ] {
            let count = self.count(state);
            if count > 0 {
                parts.push(format!("{count} {word}"));
            }
        }
        format!("{} · {} bytes read", parts.join(" · "), group_digits(self.bytes_read()))
    }
}

/// Loads `saved`, resolves its sources under `folder` and checks each one
/// against the files there. Nothing is reindexed.
pub fn open_folder(saved: &Path, folder: &Path, cancel: &Cancel) -> Result<(Catalog, Reconciliation)> {
    let mut catalog = Catalog::load(saved)?;
    catalog.relocate(folder, cancel)?;
    let mut sources = Vec::with_capacity(catalog.sources.len());
    for source in &catalog.sources {
        cancel.check()?;
        sources.push(check_source(source));
    }
    let known: HashSet<String> = catalog.sources.iter().map(|s| s.path.to_uppercase()).collect();
    for file in xbox_assets::source_files(folder)? {
        cancel.check()?;
        let path = path_text(&file);
        if known.contains(&path.to_uppercase()) {
            continue;
        }
        let length = std::fs::metadata(&file).ok().map(|m| m.len() as i64);
        sources.push(SourceCheck {
            source_id: None,
            format: format_of(&path).to_string(),
            path,
            state: SourceState::Added,
            detail: "The saved catalog does not list this file. Index it to add its entries.".into(),
            bytes_read: 0,
            length,
            samples_sha256: None,
            modified: None,
        });
    }
    Ok((catalog, Reconciliation { sources }))
}

fn format_of(path: &str) -> &'static str {
    match crate::util::extension(Path::new(path)).as_str() {
        ".rpf" => "rpf9",
        ".ttpf" => "ttpf",
        _ => "unknown",
    }
}

struct Quick {
    length: i64,
    modified: DateTime<Utc>,
    samples: String,
    bytes: i64,
}

fn quick(path: &Path) -> Result<Quick> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len() as i64;
    let modified = time::last_write_utc(path)?;
    let (samples, bytes) = catalog::sample(&mut file, length)?;
    Ok(Quick { length, modified, samples, bytes })
}

/// Length, modified time and sampled hash of one cataloged source.
pub fn check_source(source: &Source) -> SourceCheck {
    let mut check = SourceCheck {
        source_id: Some(source.id.clone()),
        path: source.path.clone(),
        format: source.format.clone(),
        state: SourceState::Unchanged,
        detail: String::new(),
        bytes_read: 0,
        length: None,
        samples_sha256: None,
        modified: None,
    };
    let current = match quick(source.path()) {
        Ok(current) => current,
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            check.state = SourceState::Missing;
            check.detail = "The file is no longer in the folder. Its entries stay listed but cannot be read.".into();
            return check;
        }
        Err(error) => {
            check.state = SourceState::Missing;
            check.detail = format!("The file cannot be read: {error}");
            return check;
        }
    };
    let expected = &source.fingerprint;
    (check.state, check.detail) = if current.length != expected.length {
        (
            SourceState::Changed,
            format!("The length changed from {} to {} bytes.", group_digits(expected.length), group_digits(current.length)),
        )
    } else if current.samples != expected.samples_sha256 {
        (SourceState::Changed, "The sampled bytes differ from the catalog.".into())
    } else if current.modified != expected.last_write_utc {
        (
            SourceState::Modified,
            "The modified time changed, but the length and sampled bytes match. The sampled hash reads eight 4 KiB blocks and \
             can miss an edit elsewhere in the file. Verify the full SHA-256 to be certain."
                .into(),
        )
    } else {
        (SourceState::Unchanged, "Length, modified time and sampled bytes match the catalog.".into())
    };
    check.bytes_read = current.bytes;
    check.length = Some(current.length);
    check.samples_sha256 = Some(current.samples);
    check.modified = Some(current.modified);
    check
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RefreshMethod {
    /// A full SHA-256 confirmed the cataloged entries.
    Verified,
    /// A ViceModVI change journal named the changed entries.
    Journal,
    /// The TTPF tables were reread without any texture data.
    PoolTables,
    /// The whole source was indexed again.
    Reindex,
}

impl RefreshMethod {
    pub fn label(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Journal => "refreshed from the change journal",
            Self::PoolTables => "refreshed from the pool tables",
            Self::Reindex => "reindexed",
        }
    }
}

/// New fingerprint and entries for one source.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceRefresh {
    pub source: Source,
    #[serde(skip)]
    pub assets: Vec<Asset>,
    pub method: RefreshMethod,
    pub detail: String,
    /// Bytes read from the source by the quick check and the refresh.
    pub bytes_read: i64,
    pub entries: usize,
    /// Entries that are new or whose catalog fields changed, plus entries a
    /// change journal names. Previews and links of these need reloading.
    pub changed_entries: Vec<String>,
    pub removed_entries: Vec<String>,
}

pub enum Partial {
    Ready(Box<SourceRefresh>),
    /// Why only a full reindex of the source can refresh it.
    Unavailable(String),
}

fn old_assets<'a>(catalog: &'a Catalog, id: &str) -> Vec<&'a Asset> {
    catalog.assets.iter().filter(|a| a.source_id == id).collect()
}

/// Ids of entries that are new or differ, and of entries that disappeared.
fn diff(old: &[&Asset], new: &[Asset]) -> (Vec<String>, Vec<String>) {
    let before: HashMap<&str, &Asset> = old.iter().map(|a| (a.id.as_str(), *a)).collect();
    let after: HashSet<&str> = new.iter().map(|a| a.id.as_str()).collect();
    let changed = new.iter().filter(|a| before.get(a.id.as_str()) != Some(a)).map(|a| a.id.clone()).collect();
    let removed = old.iter().filter(|a| !after.contains(a.id.as_str())).map(|a| a.id.clone()).collect();
    (changed, removed)
}

fn same_content(a: &Fingerprint, b: &Fingerprint) -> bool {
    a.length == b.length && a.samples_sha256 == b.samples_sha256 && a.has_full_hash() && a.sha256 == b.sha256
}

/// Fails when the file changed after its quick check.
fn ensure_stable(check: &SourceCheck) -> Result<()> {
    let path = Path::new(&check.path);
    let length = std::fs::metadata(path)?.len() as i64;
    if Some(length) != check.length || Some(time::last_write_utc(path)?) != check.modified {
        return Err(Error::io(format!("{} changed again while it was refreshed. Open the folder again.", check.file_name())));
    }
    Ok(())
}

const RPF_UNAVAILABLE: &str = "RPF9 archives store no per-entry checksums, and ViceModVI does not decode their directory, so the \
    changed bytes cannot be located. No ViceModVI change journal matches this file. Reindex this archive to refresh its entries; \
    the other sources stay as they are.";

/// Refreshes a changed source from the least data its format allows, or
/// explains why only a reindex can.
pub fn refresh_partial(catalog: &Catalog, check: &SourceCheck, journals: Option<&JournalStore>, cancel: &Cancel) -> Result<Partial> {
    let (Some(id), Some(length), Some(samples), Some(modified)) =
        (check.source_id.as_deref(), check.length, check.samples_sha256.as_deref(), check.modified)
    else {
        return Ok(Partial::Unavailable("Only a readable source that the catalog lists can be refreshed in place.".into()));
    };
    if !matches!(check.state, SourceState::Changed | SourceState::Modified) {
        return Ok(Partial::Unavailable("The source has no change to refresh.".into()));
    }
    cancel.check()?;
    let source = catalog.source(id)?;
    let old = old_assets(catalog, id);
    let read = AtomicI64::new(0);
    let candidates = journals.map(|store| store.find(length, samples)).unwrap_or_default();
    let journal = matching_journal(source, candidates, &read, cancel)?;
    let current = Quick { length, modified, samples: samples.to_string(), bytes: check.bytes_read };
    let refresh = match source.format.as_str() {
        "ttpf" => pool_tables(source, &old, journal.as_ref(), &current, &read, cancel)?,
        "rpf9" => match journal {
            Some(journal) if journal.layout_preserved && journal.before.length == length => {
                match rpf_journal(source, &old, &journal, &current, &read, cancel)? {
                    Ok(refresh) => refresh,
                    Err(reason) => return Ok(Partial::Unavailable(format!("{reason} Reindex this archive to refresh its entries."))),
                }
            }
            _ if check.state == SourceState::Modified => {
                return Ok(Partial::Unavailable(format!(
                    "{RPF_UNAVAILABLE} Because the sampled bytes still match, a full verification may show that nothing changed."
                )))
            }
            _ => return Ok(Partial::Unavailable(RPF_UNAVAILABLE.into())),
        },
        other => return Ok(Partial::Unavailable(format!("Sources of format {other} cannot be refreshed in place."))),
    };
    ensure_stable(check)?;
    Ok(Partial::Ready(Box::new(refresh)))
}

/// SHA-256 of `ranges` of `path`, joined in order.
fn ranges_digest(path: &Path, ranges: &[ByteRange], read: &AtomicI64, cancel: &Cancel) -> Result<String> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len() as i64;
    let mut digest = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    for range in ranges {
        range.validate(length)?;
        file.seek(SeekFrom::Start(range.offset as u64))?;
        let mut remaining = range.length;
        while remaining > 0 {
            cancel.check()?;
            let count = remaining.min(buffer.len() as i64) as usize;
            file.read_exact(&mut buffer[..count])?;
            digest.update(&buffer[..count]);
            read.fetch_add(count as i64, Ordering::Relaxed);
            remaining -= count as i64;
        }
    }
    Ok(hex_upper(&digest.finalize()))
}

/// The first journal that was written from this catalog's version of the
/// source and whose changes are present in the current file.
///
/// A journal is found by the copy's length and sampled hash, which a small
/// in-place edit leaves equal to the original's. So unless the sampled hash
/// already tells the copy from the original, every rewritten range must hash
/// to its recorded "after" value and differ from its "before" value.
fn matching_journal(source: &Source, candidates: Vec<ChangeJournal>, read: &AtomicI64, cancel: &Cancel) -> Result<Option<ChangeJournal>> {
    for journal in candidates {
        if journal.format != source.format || !same_content(&journal.before, &source.fingerprint) || journal.entries.is_empty() {
            continue;
        }
        let distinct = journal.before.length != journal.after.length || journal.before.samples_sha256 != journal.after.samples_sha256;
        let mut confirmed = true;
        for entry in &journal.entries {
            match (&entry.before_sha256, &entry.after_sha256) {
                (Some(before), Some(after)) if !entry.ranges.is_empty() && before != after => {
                    if &ranges_digest(source.path(), &entry.ranges, read, cancel)? != after {
                        confirmed = false;
                        break;
                    }
                }
                _ if distinct => {}
                _ => {
                    confirmed = false;
                    break;
                }
            }
        }
        if confirmed {
            return Ok(Some(journal));
        }
    }
    Ok(None)
}

fn pool_tables(
    source: &Source,
    old: &[&Asset],
    journal: Option<&ChangeJournal>,
    current: &Quick,
    read: &AtomicI64,
    cancel: &Cancel,
) -> Result<SourceRefresh> {
    let index = PoolIndex::read(source.path(), cancel)?;
    if index.info.source_length != current.length {
        return Err(Error::io("The texture pool changed while its tables were read."));
    }
    let assets = xbox_assets::pool_assets(&source.id, &index, &|_| {}, cancel)?;
    let (mut changed, removed) = diff(old, &assets);
    let present: HashSet<&str> = assets.iter().map(|a| a.id.as_str()).collect();
    for entry in journal.iter().flat_map(|j| &j.entries) {
        let id = format!("{}:{}", source.id, entry.entry);
        if present.contains(id.as_str()) && !changed.contains(&id) {
            changed.push(id);
        }
    }
    let read = read.fetch_add(index.metadata_bytes, Ordering::Relaxed) + index.metadata_bytes;
    let fingerprint = Fingerprint {
        length: current.length,
        sha256: journal.map(|j| j.after.sha256.clone()).unwrap_or_default(),
        samples_sha256: current.samples.clone(),
        last_write_utc: current.modified,
    };
    let tables = format!(
        "Read the RDS5 chunk table and ETPF texture tables ({} of {} bytes). Pool entries are addressed by native index, so no texture data was read.",
        group_digits(read),
        group_digits(current.length)
    );
    let (method, detail) = match journal {
        Some(journal) => (
            RefreshMethod::Journal,
            format!("A ViceModVI change journal names {} changed entries. {tables} The full SHA-256 comes from the journal.", journal.entries.len()),
        ),
        None => (
            RefreshMethod::PoolTables,
            format!("{tables} Changed texture data is not attributed to entries. The full SHA-256 is pending until the source is verified."),
        ),
    };
    Ok(SourceRefresh {
        source: Source { fingerprint, ..source.clone() },
        entries: assets.len(),
        assets,
        method,
        detail,
        bytes_read: current.bytes + read,
        changed_entries: changed,
        removed_entries: removed,
    })
}

fn overlaps(a: &ByteRange, b: &ByteRange) -> bool {
    a.offset < b.offset + b.length && b.offset < a.offset + a.length
}

/// Revalidates only the dictionaries a journal names. Returns the reason
/// when the journal does not establish the changed entries reliably.
fn rpf_journal(
    source: &Source,
    old: &[&Asset],
    journal: &ChangeJournal,
    current: &Quick,
    read: &AtomicI64,
    cancel: &Cancel,
) -> Result<std::result::Result<SourceRefresh, String>> {
    let mut replaced: HashMap<String, Vec<Asset>> = HashMap::new();
    let changed_ranges: Vec<&ByteRange> = journal.entries.iter().flat_map(|e| &e.ranges).collect();
    for entry in &journal.entries {
        cancel.check()?;
        let id = format!("{}:{}", source.id, entry.entry);
        let Some(dictionary) = old.iter().find(|a| a.id == id) else {
            return Ok(Err(format!("The change journal names {id}, which this catalog does not list.")));
        };
        let Some(range) = dictionary.range.as_ref().filter(|_| dictionary.kind == "dictionary") else {
            return Ok(Err(format!("The change journal names {id}, which is not a standalone texture dictionary.")));
        };
        if entry.ranges.iter().any(|r| r.offset < range.offset || r.offset + r.length > range.offset + range.length) {
            return Ok(Err(format!("The change journal reports bytes outside {id}.")));
        }
        let found = scan::recover_dictionaries_counted(source.path(), current.length, &[range.offset], cancel, read)?;
        let Some(found) = found.into_iter().next() else {
            return Ok(Err(format!("{id} no longer validates at its offset.")));
        };
        let assets = xbox_assets::dictionary_assets(source, &found);
        if assets[0].range != dictionary.range || assets[0].segments != dictionary.segments {
            return Ok(Err(format!("{id} moved or changed size.")));
        }
        replaced.insert(id, assets);
    }
    for asset in old {
        if replaced.contains_key(&asset.id) || asset.parent_id.as_ref().is_some_and(|p| replaced.contains_key(p)) {
            continue;
        }
        let ranges = asset.segments.iter().flatten().chain(asset.range.iter());
        if ranges.into_iter().any(|r| changed_ranges.iter().any(|c| overlaps(r, c))) {
            return Ok(Err(format!("The changed bytes also belong to {}, which the journal does not name.", asset.id)));
        }
    }
    let mut assets = Vec::with_capacity(old.len());
    for asset in old {
        if let Some(fresh) = replaced.get(&asset.id) {
            assets.extend(fresh.iter().cloned());
        } else if !asset.parent_id.as_ref().is_some_and(|p| replaced.contains_key(p)) {
            assets.push((*asset).clone());
        }
    }
    let (_, removed) = diff(old, &assets);
    let changed: Vec<String> = replaced.values().flatten().map(|a| a.id.clone()).collect();
    let bytes = read.load(Ordering::Relaxed);
    let detail = format!(
        "A ViceModVI change journal names {} entries and {} rewritten byte ranges, and those ranges match the journal. \
         Revalidated the entries by reading {} of {} bytes, plus {} sampled bytes. The full SHA-256 comes from the journal.",
        journal.entries.len(),
        changed_ranges.len(),
        group_digits(bytes),
        group_digits(current.length),
        group_digits(current.bytes)
    );
    let fingerprint = Fingerprint {
        length: current.length,
        sha256: journal.after.sha256.clone(),
        samples_sha256: current.samples.clone(),
        last_write_utc: current.modified,
    };
    Ok(Ok(SourceRefresh {
        source: Source { fingerprint, ..source.clone() },
        entries: assets.len(),
        assets,
        method: RefreshMethod::Journal,
        detail,
        bytes_read: current.bytes + bytes,
        changed_entries: changed,
        removed_entries: removed,
    }))
}

/// Indexes one source again: a changed source under its own id, or an
/// added file under `id` (see [`next_source_id`]). With `use_cache`, a valid
/// per-source cache entry is reused and the result is stored there.
pub fn reindex(
    catalog: &Catalog,
    check: &SourceCheck,
    id: &str,
    use_cache: bool,
    progress: Option<Progress>,
    cancel: &Cancel,
) -> Result<SourceRefresh> {
    if check.state == SourceState::Missing {
        return Err(Error::invalid(format!("{} is missing.", check.file_name())));
    }
    if check.source_id.as_deref().is_some_and(|known| known != id) {
        return Err(Error::argument("A cataloged source keeps its id when it is reindexed."));
    }
    let old = old_assets(catalog, id);
    let restored = if use_cache { cache::try_restore(&check.path, id) } else { None };
    let (source, assets, method_detail, bytes) = match restored {
        Some((source, assets)) => {
            (source, assets, "Restored from the local per-source index cache after a sampled check.".to_string(), 32 * 1024)
        }
        None => {
            let (source, assets) = xbox_assets::build_source(&check.path, id, None, false, progress, cancel)?;
            if use_cache {
                cache::store(&source, &assets);
            }
            let length = source.fingerprint.length;
            (source, assets, format!("Indexed this source again, reading all {} bytes.", group_digits(length)), length)
        }
    };
    let (changed, removed) = diff(&old, &assets);
    Ok(SourceRefresh {
        source,
        entries: assets.len(),
        assets,
        method: RefreshMethod::Reindex,
        detail: method_detail,
        bytes_read: bytes,
        changed_entries: changed,
        removed_entries: removed,
    })
}

pub enum Verification {
    /// The source matches its entries; the refresh records the fingerprint.
    Matches(Box<SourceRefresh>),
    /// The full hash differs from the catalog.
    Differs { detail: String, bytes_read: i64 },
}

/// Hashes one cataloged source in full and compares it with the catalog.
pub fn verify(catalog: &Catalog, check: &SourceCheck, progress: Option<&dyn Fn(i64)>, cancel: &Cancel) -> Result<Verification> {
    let id = check.source_id.as_deref().ok_or_else(|| Error::argument("Only a cataloged source can be verified."))?;
    let source = catalog.source(id)?;
    let mut file = source.open()?;
    let fresh = Fingerprint::create(source.path(), &mut file, progress, cancel)?;
    let expected = &source.fingerprint;
    let bytes = fresh.length;
    let detail = if !expected.has_full_hash() {
        if fresh.length != expected.length || fresh.samples_sha256 != expected.samples_sha256 {
            return Ok(Verification::Differs {
                detail: "The source changed since its tables were refreshed. Refresh it again first.".into(),
                bytes_read: bytes,
            });
        }
        format!("Recorded the full SHA-256 of all {} bytes.", group_digits(fresh.length))
    } else if fresh.sha256 == expected.sha256 {
        format!("The full SHA-256 of all {} bytes matches the catalog.", group_digits(fresh.length))
    } else {
        return Ok(Verification::Differs { detail: "The full SHA-256 differs from the catalog.".into(), bytes_read: bytes });
    };
    let assets: Vec<Asset> = old_assets(catalog, id).into_iter().cloned().collect();
    Ok(Verification::Matches(Box::new(SourceRefresh {
        source: Source { fingerprint: fresh, ..source.clone() },
        entries: assets.len(),
        assets,
        method: RefreshMethod::Verified,
        detail,
        bytes_read: bytes,
        changed_entries: Vec::new(),
        removed_entries: Vec::new(),
    })))
}

/// The lowest numeric source id above every id in the catalog and `taken`.
pub fn next_source_id(catalog: &Catalog, taken: &[String]) -> String {
    let ids = catalog.sources.iter().map(|s| s.id.as_str()).chain(taken.iter().map(String::as_str));
    let next = ids.filter_map(|id| id.parse::<u64>().ok()).max().map_or(0, |max| max + 1);
    next.to_string()
}

/// A new catalog with each refreshed source and its entries replaced, or
/// added when the catalog does not list it. Entries of other sources keep
/// their order. `catalog` is not modified.
pub fn apply(catalog: &Catalog, refreshes: &[SourceRefresh]) -> Result<Catalog> {
    let mut by_id: HashMap<&str, &SourceRefresh> = HashMap::new();
    for refresh in refreshes {
        if refresh.assets.iter().any(|a| a.source_id != refresh.source.id) {
            return Err(Error::invalid(format!("A refresh of source {} carries entries of another source.", refresh.source.id)));
        }
        if by_id.insert(refresh.source.id.as_str(), refresh).is_some() {
            return Err(Error::invalid(format!("Source {} was refreshed twice.", refresh.source.id)));
        }
    }
    let mut next = Catalog::new();
    next.version = catalog.version;
    next.sources = catalog.sources.iter().map(|s| by_id.get(s.id.as_str()).map_or_else(|| s.clone(), |r| r.source.clone())).collect();
    let listed: HashSet<&str> = catalog.sources.iter().map(|s| s.id.as_str()).collect();
    next.sources.extend(refreshes.iter().filter(|r| !listed.contains(r.source.id.as_str())).map(|r| r.source.clone()));
    let mut emitted: HashSet<&str> = HashSet::new();
    next.assets.reserve(catalog.assets.len());
    for asset in &catalog.assets {
        match by_id.get(asset.source_id.as_str()) {
            Some(refresh) => {
                if emitted.insert(refresh.source.id.as_str()) {
                    next.assets.extend(refresh.assets.iter().cloned());
                }
            }
            None => next.assets.push(asset.clone()),
        }
    }
    for refresh in refreshes {
        if emitted.insert(refresh.source.id.as_str()) {
            next.assets.extend(refresh.assets.iter().cloned());
        }
    }
    next.validate()?;
    Ok(next)
}
