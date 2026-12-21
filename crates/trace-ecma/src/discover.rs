use std::path::{Path, PathBuf};
use trace_ir::Language;
use walkdir::WalkDir;

/// ECMA source extensions in indexing order.
pub const ECMA_EXTENSIONS: &[&str] = &["ets", "ats", "ts", "js"];

/// Directories never indexed as ECMA modules.
const SKIPPED_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".idea",
    ".hvigor",
    "node_modules",
    "oh_modules",
    "build",
    "out",
    "target",
    "dist",
    "coverage",
];

pub fn is_ecma_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ECMA_EXTENSIONS.contains(&ext))
}

pub fn language_of(path: &Path) -> Option<Language> {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("ets" | "ats") => Some(Language::ArkTs),
        Some("ts") => Some(Language::TypeScript),
        Some("js") => Some(Language::JavaScript),
        _ => None,
    }
}

/// Discover every ECMA source under `root`, sorted by path.
pub fn discover_ecma_files(root: &Path) -> Vec<PathBuf> {
    if root.is_file() {
        return if is_ecma_path(root) {
            vec![root.to_path_buf()]
        } else {
            Vec::new()
        };
    }

    let mut files = Vec::new();
    let walker = WalkDir::new(root).into_iter().filter_entry(|entry| {
        if entry.depth() == 0 || !entry.file_type().is_dir() {
            return true;
        }
        !entry
            .file_name()
            .to_str()
            .is_some_and(|name| SKIPPED_DIRS.contains(&name))
    });
    for entry in walker.filter_map(Result::ok) {
        if entry.file_type().is_file() && is_ecma_path(entry.path()) {
            files.push(entry.path().to_path_buf());
        }
    }
    files.sort();
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_supported_extensions() {
        assert_eq!(language_of(Path::new("a.ets")), Some(Language::ArkTs));
        assert_eq!(language_of(Path::new("a.d.ts")), Some(Language::TypeScript));
        assert_eq!(language_of(Path::new("a.js")), Some(Language::JavaScript));
        assert_eq!(language_of(Path::new("a.c")), None);
    }

    #[test]
    fn discovery_skips_dependency_directories() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::create_dir_all(dir.path().join("node_modules/pkg")).unwrap();
        std::fs::write(dir.path().join("src/a.ts"), "export function a() {}").unwrap();
        std::fs::write(dir.path().join("src/b.ets"), "export function b() {}").unwrap();
        std::fs::write(
            dir.path().join("node_modules/pkg/c.js"),
            "export function c() {}",
        )
        .unwrap();

        let files = discover_ecma_files(dir.path());
        assert_eq!(
            files,
            vec![dir.path().join("src/a.ts"), dir.path().join("src/b.ets")]
        );
    }
}
