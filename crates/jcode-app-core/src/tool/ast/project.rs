//! Recursive project file discovery for AST queries.
//!
//! A small deterministic walker that skips VCS directories, build output, and
//! dependency trees. It resolves files by the extension table in `language.rs`
//! so only parseable source files are handed to the grammar.

use super::language::LanguageId;
use std::path::Path;

/// Directories never walked, plus anything starting with `.`.
const SKIP_DIRS: &[&str] = &[
    "target",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    "dist",
    "build",
    "out",
    ".next",
    ".nuxt",
    ".cache",
    "vendor",
    "third_party",
    "coverage",
    ".pytest_cache",
    ".mypy_cache",
    ".gradle",
    ".idea",
    ".vscode",
    ".eggs",
    ".tox",
    ".yarn",
    ".bundle",
    "Pods",
    ".jcode",
];

/// Soft cap on the number of source files discovered, bounding worst-case
/// parse work for project-wide queries.
const MAX_FILES: usize = 300;

fn is_skip_dir(name: &str) -> bool {
    name.starts_with('.') || SKIP_DIRS.contains(&name)
}

/// Walk `root` recursively, returning source file paths (relative to `root`)
/// whose extension maps to a supported grammar, sorted for determinism.
pub fn discover_source_files(root: &Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![std::path::PathBuf::new()];
    while let Some(relative) = stack.pop() {
        if files.len() >= MAX_FILES {
            break;
        }
        let dir = root.join(&relative);
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = read.filter_map(|e| e.ok()).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            if files.len() >= MAX_FILES {
                break;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                if !is_skip_dir(&name) {
                    stack.push(relative.join(&*name));
                }
            } else if meta.is_file() {
                if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                    if LanguageId::from_extension(ext).is_some() {
                        files.push(relative.join(&*name));
                    }
                }
            }
        }
    }
    files.sort();
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_source_files_and_skips_vcs_and_build_dirs() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let root = temp.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(root.join("src/lib.py"), "def f(): pass\n").unwrap();
        std::fs::write(root.join("target/out.rs"), "fn x() {}\n").unwrap();
        std::fs::write(root.join(".git/config"), "x").unwrap();
        std::fs::write(root.join("node_modules/pkg/index.js"), "let a;\n").unwrap();
        std::fs::write(root.join("README.md"), "# hi\n").unwrap();

        let files = discover_source_files(root);
        let names: Vec<String> = files
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        assert!(names.contains(&"src/main.rs".to_string()));
        assert!(names.contains(&"src/lib.py".to_string()));
        assert!(!names.iter().any(|n| n.starts_with("target")));
        assert!(!names.iter().any(|n| n.starts_with(".git")));
        assert!(!names.iter().any(|n| n.starts_with("node_modules")));
        assert!(!names.iter().any(|n| n == "README.md"));
    }
}
