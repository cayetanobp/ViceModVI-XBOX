use super::*;
use vicemodvi_core::{native::slots::joaat, Fingerprint, Material, Mesh, Source, TextureRef};
use vicemodvi_core::xbox_assets::BuildOptions;

fn texture_reference(parameter: &str, key: u64) -> TextureRef {
    TextureRef {
        parameter_hash: joaat(parameter),
        texture_index: (key - 1) as i32,
        system_offset: 0,
        asset_descriptor_offset: 0,
        opaque_id64: key,
        opaque_id32: 0,
        tag: 6,
    }
}

fn decoded_view(ctx: &egui::Context, index: usize, asset: &Asset) -> TextureView {
    let result = TexturePreview {
        info: None,
        original: Some(Pixels { width: 1, height: 1, bgra32: vec![15, 20, 25, 0] }),
        replacement: None,
        confirmed: false,
        details: String::new(),
        edit_details: String::new(),
    };
    TextureView::Ready(Box::new(Workbench::build_preview(ctx, index, asset, result, false, false)))
}

#[test]
fn selecting_a_technical_map_applies_it_to_the_mesh() {
    const DIFFUSE: usize = 1;
    const NORMAL: usize = 2;
    let ctx = egui::Context::default();
    let mut app = Workbench::new(&eframe::CreationContext::_new_kittest(ctx.clone()), None);
    let entry = Asset::new("overlay".into(), "0", "model", "Overlay".into(), "synthetic", "test");
    let mut diffuse = Asset::new("diffuse".into(), "0", "texture", "Diffuse".into(), "synthetic", "test");
    let mut normal = Asset::new("normal".into(), "0", "texture", "Normal".into(), "synthetic", "test");
    diffuse.native_key = xbox_assets::key(Some(1));
    normal.native_key = xbox_assets::key(Some(2));
    let mut catalog = Catalog::new();
    catalog.sources.push(Source {
        id: "0".into(),
        path: "synthetic.rpf".into(),
        format: "rpf9".into(),
        fingerprint: Fingerprint {
            length: 0,
            sha256: String::new(),
            samples_sha256: String::new(),
            last_write_utc: Default::default(),
        },
    });
    catalog.assets.extend([entry, diffuse.clone(), normal.clone()]);

    let mesh = Mesh {
        name: "Triangle".into(),
        positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
        indices: vec![0, 1, 2],
        tex_coords: Some(vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]]),
        vertex_colors: None,
        shader_index: Some(0),
    };
    let mut model = Model::new("Overlay".into(), vec![mesh], [0.0; 3], [1.0, 1.0, 0.0]);
    model.materials = Some(vec![Material {
        shader_index: 0,
        shader_hash: 0,
        preset_hash: 0,
        textures: vec![texture_reference("diffusetex", 1), texture_reference("bumptex", 2)],
        render_bucket: None,
        render_bucket_mask: None,
    }]);
    let maps = texture_links::resolve_material_maps(&catalog, &TextureIndex::new(&catalog), &catalog.assets[0], &model).unwrap();
    app.catalog = Some(Arc::new(catalog));
    app.texture_views.insert(DIFFUSE, decoded_view(&ctx, DIFFUSE, &diffuse));
    app.model_loaded(0, model, maps);
    assert_eq!(app.mesh_surface(), (Surface::Texture, Some(DIFFUSE)));

    app.texture_views.insert(NORMAL, decoded_view(&ctx, NORMAL, &normal));
    app.select_map(Some(MapChoice { reference: 1, candidate: Some(0) }));
    assert_eq!(app.inspected_preview().map(|preview| preview.asset), Some(NORMAL));
    assert_eq!(app.mesh_surface(), (Surface::DebugTexture, Some(NORMAL)));

    app.select_map(None);
    assert_eq!(app.inspected_preview().map(|preview| preview.asset), Some(DIFFUSE));
    assert_eq!(app.mesh_surface(), (Surface::Texture, Some(DIFFUSE)));
}

