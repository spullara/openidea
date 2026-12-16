//! How a project is set up, for the desktop host and the headless command alike: its
//! exclusions, content and index roots, the document observers of its language servers and
//! syntax trees, and the parts of the language servers' configuration that need no window.

use ide_core::{LanguageId, SharedSink};
use ide_language::{LanguageRegistry, SyntaxCache};
use ide_lsp::LspManager;
use ide_text::{AppliedChange, ByteEdit};
use ide_workspace::documents::DocumentObserver;
use ide_workspace::{DocumentInfo, Documents, ProjectRoots, SettingsStore, SourceFolder};
use parking_lot::RwLock;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub fn exclude_globs(
    root: &Path,
    settings: &ide_core::settings::Settings,
    detected: &[SourceFolder],
    members: &BTreeMap<PathBuf, Vec<String>>,
) -> Vec<String> {
    let mut globs = settings.file_excludes();
    globs.extend(agent_worktree_globs());
    globs.extend(linked_roots(root, settings, detected).excluded_globs());
    globs.extend(nested_member_globs(root, members));
    globs
}

/// [`Project::exclude_globs`] from its parts, for code that holds them without the project.
pub fn project_exclude_globs(
    root: &Path,
    settings: &ide_core::settings::Settings,
    detected: &[SourceFolder],
    external: &[SourceFolder],
    members: &BTreeMap<PathBuf, Vec<String>>,
) -> Vec<String> {
    exclude_globs(root, settings, &with_external(detected, external), members)
}

pub fn linked_roots(root: &Path, settings: &ide_core::settings::Settings, detected: &[SourceFolder]) -> ProjectRoots {
    let unlinked = ide_build::maven::UnlinkedProjects::load(root, &settings.languages.java.maven);
    let attached = attached_in_root(root, settings);
    let detected = detected
        .iter()
        .filter(|folder| !folder.detected_from.as_ref().is_some_and(|pom| unlinked.contains(pom)))
        .filter(|folder| {
            !(folder.is_detected_worktree()
                && attached.iter().any(|a| {
                    a == &folder.path || a.strip_prefix(&folder.path).is_some_and(|rest| rest.starts_with('/'))
                }))
        })
        .cloned()
        .collect();
    ProjectRoots::compute(detected, &settings.project_structure)
}

/// Project-relative paths of explicitly attached workspace projects or content roots inside `root`.
pub fn attached_in_root(root: &Path, settings: &ide_core::settings::Settings) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |p: &Path| {
        if p != root
            && let Ok(rel) = p.strip_prefix(root)
        {
            let rel = ide_workspace::roots::normalize(&rel.to_string_lossy());
            if !rel.is_empty() && !out.contains(&rel) {
                out.push(rel);
            }
        }
    };
    if let Ok(Some(ws)) = ide_workspace::workspace::Workspace::load(root)
        && !ws.is_container(root)
    {
        for p in &ws.projects {
            push(p);
        }
    }
    for raw in &settings.project_structure.content_roots {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let p = Path::new(trimmed);
        let abs = if p.is_absolute() { p.to_path_buf() } else { root.join(p) };
        push(&dunce::canonicalize(&abs).unwrap_or(abs));
    }
    out
}

/// The excluded folders of the workspace projects inside `root` (those its walk covers),
/// anchored at `root`.
pub fn nested_member_globs(root: &Path, members: &BTreeMap<PathBuf, Vec<String>>) -> Vec<String> {
    let mut out = Vec::new();
    for (dir, own) in members {
        if let Ok(rel) = dir.strip_prefix(root) {
            let rel = rel.to_string_lossy().replace('\\', "/");
            out.extend(own.iter().map(|g| format!("/{rel}{g}")));
        }
    }
    out
}

pub fn agent_worktree_globs() -> impl Iterator<Item = String> {
    AGENT_WORKTREE_DIRS.iter().map(|dir| format!("/{dir}"))
}

