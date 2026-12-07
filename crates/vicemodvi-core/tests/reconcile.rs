//! Reopening a folder whose saved catalog no longer matches every source.

mod support;

use std::path::{Path, PathBuf};

use support::{archive, model_archive, noisy_archive, pool};
use vicemodvi_core::{
    journal::JournalStore,
    pool_writer,
    reconcile::{self, Partial, RefreshMethod, SourceState, Verification},
    rpf_copy, texture_conversion,
    texture_links::{resolve_model, TextureIndex},
    xbox_assets::{self, BuildOptions},
    Cancel, Catalog, Error,
};

const SAVED: &str = "vicemodvi-catalog.json";

/// A game-like folder: a model archive, the pool holding its diffuse texture
/// and an unrelated pool. Returns the folder and the saved catalog.
fn install(root: &Path) -> (PathBuf, Catalog) {
    let folder = root.join("game");
    std::fs::create_dir_all(folder.join("models")).unwrap();
    std::fs::create_dir_all(folder.join("textures")).unwrap();
    std::fs::write(folder.join("models").join("heads.rpf"), model_archive()).unwrap();
    std::fs::write(folder.join("textures").join("heads.ttpf"), pool(&[(256, 256, 71, 9, 0x1111), (64, 64, 28, 7, 0x2222)])).unwrap();
    std::fs::write(folder.join("textures").join("props.ttpf"), pool(&[(64, 64, 28, 7, 0x3333)])).unwrap();
    let files = xbox_assets::source_files(&folder).unwrap();
    let mut catalog = xbox_assets::build(&files, BuildOptions::default(), &Cancel::none()).unwrap();
    catalog.save(&folder.join(SAVED), false).unwrap();
    (folder, catalog)
}

fn source_id(catalog: &Catalog, name: &str) -> String {
    catalog.sources.iter().find(|s| s.path.ends_with(name)).unwrap().id.clone()
}

/// Writes a pool copy with texture 0 replaced and moves it over the source,
/// as a person replacing a head texture would. Returns the writer journal.
fn replace_head_texture(root: &Path, catalog: &Catalog, pool_path: &Path) -> vicemodvi_core::journal::ChangeJournal {
    let mut working = catalog.clone();
    let texture = working.assets.iter().find(|a| a.native_key.as_deref() == Some("0000000000001111") && a.kind == "texture").unwrap().clone();
    let png = root.join("face.png");
    image::RgbaImage::from_fn(256, 256, |x, y| image::Rgba([x as u8, 255 - y as u8, 7, 255])).save(&png).unwrap();
    let replacement = texture_conversion::import(&png).unwrap();
    let copy = root.join("heads-edited.ttpf");
    let result = pool_writer::copy(&mut working, &texture, &replacement, &copy, false, true, &Cancel::none()).unwrap();
    assert!(result.content_changed);
    std::fs::copy(&copy, pool_path).unwrap();
    result.journal
}

#[test]
fn unchanged_folder_reuses_the_saved_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let (folder, built) = install(dir.path());
    let (catalog, report) = reconcile::open_folder(&folder.join(SAVED), &folder, &Cancel::new()).unwrap();
    assert!(report.is_clean(), "{report:#?}");
    assert_eq!(report.sources.len(), 3);
    assert_eq!(catalog.assets, built.assets);
    // Only the sampled blocks were read: at most 32 KiB per source.
    assert!(report.bytes_read() <= 3 * 32 * 1024, "{}", report.bytes_read());
}

