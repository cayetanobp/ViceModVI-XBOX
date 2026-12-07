//! Reconciling a reopened folder with its saved catalog: the source report,
//! background refreshes of individual sources and the "Catalog sources"
//! window.
//!
//! A refresh job runs one request over one or more sources. Its result is
//! applied only when the whole job succeeds: a canceled or failed job leaves
//! both the catalog in memory and `vicemodvi-catalog.json` unchanged.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use eframe::egui::{self, Color32, RichText};
use vicemodvi_core::{
    catalog::group_digits,
    journal::JournalStore,
    reconcile::{self, Partial, Reconciliation, RefreshMethod, SourceCheck, SourceRefresh, SourceState, Verification},
    Catalog, Error, IndexProgress, Result,
};

use super::{inform, Workbench};
use crate::{
    jobs::{Job, Poll},
    theme,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Request {
    /// Refresh from the least data the format allows.
    Partial,
    /// Hash the whole source.
    Verify,
    /// Index the source again.
    Reindex,
}

pub(super) enum Outcome {
    Ready(Box<SourceRefresh>),
    Unavailable { path: String, reason: String },
    Differs { path: String, detail: String },
}

pub(super) struct RefreshJob {
    job: Job<Result<Vec<Outcome>>>,
    label: String,
    pub(super) progress: Arc<Mutex<Option<(PathBuf, IndexProgress)>>>,
}

impl RefreshJob {
    pub(super) fn cancel(&self) {
        self.job.cancel.cancel();
    }
}

/// The report of the last folder check and what happened since.
pub(super) struct ReconcileState {
    saved: PathBuf,
    report: Reconciliation,
    /// Source id to the state of a source whose entries cannot be read yet.
    pending: HashMap<String, SourceState>,
    /// Path to the outcome of the last refresh or verification.
    notes: HashMap<String, String>,
    /// Path to why only a reindex can refresh the source.
    unavailable: HashMap<String, String>,
}

impl ReconcileState {
    pub(super) fn new(saved: PathBuf, report: Reconciliation) -> Self {
        let mut state = Self { saved, report, pending: HashMap::new(), notes: HashMap::new(), unavailable: HashMap::new() };
        state.rebuild();
        state
    }

    fn rebuild(&mut self) {
        self.pending = self
            .report
            .sources
            .iter()
            .filter(|s| !s.state.is_usable())
            .filter_map(|s| Some((s.source_id.clone()?, s.state)))
            .collect();
    }

    fn replace_check(&mut self, check: SourceCheck) {
        match self.report.sources.iter_mut().find(|s| s.path.eq_ignore_ascii_case(&check.path)) {
            Some(slot) => *slot = check,
            None => self.report.sources.push(check),
        }
    }

    fn summary(&self) -> String {
        let attention = self.report.pending().count();
        if attention == 0 {
            "Catalog sources: all unchanged".into()
        } else {
            format!("Catalog sources: {attention} need attention")
        }
    }
}

fn file_name(path: &str) -> String {
    Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.to_string())
}

fn describe(refresh: &SourceRefresh) -> String {
    format!(
        "{} · {} bytes read · {} entries, {} changed, {} removed. {}",
        refresh.method.label(),
        group_digits(refresh.bytes_read),
        group_digits(refresh.entries as i64),
        group_digits(refresh.changed_entries.len() as i64),
        group_digits(refresh.removed_entries.len() as i64),
        refresh.detail
    )
}

fn state_color(state: SourceState) -> Color32 {
    match state {
        SourceState::Unchanged => theme::MUTED,
        SourceState::Modified | SourceState::Added => theme::LINK,
        SourceState::Changed | SourceState::Missing => Color32::from_rgb(0xA3, 0x3A, 0x1F),
    }
}

impl Workbench {
    /// The state of a source whose entries are waiting for validation.
    pub(super) fn pending_state(&self, source_id: &str) -> Option<SourceState> {
        self.sources.as_ref()?.pending.get(source_id).copied()
    }

    /// Called after a folder with a saved catalog opened. Changed sources are
    /// refreshed in the background; the rest stays available meanwhile.
    pub(super) fn reconciled(&mut self, saved: PathBuf, report: Reconciliation) {
        let summary = report.summary();
        let changed: Vec<SourceCheck> =
            report.sources.iter().filter(|s| matches!(s.state, SourceState::Changed | SourceState::Modified)).cloned().collect();
        let clean = report.is_clean();
        self.sources = Some(ReconcileState::new(saved, report));
        self.show_sources = !clean;
        self.status = if clean { format!("Reused the saved catalog. {summary}") } else { summary };
        if !changed.is_empty() {
            self.start_refresh(Request::Partial, changed);
        }
    }