/// The exclude globs below the workspace project `dir`: the ignored names and "Exclude files"
/// patterns apply everywhere, excluded folders only in the project that marked them.
pub fn root_globs(
    settings: &ide_core::settings::Settings,
    members: &BTreeMap<PathBuf, Vec<String>>,
    dir: &Path,
) -> Option<Vec<String>> {
    let own = members.get(dir)?;
    let mut globs = settings.file_excludes();
    globs.extend(agent_worktree_globs());
    globs.extend(own.iter().cloned());
    Some(globs)
}

/// The excluded folders of the workspace's projects besides `root`, each from its own Project
/// Structure settings and build files (as when it is opened alone), relative to its folder.
pub fn member_excludes(settings: &SettingsStore, root: &Path) -> BTreeMap<PathBuf, Vec<String>> {
    let Ok(Some(workspace)) = ide_workspace::workspace::Workspace::load(root) else { return BTreeMap::new() };
    // A workspace folder is no project of its own: its excluded folders apply in every member.
    let shared = match workspace.is_container(root) {
        true => linked_roots(root, &settings.effective(), &[]).excluded_globs(),
        false => Vec::new(),
    };
    let mut reader = settings.reader();
    workspace
        .projects
        .into_iter()
        .filter(|p| p != root && p.is_dir())
        .map(|p| {
            let own = reader.effective(&p);
            let mut globs = shared.clone();
            globs.extend(linked_roots(&p, &own, &ide_workspace::roots::detect(&p)).excluded_globs());
            (p, globs)
        })
        .collect()
}

/// Workspace members in manifest order, or the attached projects outside the project and
/// those inside it that its walk skips as ignored (a git worktree under an ignored folder),
/// extra Project Structure directories, Gradle project folders outside the project, and
/// directories of Maven POMs linked from outside it and, when `trusted`, of the Maven reactor's
/// modules there (`build_cache` holds the Gradle and Maven sync results).
pub fn content_roots(
    settings: &ide_core::settings::Settings,
    root: &Path,
    build_cache: &Path,
    trusted: bool,
) -> Vec<PathBuf> {
    if let Ok(Some(workspace)) = ide_workspace::workspace::Workspace::load(root) {
        if workspace.is_container(root) {
            return workspace.projects;
        }
        let mut roots = workspace
            .projects
            .into_iter()
            .filter(|p| !p.starts_with(root) || ide_index::walk_skips(root, p))
            .collect::<Vec<_>>();
        for path in extra_content_roots(settings, root, build_cache, trusted) {
            if !roots.contains(&path) {
                roots.push(path);
            }
        }
        return roots;
    }
    extra_content_roots(settings, root, build_cache, trusted)
}