#[test]
fn replaced_head_texture_refreshes_only_its_pool() {
    let dir = tempfile::tempdir().unwrap();
    let (folder, built) = install(dir.path());
    let pool_path = folder.join("textures").join("heads.ttpf");
    replace_head_texture(dir.path(), &built, &pool_path);

    let (catalog, report) = reconcile::open_folder(&folder.join(SAVED), &folder, &Cancel::new()).unwrap();
    let heads = source_id(&catalog, "heads.ttpf");
    let pending: Vec<_> = report.pending().collect();
    assert_eq!(pending.len(), 1, "{report:#?}");
    assert_eq!((pending[0].source_id.as_deref(), pending[0].state), (Some(heads.as_str()), SourceState::Changed));

    // No journal: the pool tables alone refresh the entries.
    let Partial::Ready(refresh) = reconcile::refresh_partial(&catalog, pending[0], None, &Cancel::new()).unwrap() else {
        panic!("a TTPF pool refreshes from its tables");
    };
    assert_eq!(refresh.method, RefreshMethod::PoolTables);
    assert!(!refresh.source.fingerprint.has_full_hash());
    // Beyond the sampled check, only the pool tables were read. (This small
    // pool fits in the sample window, so the check read all of it.)
    let length = refresh.source.fingerprint.length;
    let tables = refresh.bytes_read - pending[0].bytes_read;
    assert!(tables > 0 && tables < length / 4, "{tables} of {length}");
    assert!(refresh.changed_entries.is_empty() && refresh.removed_entries.is_empty(), "keys and names are unchanged");

    let updated = reconcile::apply(&catalog, std::slice::from_ref(&refresh)).unwrap();
    for source in updated.sources.iter().filter(|s| s.id != heads) {
        assert_eq!(Some(source), catalog.sources.iter().find(|s| s.id == source.id), "other sources are untouched");
    }
    // The model still links to the replaced texture, which now reads the edit.
    let model = updated.assets.iter().find(|a| a.kind == "model").unwrap();
    let decoded = xbox_assets::read_model(&updated, model).unwrap();
    let links = resolve_model(&updated, &TextureIndex::new(&updated), model, &decoded).unwrap();
    let linked = links[0].texture_id.clone().unwrap();
    assert_eq!(linked, format!("{heads}:ttpf:0"));
    let (after, _) = xbox_assets::read_texture(&updated, updated.get(&linked).unwrap(), &Cancel::none()).unwrap();
    let before = xbox_assets::read_texture(&built, built.get(&linked).unwrap(), &Cancel::none());
    assert!(before.is_err(), "the stale catalog no longer passes the fingerprint check");
    assert_ne!(after.len(), 0);

    // Writers need the full hash; verifying the one source records it.
    let check = reconcile::check_source(updated.source(&heads).unwrap());
    assert_eq!(check.state, SourceState::Unchanged);
    let Verification::Matches(verified) = reconcile::verify(&updated, &check, None, &Cancel::new()).unwrap() else { panic!() };
    assert!(verified.source.fingerprint.has_full_hash());
    let verified = reconcile::apply(&updated, &[*verified]).unwrap();
    let mut file = verified.source(&heads).unwrap().open().unwrap();
    verified.source(&heads).unwrap().fingerprint.check(&pool_path, &mut file, true).unwrap();
}

#[test]
fn pool_journal_names_the_changed_entry_and_keeps_the_full_hash() {
    let dir = tempfile::tempdir().unwrap();
    let (folder, built) = install(dir.path());
    let pool_path = folder.join("textures").join("heads.ttpf");
    let journal = replace_head_texture(dir.path(), &built, &pool_path);
    let store = JournalStore::at(&dir.path().join("journals"));
    store.record(&journal).unwrap();

    let (catalog, report) = reconcile::open_folder(&folder.join(SAVED), &folder, &Cancel::new()).unwrap();
    let check = report.pending().next().unwrap();
    let Partial::Ready(refresh) = reconcile::refresh_partial(&catalog, check, Some(&store), &Cancel::new()).unwrap() else { panic!() };
    let heads = source_id(&catalog, "heads.ttpf");
    assert_eq!(refresh.method, RefreshMethod::Journal);
    assert_eq!(refresh.changed_entries, [format!("{heads}:ttpf:0")]);
    let updated = reconcile::apply(&catalog, &[*refresh]).unwrap();
    let source = updated.source(&heads).unwrap();
    assert_eq!(source.fingerprint.sha256, journal.after.sha256);
    source.fingerprint.check(&pool_path, &mut source.open().unwrap(), true).unwrap();
}

#[test]
fn added_and_missing_sources_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    let (folder, _) = install(dir.path());
    std::fs::remove_file(folder.join("textures").join("props.ttpf")).unwrap();
    std::fs::write(folder.join("textures").join("extra.ttpf"), pool(&[(64, 64, 28, 7, 0x4444)])).unwrap();
    let (catalog, report) = reconcile::open_folder(&folder.join(SAVED), &folder, &Cancel::new()).unwrap();
    assert_eq!((report.count(SourceState::Missing), report.count(SourceState::Added), report.count(SourceState::Unchanged)), (1, 1, 2));
    let added = report.sources.iter().find(|s| s.state == SourceState::Added).unwrap();
    let id = reconcile::next_source_id(&catalog, &[]);
    let refresh = reconcile::reindex(&catalog, added, &id, false, None, &Cancel::new()).unwrap();
    let updated = reconcile::apply(&catalog, &[refresh]).unwrap();
    assert_eq!(updated.sources.len(), 4, "missing sources stay listed");
    assert_eq!(updated.find(None, None, None, Some("4444"), None).unwrap().len(), 1);
}