    pub(super) fn start_refresh(&mut self, request: Request, checks: Vec<SourceCheck>) {
        let Some(catalog) = self.catalog.clone() else { return };
        if self.refresh.is_some() || checks.is_empty() {
            return;
        }
        let mut taken = Vec::new();
        let work: Vec<(SourceCheck, String)> = checks
            .into_iter()
            .map(|check| {
                let id = check.source_id.clone().unwrap_or_else(|| {
                    let id = reconcile::next_source_id(&catalog, &taken);
                    taken.push(id.clone());
                    id
                });
                (check, id)
            })
            .collect();
        let names: Vec<String> = work.iter().map(|(c, _)| c.file_name()).collect();
        let label = match request {
            Request::Partial => format!("Refreshing {}", names.join(", ")),
            Request::Verify => format!("Verifying {}", names.join(", ")),
            Request::Reindex => format!("Reindexing {}", names.join(", ")),
        };
        let progress = Arc::new(Mutex::new(None::<(PathBuf, IndexProgress)>));
        let shared = progress.clone();
        let repaint = self.ctx.clone();
        let job = Job::spawn(&self.ctx, move |cancel| {
            let report = |path: &Path, entry: &IndexProgress| {
                if let Ok(mut slot) = shared.lock() {
                    *slot = Some((path.to_path_buf(), entry.clone()));
                }
                repaint.request_repaint();
            };
            let journals = JournalStore::local();
            let mut outcomes = Vec::new();
            for (check, id) in &work {
                cancel.check()?;
                let path = check.path.clone();
                report(Path::new(&path), &IndexProgress::new(&label_for(request), 0, check.length.unwrap_or(0), "bytes"));
                let outcome = match request {
                    Request::Partial => match reconcile::refresh_partial(&catalog, check, journals.as_ref(), cancel)? {
                        Partial::Ready(refresh) => Outcome::Ready(refresh),
                        Partial::Unavailable(reason) => Outcome::Unavailable { path, reason },
                    },
                    Request::Verify => {
                        let total = check.length.unwrap_or(0);
                        let hashed = |bytes: i64| report(Path::new(&check.path), &IndexProgress::new("Verifying full SHA-256", bytes, total, "bytes"));
                        match reconcile::verify(&catalog, check, Some(&hashed), cancel)? {
                            Verification::Matches(refresh) => Outcome::Ready(refresh),
                            Verification::Differs { detail, .. } => Outcome::Differs { path, detail },
                        }
                    }
                    Request::Reindex => Outcome::Ready(Box::new(reconcile::reindex(&catalog, check, id, true, Some(&report), cancel)?)),
                };
                outcomes.push(outcome);
            }
            Ok(outcomes)
        });
        self.status = format!("{label}…");
        self.refresh = Some(RefreshJob { job, label, progress });
    }

    pub(super) fn poll_refresh(&mut self) {
        let Some(refresh) = &self.refresh else { return };
        let outcome = match refresh.job.poll() {
            Poll::Pending => return,
            Poll::Failed => Err(Error::io("The refresh stopped unexpectedly.")),
            Poll::Done(result) => result,
        };
        let label = refresh.label.clone();
        self.refresh = None;
        match outcome {
            Ok(outcomes) => self.finish_refresh(outcomes),
            Err(Error::Cancelled) => self.status = format!("{label}: canceled. The catalog is unchanged."),
            Err(error) => {
                self.status = format!("{label}: {error} The catalog is unchanged.");
                inform("Catalog refresh failed", &format!("{label}\n\n{error}\n\nThe catalog was not changed."));
            }
        }
    }

    fn finish_refresh(&mut self, outcomes: Vec<Outcome>) {
        let (Some(catalog), Some(state)) = (self.catalog.clone(), self.sources.as_mut()) else { return };
        let mut refreshes = Vec::new();
        let mut messages = Vec::new();
        for outcome in outcomes {
            match outcome {
                Outcome::Ready(refresh) => refreshes.push(*refresh),
                Outcome::Unavailable { path, reason } => {
                    messages.push(format!("{}: only a reindex can refresh it.", file_name(&path)));
                    state.unavailable.insert(path, reason);
                }
                Outcome::Differs { path, detail } => {
                    messages.push(format!("{}: {detail}", file_name(&path)));
                    if let Some(check) = state.report.sources.iter_mut().find(|s| s.path == path) {
                        check.state = SourceState::Changed;
                        check.detail = detail.clone();
                    }
                    state.notes.insert(path, detail);
                }
            }
        }
        if refreshes.is_empty() {
            state.rebuild();
            self.status = messages.join(" ");
            return;
        }
        let updated = match reconcile::apply(&catalog, &refreshes) {
            Ok(updated) => updated,
            Err(error) => {
                self.status = format!("The refreshed entries failed validation: {error} The catalog is unchanged.");
                return;
            }
        };
        for refresh in &refreshes {
            let path = refresh.source.path.clone();
            state.unavailable.remove(&path);
            state.notes.insert(path, describe(refresh));
            if let Ok(source) = updated.source(&refresh.source.id) {
                state.replace_check(reconcile::check_source(source));
            }
            messages.push(format!("{}: {}.", file_name(&refresh.source.path), refresh.method.label()));
        }
        state.rebuild();
        let mut saved = updated.clone();
        match saved.save(&state.saved, true) {
            Ok(()) => messages.push("Catalog saved.".into()),
            Err(error) => messages.push(format!("The refreshed catalog is in use but could not be saved: {error}")),
        }
        self.status = messages.join(" ");
        self.replace_catalog(updated, &refreshes);
    }

