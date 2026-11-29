//! The preparation of a task: the snapshots of the sources installed as
//! editable packages (`SIMRUN_EDITABLE`) and the inputs staged to the scratch
//! directory (`SIMRUN_STAGE`), as `simrun.worker` does.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The directory of the shadow trees below the temporary directory.
pub const SOURCES_DIR: &str = "simrun-sources";

/// A writable tree of a read-only one: its directories, links to its files
/// (a link of the source is a link to it in the shadow); `target` is
/// replaced when it exists.
pub fn shadow_tree(source: &Path, target: &Path) -> io::Result<PathBuf> {
    fn walk(source: &Path, shadow: &Path) -> io::Result<()> {
        std::fs::create_dir_all(shadow)?;
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                walk(&path, &shadow.join(entry.file_name()))?;
            } else {
                std::os::unix::fs::symlink(&path, shadow.join(entry.file_name()))?;
            }
        }
        Ok(())
    }
    if target.exists() {
        std::fs::remove_dir_all(target)?;
    }
    walk(source, target)?;
    Ok(target.to_path_buf())
}

/// Install snapshots as editable packages without dependencies, each from a
/// writable shadow tree below `root`: `uv pip install --python <python>
/// --no-deps --no-index --no-build-isolation -e <shadow> ...`.
pub fn install_editable(snapshots: &[String], python: &str, root: &Path) -> io::Result<()> {
    if snapshots.is_empty() {
        return Ok(());
    }
    let mut command = Command::new("uv");
    command.args([
        "pip",
        "install",
        "--python",
        python,
        "--no-deps",
        "--no-index",
        "--no-build-isolation",
    ]);
    for (index, snapshot) in snapshots.iter().enumerate() {
        let source = Path::new(snapshot);
        let name = source
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let shadow = shadow_tree(source, &root.join(format!("{index}-{name}")))?;
        command.arg("-e").arg(shadow);
    }
    eprintln!("installing {}", snapshots.join(" "));
    let status = command.status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "the installation failed ({status})"
        )));
    }
    Ok(())
}

fn copy_tree(src: &Path, dst: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// Copy inputs to the scratch directory: `(source, destination)`, a relative
/// source below the store, a relative destination below the scratch.
pub fn stage(pairs: &[(String, String)], store: &Path, scratch: &Path) -> io::Result<()> {
    for (source, destination) in pairs {
        let src = store.join(source);
        let dst = scratch.join(destination);
        eprintln!("staging {} to {}", src.display(), dst.display());
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if src.is_dir() {
            copy_tree(&src, &dst)?;
        } else {
            std::fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shadow_tree_links_the_files() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src");
        std::fs::create_dir_all(source.join("pkg")).unwrap();
        std::fs::write(source.join("pkg/a.py"), "a").unwrap();
        std::fs::write(source.join("pyproject.toml"), "p").unwrap();
        let shadow = shadow_tree(&source, &dir.path().join("shadow")).unwrap();
        assert!(shadow.join("pkg/a.py").is_symlink());
        assert_eq!(
            std::fs::read_to_string(shadow.join("pkg/a.py")).unwrap(),
            "a"
        );
        std::fs::write(shadow.join("pkg/new.txt"), "n").unwrap();
        assert!(!source.join("pkg/new.txt").exists());
    }

    #[test]
    fn staging_copies_files_and_trees() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        std::fs::create_dir_all(store.join("runs/r/out/data")).unwrap();
        std::fs::write(store.join("runs/r/out/data/x"), "x").unwrap();
        let scratch = dir.path().join("scratch");
        stage(
            &[("runs/r/out/data".to_owned(), "data".to_owned())],
            &store,
            &scratch,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(scratch.join("data/x")).unwrap(),
            "x"
        );
    }
}