/// Writes an edited copy of the archive's first texture. The writer needs
/// the edit to recompress to the original segment size, which noise does.
fn write_rpf_edit(root: &Path, catalog: &Catalog) -> vicemodvi_core::rpf_copy::RpfCopyResult {
    let texture = catalog.assets.iter().find(|a| a.kind == "texture").unwrap().clone();
    let (original, _) = xbox_assets::read_texture(catalog, &texture, &Cancel::none()).unwrap();
    for attempt in 0..64usize {
        let mut edited = original.clone();
        // Swap two 8-byte BC1 blocks.
        let (a, b) = (148 + attempt * 8, 148 + (attempt + 5) * 8);
        for i in 0..8 {
            edited.swap(a + i, b + i);
        }
        if edited == original {
            continue;
        }
        let output = root.join(format!("edit-{attempt}.rpf"));
        match rpf_copy::copy(catalog, &texture, &edited, &output, false, &Cancel::none()) {
            Ok(result) if result.rewritten_segments > 0 => {
                std::fs::rename(&output, root.join("edited.rpf")).unwrap();
                return result;
            }
            Ok(_) | Err(Error::NotSupported(_)) => {}
            Err(error) => panic!("{error}"),
        }
    }
    panic!("no edit fit the original packed size");
}

#[test]
fn rpf_journal_reads_only_the_changed_dictionary() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("game");
    std::fs::create_dir_all(&folder).unwrap();
    let rpf = folder.join("big.rpf");
    // Pad the archive so that reading it in full is clearly measurable.
    let mut bytes = noisy_archive();
    bytes.resize(bytes.len() + 32 * 1024 * 1024, 0);
    std::fs::write(&rpf, &bytes).unwrap();
    let mut catalog = xbox_assets::build(std::slice::from_ref(&rpf), BuildOptions::default(), &Cancel::none()).unwrap();
    catalog.save(&folder.join(SAVED), false).unwrap();

    let result = write_rpf_edit(dir.path(), &catalog);
    let store = JournalStore::at(&dir.path().join("journals"));
    store.record(&result.journal).unwrap();
    std::fs::copy(dir.path().join("edited.rpf"), &rpf).unwrap();

    let (catalog, report) = reconcile::open_folder(&folder.join(SAVED), &folder, &Cancel::new()).unwrap();
    let check = report.pending().next().unwrap().clone();
    // The edit misses every sampled block: only the modified time tells.
    assert_eq!(check.state, SourceState::Modified);

    // Without the journal the archive cannot be refreshed in place.
    let Partial::Unavailable(reason) = reconcile::refresh_partial(&catalog, &check, None, &Cancel::new()).unwrap() else { panic!() };
    assert!(reason.contains("Reindex this archive") && reason.contains("full verification"), "{reason}");

    let Partial::Ready(refresh) = reconcile::refresh_partial(&catalog, &check, Some(&store), &Cancel::new()).unwrap() else { panic!() };
    assert_eq!(refresh.method, RefreshMethod::Journal);
    let length = refresh.source.fingerprint.length;
    assert!(length > 32 * 1024 * 1024);
    // The changed dictionary, the scanner's 64 KiB read-ahead and the sampled
    // blocks; nothing that grows with the archive.
    assert!(refresh.bytes_read < 1024 * 1024 && refresh.bytes_read < length / 100, "read {} of {length} bytes", refresh.bytes_read);
    assert_eq!(refresh.source.fingerprint.sha256, result.copy_sha256);
    let updated = reconcile::apply(&catalog, &[*refresh]).unwrap();
    let texture = updated.assets.iter().find(|a| a.kind == "texture").unwrap();
    let (actual, _) = xbox_assets::read_texture(&updated, texture, &Cancel::none()).unwrap();
    let fresh = xbox_assets::build(std::slice::from_ref(&rpf), BuildOptions::default(), &Cancel::none()).unwrap();
    assert_eq!(updated.assets, fresh.assets, "the partial refresh matches a full rescan");
    let (expected, _) = xbox_assets::read_texture(&fresh, &fresh.assets[1], &Cancel::none()).unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn canceled_reindex_publishes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("game");
    std::fs::create_dir_all(&folder).unwrap();
    let rpf = folder.join("archive.rpf");
    std::fs::write(&rpf, archive()).unwrap();
    let catalog = xbox_assets::build(std::slice::from_ref(&rpf), BuildOptions::default(), &Cancel::none()).unwrap();
    // An external edit outside the sampled blocks with a new modified time.
    let mut bytes = std::fs::read(&rpf).unwrap();
    bytes.extend_from_slice(&[0u8; 16]);
    std::fs::write(&rpf, &bytes).unwrap();
    let check = reconcile::check_source(&catalog.sources[0]);
    assert_eq!(check.state, SourceState::Changed);
    let cancel = Cancel::new();
    cancel.cancel();
    let result = reconcile::reindex(&catalog, &check, &catalog.sources[0].id, false, None, &cancel);
    assert!(matches!(result, Err(Error::Cancelled)));
    let refresh = reconcile::reindex(&catalog, &check, &catalog.sources[0].id, false, None, &Cancel::new()).unwrap();
    assert_eq!(refresh.method, RefreshMethod::Reindex);
    assert_eq!(refresh.bytes_read, bytes.len() as i64);
}
