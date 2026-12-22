//! Bundled `office` skill from upstream `packages/skill/skill-office`.
//!
//! The model-facing `skill` tool and `skills.list` both need this provider. Without it the Office
//! tools stay hidden, because activation is a successful load of the `office` skill.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::skill::{Definition, Registry, Static, Summary};

/// Packaged `office/SKILL.md`, including the default Python-environment section.
pub const OFFICE_SKILL_MD: &str = include_str!("../../assets/office/SKILL.md");

/// Skill name that admits the three Office tools.
pub const OFFICE_SKILL: &str = "office";

/// Registers the bundled Office skill on `registry` at bundled precedence.
pub fn register_bundled(registry: &Registry) {
    let Some(definition) = definition() else {
        return;
    };
    let mut provider = Static::new("dsh-office", 100);
    provider.add(definition);
    let _ = registry.register(Arc::new(provider));
}

/// Writes the bundled skill into `root/office/SKILL.md` so a filesystem catalog can list it.
///
/// # Errors
///
/// Returns the I/O error when the directory cannot be created or the file cannot be written.
pub fn materialize(root: &Path) -> std::io::Result<PathBuf> {
    let directory = root.join(OFFICE_SKILL);
    std::fs::create_dir_all(&directory)?;
    let path = directory.join("SKILL.md");
    if std::fs::read_to_string(&path).ok().as_deref() != Some(OFFICE_SKILL_MD) {
        std::fs::write(&path, OFFICE_SKILL_MD)?;
    }
    Ok(root.to_path_buf())
}

/// Directory that holds the packaged Office skill for this process.
#[must_use]
pub fn bundled_root() -> PathBuf {
    if let Some(path) = std::env::var_os("GIRDER_BUNDLED_SKILL_DIR") {
        let path = PathBuf::from(path);
        if path.is_absolute() {
            let _ = materialize(&path);
            return path;
        }
    }
    let root = std::env::temp_dir().join(format!("girder-bundled-skills-{}", std::process::id()));
    let _ = materialize(&root);
    root
}

fn definition() -> Option<Definition> {
    let body = skill_body(OFFICE_SKILL_MD)?;
    let summary = Summary::new(
        OFFICE_SKILL,
        "Create, read, edit, and validate Word, PowerPoint, and Excel files; render Office files and PDFs; convert or recalculate. Load first to enable office_render, office_convert, and office_recalculate.",
        "dsh-office",
        100,
    );
    Definition::new(summary, body)
}

fn skill_body(raw: &str) -> Option<String> {
    let rest = raw.strip_prefix("---")?;
    let end = rest.find("\n---")?;
    Some(rest[end + 4..].trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bundled_office_skill_loads() {
        let registry = Registry::new();
        register_bundled(&registry);
        let loaded = registry.load(OFFICE_SKILL).await.expect("office skill");
        assert!(loaded.body.contains("office_render"));
        assert!(loaded.body.contains("Python environment"));
    }
}