pub fn extra_content_roots(
    settings: &ide_core::settings::Settings,
    root: &Path,
    build_cache: &Path,
    trusted: bool,
) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let user = settings
        .project_structure
        .content_roots
        .iter()
        .chain(settings.project_structure.dependencies.iter())
        .map(|r| PathBuf::from(r.trim()));
    for p in user
        .chain(ide_build::gradle_external_roots(root, build_cache, &settings.languages.java.gradle))
        .chain(ide_build::maven_external_roots(root, build_cache, &settings.languages.java.maven, trusted))
    {
        if p.is_absolute() && p.is_dir() && !p.starts_with(root) && !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// Only explicit workspace containers exclude their root from indexed content.
pub fn index_roots(
    root: &Path,
    folders: Vec<PathBuf>,
    settings: &ide_core::settings::Settings,
    members: &BTreeMap<PathBuf, Vec<String>>,
) -> ide_index::IndexRoots {
    let container =
        ide_workspace::workspace::Workspace::load(root).ok().flatten().is_some_and(|w| w.is_container(root));
    let folders: Vec<PathBuf> = folders.into_iter().filter(|p| p != root).collect();
    let excludes = folders.iter().filter_map(|f| Some((f.clone(), root_globs(settings, members, f)?))).collect();
    ide_index::IndexRoots { include_root: !container, folders, excludes }
}

/// The content roots plus the projects attached inside this one. The index covers those
/// already, but each is a project of its own (a git worktree under the project, a nested
/// Cargo workspace), so its files get a language server rooted there, not at this root.
pub fn language_server_roots(root: &Path, mut roots: Vec<PathBuf>) -> Vec<PathBuf> {
    if let Ok(Some(workspace)) = ide_workspace::workspace::Workspace::load(root)
        && !workspace.is_container(root)
    {
        for path in workspace.projects {
            if path != root && path.starts_with(root) && !roots.contains(&path) {
                roots.push(path);
            }
        }
    }
    roots
}

/// The projects of the workspace window at `root`, whether it is a container or the opened
/// project with others attached; none for a single project.
pub fn workspace_projects(root: &Path) -> Vec<PathBuf> {
    match ide_workspace::workspace::Workspace::load(root) {
        Ok(Some(workspace)) if workspace.projects.len() >= 2 => workspace.projects,
        _ => Vec::new(),
    }
}

/// `detected` followed by the external roots it doesn't already have.
pub fn with_external(detected: &[SourceFolder], external: &[SourceFolder]) -> Vec<SourceFolder> {
    let mut out = detected.to_vec();
    out.extend(external.iter().filter(|e| !detected.iter().any(|d| d.path == e.path)).cloned());
    out
}

/// Roots detected in the Maven modules outside `root` that the project links (linked POMs and,
/// when trusted, `../` reactor modules), as IDEA gives such modules source folders of their own.
/// Paths are absolute in `normalize` form (`Users/me/svc/src/main/java`), the form the UI
/// compares; `detected_from` keeps the absolute POM path, like [`with_gradle_roots`] owners.
pub fn external_maven_roots(
    root: &Path,
    settings: &ide_core::settings::Settings,
    build_cache: &Path,
    trusted: bool,
) -> Vec<SourceFolder> {
    let mut out: Vec<SourceFolder> = Vec::new();
    for dir in ide_build::maven_external_roots(root, build_cache, &settings.languages.java.maven, trusted) {
        let dir = dunce::canonicalize(&dir).unwrap_or(dir);
        if dir.starts_with(root) || root.starts_with(&dir) {
            continue;
        }
        let base = dir.to_string_lossy().replace('\\', "/").trim_end_matches('/').to_owned();
        for folder in ide_workspace::roots::detect(&dir) {
            let abs = if folder.path.is_empty() { base.clone() } else { format!("{base}/{}", folder.path) };
            let path = ide_workspace::roots::normalize(&abs);
            if !out.iter().any(|o| o.path == path) {
                let detected_from = folder.detected_from.map(|from| format!("{base}/{from}"));
                out.push(SourceFolder { path, kind: folder.kind, detected_from });
            }
        }
    }
    out
}

pub fn project_key(root: &Path) -> String {
    // Stable FNV-1a directory name per project for caches.
    let s = root.to_string_lossy();
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

/// clangd reads the active CMake profile's `compile_commands.json`, as CLion's code insight follows
/// its profile switcher, instead of one it would find by itself in a parent folder or its `build/`
/// (another profile's, or a stale one). Left alone: an explicit `--compile-commands-dir`, a
/// `compile_commands.json` at the project root or a `.clangd` naming a `CompilationDatabase` (the
/// user chose), and a build directory not configured yet (clangd searches as usual meanwhile; the
/// window restarts it once the profile is configured).
pub fn configure_clangd_database(
    cfg: &mut ide_language::LanguageServerConfig,
    root: &Path,
    settings: &ide_core::settings::Settings,
) {
    if cfg.name != "clangd" || cfg.args.iter().any(|a| a.starts_with("--compile-commands-dir")) {
        return;
    }
    let chosen = root.join("compile_commands.json").is_file()
        || std::fs::read_to_string(root.join(".clangd")).is_ok_and(|t| t.contains("CompilationDatabase"));
    if chosen {
        return;
    }
    let Some(dir) = ide_run::cmake_active_build_dir(root, &settings.cmake, &settings.toolchains) else { return };
    if dir.join("compile_commands.json").is_file() {
        cfg.args.push(format!("--compile-commands-dir={}", dir.display()));
    }
}

/// Selects the same managed Vue executable for Volar and the vtsls companion plugin.
pub fn configure_vue_release(settings: &mut ide_core::settings::Settings, project_root: &Path, app_data: &Path) {
    let name = ide_tools::vue::SERVER;
    if settings.tool_path(name).is_some()
        || settings.language_servers.get(name).is_some_and(|entry| !entry.command.trim().is_empty())
    {
        return;
    }
    let release = ide_tools::vue::release(Some(project_root), &settings.tool_downloads.vue_language_server_version);
    if release != "latest" {
        let path = ide_tools::vue::managed_command(app_data, release);
        settings
            .tools
            .insert(name.into(), ide_core::settings::ToolSettings { path: path.to_string_lossy().into_owned() });
    }
}

/// Dependency roots of `root`, for a Python language server's `analysis.extraPaths`.
/// In a workspace a member depends only on the roots picked for it in Project
/// Structure › Dependencies; outside one, the project-level `dependencies` list applies.
pub fn python_dependency_roots(settings: &ide_core::settings::Settings, root: &Path) -> Vec<PathBuf> {
    let own_key = ide_core::ipc_path::to_ipc(root);
    let configured = if ide_workspace::workspace::Workspace::load(root).ok().flatten().is_some() {
        member_dependencies_for(&settings.project_structure.member_dependencies, &own_key).cloned().unwrap_or_default()
    } else {
        settings.project_structure.dependencies.clone()
    };
    configured
        .into_iter()
        .map(|p| PathBuf::from(p.trim()))
        .filter(|p| p.is_absolute() && p.is_dir())
        // A `src` layout keeps its packages one level down; basedpyright searches a
        // project's own `src` by itself, but not an extra path's.
        .flat_map(|p| {
            let src = p.join("src");
            let src = src.is_dir().then_some(src);
            std::iter::once(p).chain(src)
        })
        .collect()
}

/// The dependency roots configured for `own`, keyed by IPC path. The settings UI writes
/// keys as it received the member paths (IPC form); a hand-edited settings.toml may not,
/// so compare normalized rather than only by exact match.
pub fn member_dependencies_for<'a>(map: &'a BTreeMap<String, Vec<String>>, own_key: &str) -> Option<&'a Vec<String>> {
    if let Some(deps) = map.get(own_key) {
        return Some(deps);
    }
    map.iter().find(|(key, _)| ide_core::ipc_path::to_ipc(&PathBuf::from(key)) == own_key).map(|(_, deps)| deps)
}