    /// Swaps in a refreshed catalog and keeps the view: scope, filters and
    /// selection by entry id. Previews and the open model reload, so links to
    /// refreshed textures resolve again.
    fn replace_catalog(&mut self, catalog: Catalog, refreshes: &[SourceRefresh]) {
        let Some(old) = self.catalog.clone() else { return };
        let selected_id = self.selected_asset.map(|a| old.assets[a].id.clone());
        let selection: Vec<String> = self.selected.iter().map(|&a| old.assets[a].id.clone()).collect();
        let scope = self.scope.and_then(|node| self.tree.as_ref()?.find(node)).map(|node| node.path.clone());
        // A verified source kept its bytes, so its staged edits stay valid.
        // Edits on a source whose content changed are discarded.
        let rebuilt: HashSet<&str> = refreshes.iter().filter(|r| r.method != RefreshMethod::Verified).map(|r| r.source.id.as_str()).collect();
        for refresh in refreshes.iter().filter(|r| r.method == RefreshMethod::Verified) {
            let _ = self.project.rebase_source(&catalog, &refresh.source.id);
        }
        let mut dropped = 0;
        self.project.replacements.retain(|r| {
            let keep = old.get(&r.target.asset_id).map_or(true, |a| !rebuilt.contains(a.source_id.as_str()));
            dropped += usize::from(!keep);
            keep
        });
        if let Some((_, job)) = self.model_job.take() {
            job.cancel.cancel();
        }
        for view in self.texture_views.values() {
            view.cancel();
        }
        self.texture_views.clear();
        self.model = None;

        let (tree, rows) = crate::browse::build(&catalog, self.folder.as_deref());
        self.index = Some(Arc::new(vicemodvi_core::texture_links::TextureIndex::new(&catalog)));
        self.catalog = Some(Arc::new(catalog));
        self.rows = rows;
        let root = tree.root.id;
        let node = scope.and_then(|path| find_node(&tree.root, &path)).unwrap_or(root);
        self.tree = Some(tree);
        self.set_scope(node);
        self.refilter();
        let catalog = self.catalog.clone();
        let position = |id: &String| catalog.as_ref().and_then(|c| c.position(id));
        self.selected = selection.iter().filter_map(position).collect();
        self.anchor = None;
        let selected = selected_id.as_ref().and_then(position);
        self.selected_asset = None;
        self.load_asset(selected);
        if dropped > 0 {
            self.status.push_str(&format!(" {dropped} staged edits on refreshed sources were discarded."));
        }
    }

