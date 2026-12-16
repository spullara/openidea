//! The language servers of a headless project, configured as the desktop host configures a
//! window's (Settings › Languages & Frameworks, Project Structure, the build tools' models),
//! without what only the IDE does: Python in a container run target, the Android SDK's Kotlin
//! setup, groovy-language-server's classpath from a sync, and fetching a JDK for jdtls.

use super::Home;
use crate::setup;
use ide_core::SharedSink;
use ide_language::LanguageRegistry;
use ide_lsp::LspManager;
use ide_workspace::{Documents, SettingsStore, SourceFolder};
use parking_lot::RwLock;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[allow(clippy::too_many_arguments)]
pub(super) fn language_servers(
    root: &Path,
    home: &Home,
    settings: &Arc<SettingsStore>,
    languages: &Arc<LanguageRegistry>,
    documents: &Arc<Documents>,
    build_cache: &Path,
    extra_roots: Vec<PathBuf>,
    detected_roots: &Arc<RwLock<Vec<SourceFolder>>>,
    sink: &SharedSink,
) -> Arc<LspManager> {
    let root = root.to_path_buf();
    let effective = settings.effective();
    let is_workspace = ide_workspace::workspace::Workspace::load(&root).ok().flatten().is_some();
    let lsp = LspManager::new(root.clone(), languages.clone(), sink.clone());
    lsp.set_execution_allowed(true);
    lsp.set_content_roots(setup::language_server_roots(&root, extra_roots));
    lsp.set_jdtls_import_roots(ide_build::maven_external_roots(
        &root,
        build_cache,
        &effective.languages.java.maven,
        true,
    ));
    lsp.set_linked_build_roots(ide_build::maven::internal_pom_dirs(
        &root,
        &effective.languages.java.maven.linked_projects,
    ));
    lsp.set_java_workspace_projects(setup::workspace_projects(&root));
    {
        let settings = settings.clone();
        lsp.set_jdtls_shared_hook(Box::new(move || !is_workspace && settings.effective().languages.java.jdtls_shared));
    }
    {
        let settings = settings.clone();
        lsp.set_locale_hook(Box::new(move || settings.effective().appearance.locale));
    }
    {
        let settings = settings.clone();
        let root = root.clone();
        let detected_roots = detected_roots.clone();
        let data_dir = home.data_dir.clone();
        let config_dir = home.config_dir.clone();
        let build_cache = build_cache.to_path_buf();
        lsp.set_config_hook(Box::new(move |cfg, server_root| {
            let member = ide_workspace::workspace::Workspace::load(&root).ok().flatten().and_then(|w| {
                w.projects.into_iter().filter(|p| server_root.starts_with(p)).max_by_key(|p| p.components().count())
            });
            let mut effective = member
                .as_ref()
                .map(|p| SettingsStore::load(&config_dir, Some(p)).effective())
                .unwrap_or_else(|| settings.effective());
            let window_root = &root;
            let root = member.as_ref().unwrap_or(window_root);
            if matches!(cfg.name.as_str(), "vue-language-server" | "vtsls" | "typescript-language-server") {
                setup::configure_vue_release(&mut effective, root, &data_dir);
            }
            ide_sdk::apply::server_launch_overrides(cfg, &effective);
            ide_sdk::apply::configure_server(cfg, root, server_root, &effective);
            setup::configure_clangd_database(cfg, root, &effective);
            ide_sdk::json_schemas::configure(cfg, root, &effective.json_schemas);
            crate::ts_code_style::configure(cfg, server_root, &effective);
            crate::ts_code_style::configure_inlay_hints(cfg, &effective);
            crate::metals::configure_inlay_hints(cfg, &effective);
            ide_sdk::apply::configure_vue_module_resolution(cfg, &data_dir);
            ide_sdk::apply::configure_path_aliases(cfg, server_root, &data_dir);
            let css_modules = ide_tools::managed_npm_plugin(&data_dir, "css-modules-kit");
            ide_sdk::apply::configure_css_modules(cfg, server_root, css_modules.as_deref());
            let styled = ide_tools::managed_npm_plugin(&data_dir, "typescript-styled-plugin");
            ide_sdk::apply::configure_styled(cfg, server_root, styled.as_deref());
            ide_sdk::apply::configure_tsconfig_plugins(cfg, server_root, &data_dir);
            let mut paths = setup::python_dependency_roots(&effective, root);
            if let Some(python) = ide_sdk::apply::python_server_interpreter(root, server_root, &effective) {
                paths.extend(ide_sdk::apply::interpreter_user_paths(&python, &effective));
            }
            ide_sdk::apply::configure_python_extra_paths(cfg, &paths);
            if cfg.name == "jdtls" {
                configure_jdtls(
                    cfg,
                    root,
                    window_root,
                    server_root,
                    member.as_deref(),
                    &effective,
                    &data_dir,
                    &build_cache,
                );
            }
            ide_sdk::apply::server_protocol_overrides(cfg, &effective);
            ide_sdk::php::configure_intelephense_storage(cfg, &data_dir);
            if cfg.name == "jdtls" {
                let (excluded_poms, build_files) = setup::jdtls_maven_import(root, &effective);
                let mut excluded_folders: Vec<String> = setup::AGENT_WORKTREE_DIRS
                    .iter()
                    .filter(|dir| root.join(dir).is_dir())
                    .map(|dir| (*dir).to_owned())
                    .chain(effective.project_structure.excluded.iter().cloned())
                    .collect();
                let detected = if root == window_root {
                    detected_roots.read().clone()
                } else {
                    ide_workspace::roots::detect(root)
                };
                for folder in setup::linked_roots(root, &effective, &detected).roots {
                    if folder.is_detected_worktree()
                        && !excluded_folders.iter().any(|existing| {
                            let existing = existing.trim_matches('/');
                            folder.path == existing
                                || folder.path.strip_prefix(existing).is_some_and(|rest| rest.starts_with('/'))
                        })
                    {
                        excluded_folders.push(folder.path);
                    }
                }
                ide_sdk::apply::configure_maven_import(
                    cfg,
                    root,
                    &excluded_poms,
                    &excluded_folders,
                    build_files.as_deref(),
                    effective.languages.java.maven.auto_discover,
                );
                ide_sdk::apply::configure_gradle_import(
                    cfg,
                    effective.languages.java.gradle.linked_projects.as_deref(),
                    build_files.as_deref(),
                );
                ide_sdk::jdtls_workspaces::use_own_temp(cfg, &data_dir);
            }
        }));
    }
    lsp.set_prepare_hook(Box::new(move |cfg, _, _| {
        if cfg.name == "jdtls" {
            ide_sdk::jdtls_workspaces::mark_used(cfg);
        }
    }));
    {
        let settings = settings.clone();
        let data_dir = home.data_dir.clone();
        lsp.set_servers_hook(Box::new(move |language, defined| {
            let mut servers = ide_sdk::apply::language_servers(language.as_str(), defined, &settings.effective());
            if language.as_str() == "css" && ide_tools::managed_npm_plugin(&data_dir, "css-modules-kit").is_none() {
                ide_sdk::apply::drop_css_modules_route(&mut servers);
            }
            servers
        }));
    }
    {
        // Weak: `documents` keeps `lsp` alive through its observers.
        let documents = Arc::downgrade(documents);
        let replayed_documents = documents.clone();
        let recovered_documents = documents.clone();
        lsp.set_apply_edit_hook(Box::new(move |edit| {
            documents.upgrade().is_some_and(|documents| documents.apply_server_edit(edit).is_ok())
        }));
        lsp.set_java_sources_replayed_hook(Box::new(move || {
            if let Some(documents) = replayed_documents.upgrade() {
                documents.sync_after_disk_change();
            }
        }));
        lsp.set_jdt_recovery_hook(Box::new(move |doc, content, replace| {
            if let Some(documents) = recovered_documents.upgrade() {
                let vd = content.document;
                let _ = documents.replace_virtual_from_if(
                    doc,
                    &vd.text,
                    &vd.encoding,
                    vd.has_bom,
                    content.provider,
                    replace,
                );
            }
        }));
    }
    lsp
}

