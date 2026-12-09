//! Workspace paths and session/settings initialization shared by desktop frontends.

use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use crate::{SessionStore, SettingsStore, StoreError};

pub const ACTIVE_WORKSPACE_FILE: &str = "active-workspace.json";
const MAX_SELECTION_BYTES: u64 = 1024;

pub fn compatible_app_data_dir(current: PathBuf) -> PathBuf {
    // A WebView cache can create the new directory before it holds workspace data.
    if !current.join("sessions.json").exists()
        && let Some(parent) = current.parent()
    {
        for identifier in ["com.othmane.termix", "com.othmane.mobarust"] {
            let legacy = parent.join(identifier);
            if legacy.is_dir() {
                return legacy;
            }
        }
    }
    current
}

pub fn portable_data_dir_for(executable: &Path) -> Option<PathBuf> {
    let parent = executable.parent()?;
    let metadata = fs::symlink_metadata(parent.join("portable.flag")).ok()?;
    metadata
        .file_type()
        .is_file()
        .then(|| parent.join("portable-data"))
}

/// Resolves the fixed, validated workspace directory selected by backup restore.
pub fn resolve_workspace(base: &Path) -> Result<PathBuf, String> {
    let path = base.join(ACTIVE_WORKSPACE_FILE);
    let metadata = match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(base.to_path_buf()),
        Err(_) => return Err("Could not read workspace selection.".into()),
        Ok(metadata) => metadata,
    };
    if !metadata.is_file() || metadata.len() > MAX_SELECTION_BYTES {
        return Err("A backup file is too large or is not a regular file.".into());
    }
    let mut bytes = Vec::new();
    fs::File::open(&path)
        .map_err(|_| "Could not open a backup file.")?
        .take(MAX_SELECTION_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Could not read a backup file.")?;
    if bytes.len() as u64 > MAX_SELECTION_BYTES {
        return Err("Backup size limit exceeded.".into());
    }
    let id: String =
        serde_json::from_slice(&bytes).map_err(|_| "Workspace selection is invalid.")?;
    let uuid = id
        .strip_prefix("restored-")
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        .ok_or("Workspace selection is invalid.")?;
    let child = base.join(format!("restored-{uuid}"));
    let metadata =
        fs::symlink_metadata(&child).map_err(|_| "The restored workspace is missing.")?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err("Restored workspace path is unsafe.".into());
    }
    Ok(child)
}

/// Opens both stores and persists the incomplete setup flag for a new workspace.
pub fn open_stores(directory: &Path) -> Result<(SessionStore, SettingsStore), StoreError> {
    let fresh_workspace = !["sessions.json", "settings.json", "workspace-lock.json"]
        .iter()
        .any(|name| directory.join(name).exists());
    let sessions = SessionStore::open(directory.join("sessions.json"))?;
    let mut settings = SettingsStore::open(directory.join("settings.json"))?;
    if fresh_workspace {
        let mut initial = settings.get().clone();
        initial.general.setup_complete = false;
        settings.save(initial)?;
    }
    Ok((sessions, settings))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_preserves_existing_data_but_prefers_an_existing_conxol_directory() {
        let root = tempfile::tempdir().expect("temporary app data");
        let current = root.path().join("com.othmane.conxol");
        let legacy = root.path().join("com.othmane.mobarust");
        assert_eq!(compatible_app_data_dir(current.clone()), current);
        std::fs::create_dir(&legacy).unwrap();
        assert_eq!(compatible_app_data_dir(current.clone()), legacy);
        std::fs::create_dir(&current).unwrap();
        assert_eq!(compatible_app_data_dir(current.clone()), legacy);
        let termix = root.path().join("com.othmane.termix");
        std::fs::create_dir(&termix).unwrap();
        assert_eq!(compatible_app_data_dir(current.clone()), termix);
        std::fs::write(current.join("sessions.json"), "{}").unwrap();
        assert_eq!(compatible_app_data_dir(current.clone()), current);
    }

    #[test]
    fn portable_mode_requires_a_regular_marker_beside_the_executable() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let executable = root.join("conxol");

        assert_eq!(portable_data_dir_for(&executable), None);
        fs::create_dir(root.join("portable.flag")).expect("create marker directory");
        assert_eq!(portable_data_dir_for(&executable), None);
        fs::remove_dir(root.join("portable.flag")).expect("remove marker directory");
        fs::write(root.join("portable.flag"), b"").expect("write marker");
        assert_eq!(
            portable_data_dir_for(&executable),
            Some(root.join("portable-data"))
        );
    }

    #[test]
    fn opening_a_fresh_workspace_persists_incomplete_setup_across_restarts() {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path();
        let active = resolve_workspace(base).unwrap();
        assert_eq!(active, base);
        let (_, settings) = open_stores(&active).unwrap();
        assert!(!settings.get().general.setup_complete);
        let (_, settings) = open_stores(&active).unwrap();
        assert!(!settings.get().general.setup_complete);

        let uuid = uuid::Uuid::new_v4();
        let id = format!("restored-{uuid}");
        let restored = base.join(&id);
        fs::create_dir(&restored).unwrap();
        fs::write(
            base.join(ACTIVE_WORKSPACE_FILE),
            serde_json::to_vec(&id).unwrap(),
        )
        .unwrap();
        fs::write(restored.join("workspace-lock.json"), b"null").unwrap();
        let active = resolve_workspace(base).unwrap();
        assert_eq!(active, restored);
        let (_, settings) = open_stores(&active).unwrap();
        assert!(settings.get().general.setup_complete);
        assert!(!restored.join("settings.json").exists());
    }
}