    /// The "Catalog sources" window: the folder check, per-source actions
    /// and the running refresh.
    pub(super) fn sources_window(&mut self, ctx: &egui::Context) {
        if !self.show_sources {
            return;
        }
        let Some(state) = &self.sources else { return };
        let mut open = true;
        let mut action: Option<(Request, SourceCheck)> = None;
        let mut reindex_all = false;
        let mut cancel = false;
        let running = self.refresh.as_ref().map(|r| (r.label.clone(), r.progress.lock().ok().and_then(|p| p.clone())));
        egui::Window::new("Catalog sources").open(&mut open).default_width(560.0).max_height(520.0).show(ctx, |ui| {
            ui.label(RichText::new(state.report.summary()).color(theme::MUTED));
            ui.label(
                RichText::new(format!("Saved catalog: {}", state.saved.display())).size(11.0).color(theme::MUTED),
            );
            if let Some((label, entry)) = &running {
                ui.separator();
                ui.horizontal(|ui| {
                    let bar = match entry {
                        Some((_, e)) if e.total > 0 => egui::ProgressBar::new((e.completed as f32 / e.total as f32).clamp(0.0, 1.0)),
                        _ => egui::ProgressBar::new(0.0).animate(true),
                    };
                    ui.add(bar.desired_width(200.0));
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
                let phase = entry.as_ref().map(|(_, e)| e.phase.clone()).unwrap_or_default();
                ui.label(RichText::new(format!("{label} · {phase}")).size(12.0));
                ui.label(RichText::new("Entries of other sources stay available. Canceling leaves the catalog unchanged.").size(11.0).color(theme::MUTED));
            }
            ui.separator();
            let idle = running.is_none();
            let needs_reindex: Vec<SourceCheck> = state
                .report
                .sources
                .iter()
                .filter(|s| s.state == SourceState::Added || state.unavailable.contains_key(&s.path))
                .cloned()
                .collect();
            if needs_reindex.len() > 1 && ui.add_enabled(idle, egui::Button::new(format!("Reindex {} sources", needs_reindex.len()))).clicked() {
                reindex_all = true;
            }
            egui::ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
                let mut shown = 0;
                for check in state.report.pending() {
                    shown += 1;
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(check.file_name()).strong());
                        ui.label(RichText::new(check.state.label()).color(state_color(check.state)));
                    });
                    ui.label(RichText::new(&check.path).size(11.0).color(theme::MUTED));
                    ui.label(RichText::new(&check.detail).size(12.0));
                    if let Some(reason) = state.unavailable.get(&check.path) {
                        ui.label(RichText::new(reason).size(12.0).color(theme::LINK));
                    }
                    if let Some(note) = state.notes.get(&check.path) {
                        ui.label(RichText::new(note).size(12.0).color(theme::MUTED));
                    }
                    ui.horizontal(|ui| {
                        let cataloged = check.source_id.is_some() && check.state != SourceState::Missing;
                        if cataloged && check.state == SourceState::Changed && !state.unavailable.contains_key(&check.path)
                            && ui.add_enabled(idle, egui::Button::new("Refresh")).on_hover_text("Read only what this format allows").clicked()
                        {
                            action = Some((Request::Partial, check.clone()));
                        }
                        if cataloged
                            && ui
                                .add_enabled(idle, egui::Button::new("Verify full SHA-256"))
                                .on_hover_text("Read every byte of this source and compare it with the catalog")
                                .clicked()
                        {
                            action = Some((Request::Verify, check.clone()));
                        }
                        let reindexable = check.state == SourceState::Added || (cataloged && check.state != SourceState::Unchanged);
                        let label = if check.state == SourceState::Added { "Index" } else { "Reindex" };
                        if reindexable
                            && ui.add_enabled(idle, egui::Button::new(label)).on_hover_text("Scan this source again. Other sources are not read.").clicked()
                        {
                            action = Some((Request::Reindex, check.clone()));
                        }
                    });
                    ui.separator();
                }
                if shown == 0 {
                    ui.label("Every source matches the saved catalog.");
                }
                ui.collapsing("Unchanged sources", |ui| {
                    for check in state.report.sources.iter().filter(|s| s.state == SourceState::Unchanged) {
                        ui.horizontal(|ui| {
                            ui.label(check.file_name()).on_hover_text(&check.path);
                            if let Some(note) = state.notes.get(&check.path) {
                                ui.label(RichText::new(note).size(11.0).color(theme::MUTED));
                            }
                            if ui.add_enabled(idle, egui::Button::new("Verify")).on_hover_text("Read every byte and compare the full SHA-256").clicked() {
                                action = Some((Request::Verify, check.clone()));
                            }
                        });
                    }
                });
            });
        });
        self.show_sources = open;
        if cancel {
            if let Some(refresh) = &self.refresh {
                refresh.cancel();
            }
        }
        if reindex_all {
            let checks: Vec<SourceCheck> = self
                .sources
                .as_ref()
                .map(|s| s.report.sources.iter().filter(|c| c.state == SourceState::Added || s.unavailable.contains_key(&c.path)).cloned().collect())
                .unwrap_or_default();
            self.start_refresh(Request::Reindex, checks);
        } else if let Some((request, check)) = action {
            self.start_refresh(request, vec![check]);
        }
    }

    /// Status bar control that opens the window.
    pub(super) fn sources_button(&mut self, ui: &mut egui::Ui) {
        let Some(state) = &self.sources else { return };
        let text = state.summary();
        if ui.link(text).clicked() {
            self.show_sources = !self.show_sources;
        }
    }
}

fn label_for(request: Request) -> String {
    match request {
        Request::Partial => "Refreshing changed entries".into(),
        Request::Verify => "Verifying full SHA-256".into(),
        Request::Reindex => "Reindexing".into(),
    }
}

fn find_node(node: &crate::browse::Node, path: &str) -> Option<usize> {
    if node.path == path {
        return Some(node.id);
    }
    node.children.iter().find_map(|child| find_node(child, path))
}

#[cfg(test)]
impl RefreshJob {
    /// A job that runs `work` in place of a refresh.
    pub(super) fn for_test(ctx: &egui::Context, work: impl FnOnce(&vicemodvi_core::Cancel) -> Result<Vec<Outcome>> + Send + 'static) -> Self {
        Self { job: Job::spawn(ctx, work), label: "Test refresh".into(), progress: Arc::default() }
    }
}
