//! A project opened without a window for the `openidea-code` command: its documents, index and
//! language servers, set up as the desktop host sets up a window's project (see
//! [`crate::setup`]) minus what needs the IDE (version control, run targets, plugins, Local
//! History). Naming the folder on the command line is the user's decision to work in it: the
//! project is trusted for this process.

mod backend;
mod servers;

use crate::project::Project;
use crate::setup::{self, LspObserver, MemberExcludes, SyntaxObserver};
use ide_core::{CancellationToken, IdeError, IdeResult, NullSink, RequestId, SharedSink};
use ide_index::ProjectIndex;
use ide_language::{FileTypes, LanguageRegistry, Syntax, SyntaxCache};
use ide_lsp::LspManager;
use ide_syntax::StructureService;
use ide_vfs::Watcher;
use ide_workspace::{Documents, FileMoves, SettingsStore, SourceFolder};
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Where the command keeps its settings and data: `~/.openidea` (`config`, `data`), shared with
/// `openidea-server`, so the language servers and tools it installed are found.
#[derive(Clone, Debug)]
pub struct Home {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
}

impl Home {
    pub fn new(base: &Path) -> IdeResult<Self> {
        let home = Self { config_dir: base.join("config"), data_dir: base.join("data") };
        for dir in [&home.config_dir, &home.data_dir] {
            std::fs::create_dir_all(dir)
                .map_err(|e| IdeError::internal(format!("cannot create {}: {e}", dir.display())))?;
        }
        Ok(home)
    }
}

/// The parts of a headless project its [`Backend`](crate::Backend) answers from.
pub struct Headless {
    root: PathBuf,
    home: Home,
    settings: Arc<SettingsStore>,
    languages: Arc<LanguageRegistry>,
    documents: Arc<Documents>,
    lsp: Arc<LspManager>,
    index: Arc<ProjectIndex>,
    syntax: Arc<Syntax>,
    syntax_cache: Arc<SyntaxCache>,
    structure: Arc<StructureService>,
    detected_roots: Arc<RwLock<Vec<SourceFolder>>>,
    external_roots: Arc<RwLock<Vec<SourceFolder>>>,
    member_excludes: MemberExcludes,
    build_cache: PathBuf,
    sink: SharedSink,
    requests: Mutex<HashMap<RequestId, CancellationToken>>,
    moves: FileMoves,
    watcher: Mutex<Option<Watcher>>,
}

/// A project opened by [`open`]; [`Opened::close`] stops its language servers.
pub struct Opened {
    pub project: Arc<Project>,
    headless: Arc<Headless>,
}

impl Opened {
    pub fn root(&self) -> &Path {
        &self.project.root
    }

    /// Stops watching and shuts the language servers down.
    pub async fn close(self) {
        self.headless.watcher.lock().take();
        self.headless.lsp.shutdown_all().await;
    }
}

/// Opens the project at `root`. With `watch`, changes made by other programs reach its
/// documents, index and language servers (a daemon); without, a call sees the files as they are
/// when it starts.
pub fn open(home: &Home, root: &Path, languages: &LanguageRegistry, watch: bool) -> IdeResult<Opened> {
    let root = dunce::canonicalize(root)?;
    if !root.is_dir() {
        return Err(IdeError::invalid(format!("{} is not a directory", root.display())));
    }
    let sink: SharedSink = Arc::new(NullSink);
    let settings = SettingsStore::load(&home.config_dir, Some(&root));
    let effective = settings.effective();
    let key = setup::project_key(&root);
    let build_cache = home.data_dir.join("cache").join(&key).join("build");
    let detected_roots = Arc::new(RwLock::new(ide_workspace::roots::detect(&root)));
    let member_excludes: MemberExcludes = Arc::new(RwLock::new(setup::member_excludes(&settings, &root)));
    let external_roots = Arc::new(RwLock::new(setup::external_maven_roots(&root, &effective, &build_cache, true)));
    let excludes = setup::exclude_globs(
        &root,
        &effective,
        &setup::with_external(&detected_roots.read(), &external_roots.read()),
        &member_excludes.read(),
    );
    let extra_roots = setup::content_roots(&effective, &root, &build_cache, true);

    let languages = Arc::new(languages.fork());
    languages.set_file_types(FileTypes::from_settings(&effective.files, Some(&root)));
    let documents = setup::documents(&sink, &languages, Some(&root));
    documents.set_file_defaults(ide_workspace::FileDefaults::from_settings(&effective, Some(&root)));
    let syntax = Arc::new(Syntax::new());
    let index = ProjectIndex::open(
        &root,
        &home.data_dir.join("index").join(&key),
        setup::index_roots(&root, extra_roots.clone(), &effective, &member_excludes.read()),
        excludes.clone(),
        languages.clone(),
        syntax.clone(),
        sink.clone(),
    )?;
    let settings = Arc::new(settings);
    let lsp = servers::language_servers(
        &root,
        home,
        &settings,
        &languages,
        &documents,
        &build_cache,
        extra_roots,
        &detected_roots,
        &sink,
    );
    let syntax_cache = Arc::new(SyntaxCache::new(syntax.clone()));
    documents.add_observer(Arc::new(SyntaxObserver(syntax_cache.clone())));
    documents.add_observer(Arc::new(LspObserver(lsp.clone())));
    let headless = Arc::new(Headless {
        structure: Arc::new(StructureService::new(syntax_cache.clone())),
        root: root.clone(),
        home: home.clone(),
        settings: settings.clone(),
        languages: languages.clone(),
        documents: documents.clone(),
        lsp: lsp.clone(),
        index: index.clone(),
        syntax,
        syntax_cache,
        detected_roots,
        external_roots,
        member_excludes,
        build_cache,
        sink,
        requests: Mutex::default(),
        moves: FileMoves::new(),
        watcher: Mutex::default(),
    });
    if watch {
        *headless.watcher.lock() = Some(start_watcher(&headless, excludes)?);
    }
    let project = Arc::new(Project { root, languages, settings, documents, index, lsp, backend: headless.clone() });
    Ok(Opened { project, headless })
}