/// jdtls as the host launches it: its JDKs, bundles, Lombok, formatter, source paths, Maven
/// profiles and Gradle runtime.
#[allow(clippy::too_many_arguments)]
fn configure_jdtls(
    cfg: &mut ide_language::LanguageServerConfig,
    root: &Path,
    window_root: &Path,
    server_root: &Path,
    member: Option<&Path>,
    effective: &ide_core::settings::Settings,
    data_dir: &Path,
    build_cache: &Path,
) {
    let managed = ide_tools::tools_dir(data_dir).join("jdtls").join("bin").join("jdtls");
    ide_sdk::jdtls::skip_plain_launcher_wrappers(cfg, &managed);
    let cache = match member {
        Some(member) if member != window_root => build_cache.join(setup::project_key(member)),
        _ => build_cache.to_path_buf(),
    };
    let profiles = ide_build::maven_profiles(&cache);
    ide_sdk::maven_profiles::configure_jdtls(cfg, root, effective, &profiles, &cache);
    ide_sdk::maven_profiles::configure_offline(cfg, ide_build::maven_offline(&cache));
    ide_sdk::java::cap_java_home(cfg, &ide_sdk::java::installed_jdks());
    if let Err(e) = ide_lsp::jdtls::configure_formatter(
        cfg,
        effective.editor.code_style.languages.get("java"),
        root,
        data_dir,
        effective.language_servers.get("jdtls"),
    ) {
        tracing::warn!("Java formatter configuration unavailable: {e}");
    }
    ide_lsp::jdtls::configure_source_paths(
        cfg,
        ide_workspace::roots::unmanaged_java_source_paths(root, server_root, &effective.project_structure),
    );
    ide_lsp::jdtls::configure_project_structure(cfg, root, server_root, &effective.project_structure);
    let bundles: Vec<PathBuf> = ide_tools::managed_bundle(data_dir, "java-debug")
        .into_iter()
        .chain(ide_sdk::java::usages_bundle(data_dir))
        .chain(ide_sdk::java::jvm_inspect_bundle(data_dir))
        .chain(ide_sdk::java::kotlin_bridge_bundle(data_dir))
        .collect();
    let min_java = ide_sdk::java::jdtls_min_java(cfg);
    let jdks = ide_sdk::java::jdtls_jdks(min_java, data_dir);
    let lombok = ide_sdk::lombok::lombok_agent(
        server_root,
        ide_sdk::lombok::agent_in_args(cfg.args.iter().map(String::as_str)),
        ide_tools::managed_bundle(data_dir, "lombok"),
        ide_sdk::apply::maven_local_repository(root, effective),
    );
    if let Some(problem) = lombok.problem() {
        tracing::warn!("{problem}");
    }
    let server_jdk = ide_sdk::apply::jdtls_jdk(root, effective).unwrap_or_else(|e| {
        cfg.launch_error = Some(e);
        None
    });
    let lang_level = ide_sdk::apply::effective_java_language_level(root, server_root, effective);
    ide_sdk::apply::configure_java_compiler_with_level(cfg, data_dir, &effective.inspections, lang_level);
    ide_sdk::java::configure_jdtls(
        cfg,
        server_root,
        data_dir,
        &jdks,
        ide_sdk::apply::module_jdk(root, server_root, effective).as_ref(),
        server_jdk.as_ref(),
        min_java,
        &bundles,
        lombok.jar(),
    );
    ide_sdk::apply::configure_gradle_runtime(cfg, root, server_root, effective);
    let gradle_dirs: Vec<_> = std::iter::once(data_dir.join("gradle"))
        .chain(dirs::cache_dir().map(|dir| dir.join("openidea").join("gradle")))
        .collect();
    ide_sdk::apply::configure_gradle_classpath(cfg, &gradle_dirs);
    ide_sdk::apply::configure_maven_sources(cfg, effective);
    ide_sdk::jdtls::launch_directly(cfg);
}