/// The unlinked Maven POMs jdtls leaves out, and the build files (`file:` URIs) it is to
/// import when that takes more than exclusions: an unlinked module of a linked reactor, a
/// POM linked below another Maven project's folder (jdtls's folder scan never reaches it),
/// or linked Gradle builds. Those then include the Gradle build, which jdtls would otherwise
/// find by itself.
pub fn jdtls_maven_import(root: &Path, settings: &ide_core::settings::Settings) -> (Vec<PathBuf>, Option<Vec<String>>) {
    let maven = &settings.languages.java.maven;
    let gradle = &settings.languages.java.gradle;
    let hidden_links = !ide_build::maven::linked_poms_below_projects(root, &maven.linked_projects).is_empty();
    if maven.auto_discover && maven.unlinked_projects.is_empty() && gradle.linked_projects.is_none() && !hidden_links {
        return (Vec::new(), None);
    }
    let model = ide_build::maven::load_linked(root, maven);
    let unlinked = ide_build::maven::UnlinkedProjects::from_model(&model, maven);
    let excluded = unlinked.poms().map(PathBuf::from).collect();
    let explicit = !maven.auto_discover || gradle.linked_projects.is_some() || hidden_links;
    let poms = unlinked.import_poms(&model).or_else(|| {
        explicit.then(|| {
            model
                .projects
                .iter()
                .filter(|p| !p.aggregated && !unlinked.contains(&p.pom))
                .map(|p| p.pom.clone())
                .collect()
        })
    });
    let build_files = poms.map(|poms| {
        let gradle = ide_build::gradle::load_linked(root, gradle).into_iter().filter_map(|g| {
            let dir = root.join(&g.dir);
            let names = ide_build::gradle::SETTINGS_FILES.iter().chain(ide_build::gradle::BUILD_FILES);
            names.map(|n| dir.join(n)).find(|f| f.is_file())
        });
        let eclipse = if explicit { independent_eclipse_projects(root) } else { Vec::new() };
        poms.iter()
            .map(|pom| root.join(pom))
            .chain(gradle)
            .chain(eclipse)
            .map(|f| ide_lsp::path_to_uri_string(&f))
            .collect()
    });
    (excluded, build_files)
}