/// Keeps the index, the open documents and the language servers up to date with the disk.
fn start_watcher(headless: &Arc<Headless>, excludes: Vec<String>) -> IdeResult<Watcher> {
    let weak = Arc::downgrade(headless);
    Watcher::start(
        &headless.root,
        excludes,
        headless.sink.clone(),
        Box::new(move |batch| {
            let Some(h) = weak.upgrade() else { return };
            let changed: Vec<PathBuf> = batch.created.iter().chain(&batch.modified).cloned().collect();
            let (ignored, ignored_gone): (Vec<PathBuf>, Vec<PathBuf>) =
                batch.ignored.iter().cloned().partition(|p| p.symlink_metadata().is_ok());
            h.index.ignore_rules_changed(&batch.ignore_rules);
            h.index.update(&[&changed[..], &ignored].concat(), &[&batch.removed[..], &ignored_gone].concat());
            h.lsp.project_files_changed(batch.created.iter().chain(&batch.removed));
            setup::watched_files_changed(&h.lsp, batch);
            h.documents.on_disk_changed(&[&changed[..], &ignored].concat());
            if let Some(scope) = &batch.rescan {
                h.documents.on_events_dropped(|path| scope.covers_file(path));
            }
            if batch.created.iter().chain(&batch.removed).any(|p| h.languages.is_framework_marker(p))
                || batch.modified.iter().any(|p| h.languages.is_content_marker(p))
            {
                h.documents.redetect_languages();
            }
            let touched: Vec<&Path> =
                changed.iter().chain(&batch.removed).filter_map(|p| p.strip_prefix(&h.root).ok()).collect();
            if touched.iter().copied().any(ide_workspace::roots::affects_roots) {
                let fresh = ide_workspace::roots::detect(&h.root);
                if *h.detected_roots.read() != fresh {
                    *h.detected_roots.write() = fresh;
                    let effective = h.settings.effective();
                    let members = h.member_excludes.read();
                    let excludes = setup::exclude_globs(
                        &h.root,
                        &effective,
                        &setup::with_external(&h.detected_roots.read(), &h.external_roots.read()),
                        &members,
                    );
                    h.index.set_scope(
                        setup::index_roots(
                            &h.root,
                            setup::content_roots(&effective, &h.root, &h.build_cache, true),
                            &effective,
                            &members,
                        ),
                        excludes.clone(),
                    );
                    if let Some(watcher) = h.watcher.lock().as_ref() {
                        watcher.set_excludes(&excludes);
                    }
                }
            }
        }),
    )
}

impl Headless {
    /// The exclusion globs below `dir` (the project folder or an attached project outside it).
    fn exclude_globs_in(&self, dir: &Path) -> Vec<String> {
        let effective = self.settings.effective();
        setup::root_globs(&effective, &self.member_excludes.read(), dir).unwrap_or_else(|| {
            setup::exclude_globs(
                &self.root,
                &effective,
                &setup::with_external(&self.detected_roots.read(), &self.external_roots.read()),
                &self.member_excludes.read(),
            )
        })
    }

    fn roots(&self) -> ide_workspace::ProjectRoots {
        let detected = setup::with_external(&self.detected_roots.read(), &self.external_roots.read());
        setup::linked_roots(&self.root, &self.settings.effective(), &detected)
    }

    fn begin_request(&self, request: RequestId) -> CancellationToken {
        let token = CancellationToken::new();
        self.requests.lock().insert(request, token.clone());
        token
    }

    fn end_request(&self, request: RequestId) {
        self.requests.lock().remove(&request);
    }
}