#[path = "../../../vicemodvi-core/tests/support/mod.rs"]
mod support;

/// Polls the background refresh until it finishes.
fn wait_for_refresh(app: &mut Workbench) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while app.refresh.is_some() {
        assert!(std::time::Instant::now() < deadline, "the refresh did not finish");
        std::thread::yield_now();
        app.poll_refresh();
    }
}

#[test]
fn reopened_folder_refreshes_a_changed_pool_in_the_background() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("game");
    std::fs::create_dir(&folder).unwrap();
    let heads = folder.join("heads.ttpf");
    std::fs::write(&heads, support::pool(&[(64, 64, 28, 7, 0x1111)])).unwrap();
    std::fs::write(folder.join("props.ttpf"), support::pool(&[(64, 64, 28, 7, 0x2222)])).unwrap();
    let saved = folder.join("vicemodvi-catalog.json");
    let files = xbox_assets::source_files(&folder).unwrap();
    xbox_assets::build(&files, BuildOptions::default(), &Cancel::none()).unwrap().save(&saved, false).unwrap();
    std::fs::write(&heads, support::pool(&[(64, 64, 28, 7, 0x1111), (64, 64, 28, 7, 0x3333)])).unwrap();

    let ctx = egui::Context::default();
    let mut app = Workbench::new(&eframe::CreationContext::_new_kittest(ctx.clone()), None);
    let (catalog, report) = reconcile::open_folder(&saved, &folder, &Cancel::new()).unwrap();
    let heads_id = catalog.sources.iter().find(|s| s.path.ends_with("heads.ttpf")).unwrap().id.clone();
    app.finish(Done::Reconciled { catalog, folder: folder.clone(), saved: saved.clone(), report });
    assert!(app.show_sources);
    assert_eq!(app.pending_state(&heads_id), Some(reconcile::SourceState::Changed));
    let waiting = app.catalog.as_ref().unwrap().assets.iter().position(|a| a.source_id == heads_id).unwrap();
    app.load_asset(Some(waiting));
    assert!(app.model_error.as_deref().unwrap().contains("waits"), "entries of a changed source are not read");
    assert!(app.texture_views.is_empty());

    wait_for_refresh(&mut app);
    assert_eq!(app.pending_state(&heads_id), None, "{}", app.status);
    assert!(app.status.contains("Catalog saved"), "{}", app.status);
    let catalog = app.catalog.clone().unwrap();
    assert_eq!(catalog.find(None, None, None, Some("3333"), None).unwrap().len(), 1);
    assert_eq!(Catalog::load(&saved).unwrap().assets, catalog.assets);
    assert_eq!(app.selected_asset.map(|a| catalog.assets[a].id.clone()), Some(format!("{heads_id}:ttpf:0")), "selection kept by id");

    // A canceled refresh publishes nothing, even with finished sources.
    std::fs::write(&heads, support::pool(&[(64, 64, 28, 7, 0x4444)])).unwrap();
    let before = Catalog::load(&saved).unwrap().assets;
    let check = reconcile::check_source(catalog.source(&heads_id).unwrap());
    let finished = reconcile::reindex(&catalog, &check, &heads_id, false, None, &Cancel::new()).unwrap();
    app.refresh = Some(sources::RefreshJob::for_test(&ctx, move |cancel| {
        let _done = sources::Outcome::Ready(Box::new(finished));
        while !cancel.is_cancelled() {
            std::thread::yield_now();
        }
        Err(Error::Cancelled)
    }));
    app.refresh.as_ref().unwrap().cancel();
    wait_for_refresh(&mut app);
    assert!(app.status.contains("canceled"), "{}", app.status);
    assert_eq!(app.catalog.as_ref().unwrap().assets, catalog.assets);
    assert_eq!(Catalog::load(&saved).unwrap().assets, before);
}