/// Explicit Gradle imports must retain Eclipse projects without re-importing generated build metadata.
pub fn independent_eclipse_projects(root: &Path) -> Vec<PathBuf> {
    let managed = |dir: &Path| {
        std::iter::once("pom.xml")
            .chain(ide_build::gradle::SETTINGS_FILES.iter().copied())
            .chain(ide_build::gradle::BUILD_FILES.iter().copied())
            .any(|name| dir.join(name).is_file())
    };
    if managed(root) {
        return Vec::new();
    }
    let walker = ignore::WalkBuilder::new(root)
        .standard_filters(false)
        .filter_entry(move |entry| {
            if !entry.file_type().is_some_and(|kind| kind.is_dir()) {
                return false;
            }
            if entry.depth() > 0
                && (entry.file_name().to_string_lossy().starts_with('.')
                    || matches!(
                        entry.file_name().to_str(),
                        Some("node_modules" | "target" | "build" | "dist" | "out" | "bin" | "vendor")
                    )
                    || entry.path().parent().is_some_and(|parent| parent.join(".project").is_file()))
            {
                return false;
            }
            !managed(entry.path())
        })
        .build();
    let mut projects: Vec<_> =
        walker.flatten().map(|entry| entry.path().join(".project")).filter(|path| path.is_file()).collect();
    projects.sort();
    projects
}

/// Tells the language servers of `batch`, generated sources in excluded build output and
/// git-ignored files included (`target/generated-sources/…`, `.svelte-kit/**`): a server
/// that watches those globs picks up what a generator wrote without a restart.
pub fn watched_files_changed(lsp: &ide_lsp::LspManager, batch: &ide_vfs::FsBatch) {
    lsp.java_build_files_changed(batch.created.iter().chain(&batch.removed));
    let generated = &batch.generated;
    let ignored = &batch.ignored_changes;
    let ignored = [&ignored.created[..], &ignored.modified, &ignored.removed];
    if generated.is_empty() {
        lsp.watched_files_changed_with_ignored(
            &batch.created,
            &batch.modified,
            &batch.removed,
            &batch.excluded_dirs,
            ignored,
        );
        return;
    }
    lsp.watched_files_changed_with_ignored(
        &[&batch.created[..], &generated.created].concat(),
        &[&batch.modified[..], &generated.modified].concat(),
        &[&batch.removed[..], &generated.removed].concat(),
        &batch.excluded_dirs,
        ignored,
    );
}

/// The documents of a project whose languages and UI modes `languages` detects,
/// looking for frameworks' root markers up to `root` (anywhere for loose files).
pub fn documents(sink: &SharedSink, languages: &Arc<LanguageRegistry>, root: Option<&Path>) -> Arc<Documents> {
    let (detect, modes, root) = (languages.clone(), languages.clone(), root.map(Path::to_path_buf));
    Arc::new(
        Documents::new(sink.clone(), Box::new(move |p: &Path, first: Option<&str>| detect.detect(p, first)))
            .with_ui_mode_detection(Box::new(move |p: &Path, lang: &LanguageId| {
                modes.framework_ui_mode(lang, p, root.as_deref())
            })),
    )
}

/// Folders below a project or content root where agents put their git worktrees: copies of
/// the project, excluded so search, indexing and navigation don't return them twice.
pub const AGENT_WORKTREE_DIRS: &[&str] = &[".worktrees", ".claude/worktrees"];

/// Excluded folders (as `/`-anchored globs) by workspace project.
pub type MemberExcludes = Arc<RwLock<BTreeMap<PathBuf, Vec<String>>>>;

pub struct LspObserver(pub Arc<LspManager>);

