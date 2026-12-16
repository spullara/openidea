//! Reformat Code in a window's project: [`ide_code::formatter`] with the host's plugin
//! formatters and the PHP of a container run target.

use crate::Host;
use ide_code::formatter::{FormatEnv, FormatHooks, PluginDocument};
use ide_core::settings::Settings;
use ide_core::{CancellationToken, DocId, IdeError, IdeResult, IpcPath, Range, TextEdit};
use ide_lsp::types::FormatOptions;
use ide_tools::formatter;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) use ide_code::formatter::diff_edits;

struct HostHooks {
    data_dir: PathBuf,
}

impl FormatHooks for HostHooks {
    fn plugin_format(
        &self,
        id: &str,
        document: PluginDocument,
        range: Option<Range>,
        options: &FormatOptions,
    ) -> Option<IdeResult<Vec<TextEdit>>> {
        let plugins = crate::plugins::editor_plugin_host()?;
        let d = ide_plugin::ProviderDocument {
            path: document.path,
            language: document.language,
            version: document.version,
            text: document.text,
        };
        let options = ide_plugin::language_features::FormatOptions {
            tab_size: options.tab_size,
            insert_spaces: options.insert_spaces,
        };
        Some(plugins.language_format(id, &d, range, options))
    }

    fn php_cs_fixer_in_container(
        &self,
        settings: &Settings,
        root: &Path,
        fixer: &formatter::PhpCsFixer,
        path: &Path,
        text: &str,
    ) -> Option<IdeResult<Vec<TextEdit>>> {
        let target = crate::ops::run::container::php_target(settings)?;
        Some(php_cs_fixer_container_edits(&self.data_dir, root, &target, fixer, path, text))
    }
}

/// What formatting needs of `window`'s project.
fn env(host: &Host, window: &str) -> IdeResult<FormatEnv> {
    let project = host.project(window)?;
    Ok(FormatEnv {
        root: project.root.clone(),
        languages: project.languages.clone(),
        settings: project.settings.clone(),
        documents: project.documents.clone(),
        lsp: project.lsp.clone(),
        trusted: project.is_trusted(),
        local_data_dir: host.local_data_dir.clone(),
        data_dir: host.data_dir.clone(),
        syntax: host.syntax(),
        sink: project.sink.clone(),
        hooks: Arc::new(HostHooks { data_dir: host.data_dir.clone() }),
    })
}

pub async fn format(
    host: &Host,
    window: &str,
    doc: DocId,
    range: Option<Range>,
    options: FormatOptions,
) -> IdeResult<Vec<TextEdit>> {
    ide_code::formatter::format(&env(host, window)?, doc, range, options).await
}

/// Format a separate snapshot using the file's language, settings and formatter.
pub async fn format_text(
    host: &Host,
    window: &str,
    path: PathBuf,
    text: String,
    options: FormatOptions,
) -> IdeResult<Vec<TextEdit>> {
    ide_code::formatter::format_text(&env(host, window)?, path, text, options).await
}

/// Apply Ruff's safe lint fixes to the current unsaved document.
pub async fn ruff_fix(host: &Host, window: &str, doc: DocId) -> IdeResult<Vec<TextEdit>> {
    ide_code::formatter::ruff_fix(&env(host, window)?, doc).await
}

/// Apply Ruff's safe lint fixes to a separate snapshot using the file's language and Ruff settings.
pub async fn ruff_fix_text(host: &Host, window: &str, path: PathBuf, text: String) -> IdeResult<Vec<TextEdit>> {
    ide_code::formatter::ruff_fix_text(&env(host, window)?, path, text).await
}

/// Optimize Imports with Ruff for a Python document no language server organizes.
pub async fn python_import_edits(
    host: &Host,
    window: &str,
    doc: DocId,
    cancel: CancellationToken,
) -> IdeResult<Option<(IpcPath, Vec<TextEdit>)>> {
    ide_code::formatter::python_import_edits(&env(host, window)?, doc, cancel).await
}

