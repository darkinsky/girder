//! Path classification and display forms for changed files.
//!
//! Upstream `packages/deliverables/workspace-changes/src/paths.ts`.

use std::path::{Component, Path, PathBuf};

/// Slash-separated form of a native relative path.
#[must_use]
pub fn to_posix(path: &str) -> String {
    path.replace('\\', "/")
}

/// Whether `path` is `root` or lies under it.
#[must_use]
pub fn is_inside(root: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(root) else {
        return false;
    };
    !rel.components()
        .any(|component| matches!(component, Component::ParentDir))
}

/// Canonical spellings of the temporary directories a workspace-write sandbox grants.
pub async fn temporary_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let candidates = if crate::e2b::host::e2b_active() {
        vec![PathBuf::from("/tmp")]
    } else {
        vec![PathBuf::from("/tmp"), std::env::temp_dir()]
    };
    for root in candidates {
        if !roots.iter().any(|existing| existing == &root) {
            roots.push(root.clone());
        }
        let canonical = canonical_path(&root).await;
        if !roots.iter().any(|existing| existing == &canonical) {
            roots.push(canonical);
        }
    }
    roots
}

/// Symlink-resolved path. A missing path is resolved through its nearest existing ancestor.
pub async fn canonical_path(path: &Path) -> PathBuf {
    if crate::e2b::host::e2b_active() {
        return canonical_e2b_path(path).await;
    }
    canonical_host_path(path).await
}

async fn canonical_e2b_path(path: &Path) -> PathBuf {
    let Some(world) = crate::e2b::host::current_world().await else {
        return path.to_path_buf();
    };
    let mut missing = Vec::new();
    let mut head = path.to_path_buf();
    loop {
        let spelled = head.to_string_lossy();
        match world.mount.fs.lstat(&spelled, None).await {
            Ok(Some(_)) => {
                let resolved = match world.mount.fs.resolve_target(&spelled, None).await {
                    Ok(target) => PathBuf::from(crate::e2b::E2BFileSystem::process_path(&target)),
                    Err(_) => head.clone(),
                };
                let mut out = resolved;
                for part in missing.iter().rev() {
                    out.push(part);
                }
                return out;
            }
            _ => {
                let Some(parent) = head.parent() else {
                    return path.to_path_buf();
                };
                if parent == head {
                    return path.to_path_buf();
                }
                if let Some(name) = head.file_name() {
                    missing.push(name.to_os_string());
                }
                head = parent.to_path_buf();
            }
        }
    }
}

async fn canonical_host_path(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut head = path.to_path_buf();
    loop {
        match tokio::fs::canonicalize(&head).await {
            Ok(resolved) => {
                let mut out = resolved;
                for part in missing.iter().rev() {
                    out.push(part);
                }
                return out;
            }
            Err(_) => {
                let Some(parent) = head.parent() else {
                    return path.to_path_buf();
                };
                if parent == head {
                    return path.to_path_buf();
                }
                if let Some(name) = head.file_name() {
                    missing.push(name.to_os_string());
                }
                head = parent.to_path_buf();
            }
        }
    }
}

/// Whether a file lives under a temporary root.
#[must_use]
pub fn is_temporary_path(path: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| is_inside(root, path))
}

/// Sort key and label of a changed file.
#[must_use]
pub fn display_path_of(absolute: &Path, cwd: &Path, root: &Path, home: &Path) -> String {
    if is_inside(cwd, absolute) || is_inside(root, absolute) {
        return to_posix(&relative_to(cwd, absolute));
    }
    if !home.as_os_str().is_empty() && is_inside(home, absolute) {
        return format!("~/{}", to_posix(&relative_to(home, absolute)));
    }
    to_posix(&absolute.to_string_lossy())
}

/// Durable `path`: relative inside the working directory, absolute elsewhere.
#[must_use]
pub fn durable_path_of(absolute: &Path, cwd: &Path) -> String {
    if is_inside(cwd, absolute) {
        to_posix(&relative_to(cwd, absolute))
    } else {
        absolute.to_string_lossy().into_owned()
    }
}

fn relative_to(root: &Path, path: &Path) -> String {
    let root_parts: Vec<_> = root.components().collect();
    let path_parts: Vec<_> = path.components().collect();
    let mut index = 0;
    while index < root_parts.len()
        && index < path_parts.len()
        && root_parts[index] == path_parts[index]
    {
        index += 1;
    }
    if index == 0 {
        return path.to_string_lossy().into_owned();
    }
    let mut out = PathBuf::new();
    for _ in index..root_parts.len() {
        out.push("..");
    }
    for part in &path_parts[index..] {
        out.push(part.as_os_str());
    }
    if out.as_os_str().is_empty() {
        ".".to_owned()
    } else {
        out.to_string_lossy().into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::{display_path_of, durable_path_of};
    use std::path::Path;

    #[test]
    fn display_prefers_cwd_then_repository_then_home_then_absolute() {
        let cwd = Path::new("/home/u/proj/pkg");
        let root = Path::new("/home/u/proj");
        let home = Path::new("/home/u");
        assert_eq!(
            display_path_of(Path::new("/home/u/proj/pkg/src/a.ts"), cwd, root, home),
            "src/a.ts"
        );
        assert_eq!(
            display_path_of(Path::new("/home/u/proj/other/b.ts"), cwd, root, home),
            "../other/b.ts"
        );
        assert_eq!(
            display_path_of(Path::new("/home/u/.zshrc"), cwd, root, home),
            "~/.zshrc"
        );
        assert_eq!(
            display_path_of(Path::new("/etc/hosts"), cwd, root, home),
            "/etc/hosts"
        );
        assert_eq!(
            display_path_of(Path::new("/home/u/.zshrc"), cwd, root, Path::new("")),
            "/home/u/.zshrc"
        );
    }

    #[test]
    fn durable_paths_stay_relative_only_inside_the_working_directory() {
        let cwd = Path::new("/home/u/proj/pkg");
        assert_eq!(
            durable_path_of(Path::new("/home/u/proj/pkg/a.ts"), cwd),
            "a.ts"
        );
        assert_eq!(
            durable_path_of(Path::new("/home/u/proj/b.ts"), cwd),
            "/home/u/proj/b.ts"
        );
    }
}