/// Feeds document edits into the per-project syntax tree cache.
pub struct SyntaxObserver(pub Arc<SyntaxCache>);

impl DocumentObserver for LspObserver {
    fn opened(&self, info: &DocumentInfo) {
        // Language servers choke on huge files (IDEA disables code insight too);
        // changes to documents never opened on a server are ignored.
        if info.large {
            return;
        }
        match &info.uri {
            // A revision blob is served by swapping the working document's text
            // (see `revision_targets`), never opened as a document: its
            // `git-revision:` URI names no file the server could analyse.
            Some(uri) if uri.starts_with("git-revision:") => {}
            Some(uri) => self.0.did_open_virtual(info.id, uri, &info.language, info.version, &info.text),
            None => self.0.did_open(info.id, &info.path, &info.language, info.version, &info.text),
        }
    }
    fn virtual_opened(&self, info: &DocumentInfo, provider: ide_core::ServerId) {
        if !info.large
            && let Some(uri) = &info.uri
        {
            self.0.did_open_virtual_from(info.id, uri, &info.language, info.version, &info.text, Some(provider));
        }
    }
    fn changed(
        &self,
        doc: ide_core::DocId,
        _path: &Path,
        version: u32,
        changes: &[AppliedChange],
        full_text: &dyn Fn() -> String,
    ) {
        self.0.did_change(doc, version, changes, full_text);
    }
    fn virtual_reloaded(
        &self,
        doc: ide_core::DocId,
        _: &Path,
        version: u32,
        changes: &[AppliedChange],
        full_text: &dyn Fn() -> String,
        provider: ide_core::ServerId,
    ) {
        self.0.did_reload_virtual(doc, version, changes, full_text, provider);
    }
    fn saved(&self, doc: ide_core::DocId, _path: &Path, text: &str, _bytes: &[u8]) {
        self.0.did_save(doc, text);
    }
    fn closed(&self, doc: ide_core::DocId, _path: &Path) {
        self.0.did_close(doc);
    }
}

impl DocumentObserver for SyntaxObserver {
    fn opened(&self, info: &DocumentInfo) {
        if !info.large {
            self.0.open(info.id, &info.language, info.version);
        }
    }
    fn edited(&self, doc: ide_core::DocId, version: u32, edits: &[ByteEdit]) {
        self.0.edit(doc, version, edits);
    }
    fn closed(&self, doc: ide_core::DocId, _path: &Path) {
        self.0.close(doc);
    }
}

pub fn literal_range(l: ide_language::Literal) -> ide_search::LiteralRange {
    let kind = match l.kind {
        ide_language::LiteralKind::Comment => ide_search::LiteralKind::Comment,
        ide_language::LiteralKind::String => ide_search::LiteralKind::String,
    };
    ide_search::LiteralRange { start: l.start, end: l.end, kind }
}

/// Project-relative `masks` (each a comma-separated list) for a search from the content root
/// shown as `prefix`: paths below it lose the prefix, other paths can match nothing there and
/// are dropped, names and `**/` patterns (`*.rs`, `**/build/**`) stay as they are.
pub fn rebase_masks(masks: &[String], prefix: &str) -> Vec<String> {
    let prefix = format!("{}/", prefix.trim_end_matches('/'));
    masks
        .iter()
        .filter_map(|group| {
            let kept: Vec<String> = group
                .split(',')
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .filter_map(|mask| {
                    let (negated, body) = mask.strip_prefix('!').map_or(("", mask), |b| ("!", b.trim()));
                    let body = body.trim_start_matches("./");
                    // `/name` is a path from the root (an excluded file there), not a name anywhere.
                    let anchored = body.starts_with('/');
                    let body = body.trim_start_matches('/');
                    if !anchored && (!body.contains('/') || body.starts_with("**/")) {
                        return Some(mask.to_owned());
                    }
                    let anchor = if anchored { "/" } else { "" };
                    body.strip_prefix(&prefix).map(|rest| format!("{negated}{anchor}{rest}"))
                })
                .collect();
            (!kept.is_empty()).then(|| kept.join(","))
        })
        .collect()
}