/// Where a container finds the copy PHP-CS-Fixer fixes.
const PHP_CS_FIXER_COPY: &str = "/openidea-php-cs-fixer";

/// PHP-CS-Fixer with the PHP of `target`, the container run target PHP runs in: the
/// folder of the copy is mounted for this run, the configuration and `vendor` are in the project.
fn php_cs_fixer_container_edits(
    data_dir: &Path,
    root: &Path,
    target: &ide_core::remote_settings::RunTarget,
    fixer: &formatter::PhpCsFixer,
    path: &Path,
    unsaved: &str,
) -> IdeResult<Vec<TextEdit>> {
    let name = path.file_name().ok_or_else(|| IdeError::invalid("PHP-CS-Fixer: file has no name"))?;
    let dir = tempfile::tempdir()?;
    let copy = dir.path().join(name);
    std::fs::write(&copy, unsaved)?;
    let php = crate::ops::run::container::PhpContainer::open(data_dir, root, target)?;
    let args = [
        php.path(&fixer.bin)?,
        "fix".into(),
        "--config".into(),
        php.path(&fixer.config)?,
        "--using-cache=no".into(),
        "--no-interaction".into(),
        "--show-progress=none".into(),
        format!("{PHP_CS_FIXER_COPY}/{}", name.to_string_lossy()),
    ];
    let cwd = php.path(fixer.config.parent().unwrap_or(root))?;
    let volumes = [(dir.path().to_path_buf(), PHP_CS_FIXER_COPY.to_owned())];
    let (command, container) = php.command(&cwd, &volumes, &args)?;
    if let Err(error) = formatter::run_php_cs_fixer(command, &Default::default()) {
        // A run that timed out left its container behind.
        php.remove(&container);
        return Err(error);
    }
    ide_code::formatter::fixed_edits(unsaved, &std::fs::read_to_string(&copy)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With a real Docker daemon:
    /// `cargo test -p ide-host --lib formatter::tests::php_cs_fixer_fixes_the_copy_in -- --ignored`.
    #[test]
    #[ignore = "requires a Docker daemon and the php:8.3-cli image"]
    fn php_cs_fixer_fixes_the_copy_in_a_container_run_target() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("vendor/bin")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join(".php-cs-fixer.dist.php"), "<?php").unwrap();
        // Stands in for PHP-CS-Fixer: it needs the configuration, runs beside it, and indents
        // the file it is given.
        let stand_in = r#"<?php
$file = end($argv);
if ($argv[1] !== 'fix' || !is_file($argv[3]) || getcwd() !== dirname($argv[3]) || getenv('XDEBUG_MODE') !== 'off') {
    fwrite(STDERR, 'unexpected run: ' . getcwd() . ' ' . implode(' ', $argv));
    exit(16);
}
file_put_contents($file, str_replace('  echo', '    echo', file_get_contents($file)));
"#;
        std::fs::write(root.join("vendor/bin/php-cs-fixer"), stand_in).unwrap();
        let file = root.join("src").join("Kernel.php");
        let fixer = formatter::php_cs_fixer(&file).unwrap();
        let target = ide_core::remote_settings::RunTarget {
            kind: ide_core::remote_settings::RunTargetKind::Docker,
            id: "php".into(),
            name: "PHP".into(),
            image: "php:8.3-cli".into(),
            ..Default::default()
        };
        let data = root.join("data");
        let edits = php_cs_fixer_container_edits(&data, &root, &target, &fixer, &file, "<?php\n  echo 1;\n").unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "  ");
        assert!(!file.exists(), "the file on disk is left alone");

        std::fs::write(
            root.join("vendor/bin/php-cs-fixer"),
            "<?php fwrite(STDERR, 'Configuration file is invalid'); exit(16);",
        )
        .unwrap();
        let err = php_cs_fixer_container_edits(&data, &root, &target, &fixer, &file, "<?php\n").unwrap_err();
        assert!(err.message.contains("Configuration file is invalid"), "{}", err.message);
    }
}
