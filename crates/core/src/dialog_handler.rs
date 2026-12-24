// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Per-user registration of Arke's COM file dialog proxy (`arke_dialog.dll`), with exact backup
//! and restore of any pre-existing `HKCU\Software\Classes\CLSID` values.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::folder_handler::{Error, RegValue, Registry};

/// `CLSID_FileOpenDialog`.
pub const FILE_OPEN_CLSID: &str = "{DC1C5A9C-E88A-4dde-A5A1-60F82A20AEF7}";
/// `CLSID_FileSaveDialog`.
pub const FILE_SAVE_CLSID: &str = "{C0B4E2F3-BA21-4773-8DBA-335EC946EB8B}";
/// File name of the proxy DLL placed beside `arke.exe`.
pub const PROXY_DLL_NAME: &str = "arke_dialog.dll";
/// Backup file name inside Arke's settings folder.
pub const BACKUP_FILE: &str = "dialog-handler-backup.json";

/// The two `InprocServer32` keys Arke manages under `HKCU\Software\Classes\CLSID`.
pub fn clsid_server_keys() -> [String; 2] {
    [
        format!(r"Software\Classes\CLSID\{FILE_OPEN_CLSID}\InprocServer32"),
        format!(r"Software\Classes\CLSID\{FILE_SAVE_CLSID}\InprocServer32"),
    ]
}

/// Saved previous state for one registry value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedValue {
    /// Whether the parent key existed before Arke wrote to it.
    pub key_existed: bool,
    /// Previous value data, or `None` when the value did not exist.
    pub previous: Option<RegValue>,
}

/// Backup saved before the first write to `HKCU\Software\Classes\CLSID`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Backup {
    /// Map of `key\0value_name` -> saved previous state.
    pub entries: BTreeMap<String, SavedValue>,
}

/// Persistence abstraction for [`Backup`].
pub trait BackupStore: Send + Sync {
    /// Loads the saved backup, or `None` when none exists.
    fn load(&self) -> Result<Option<Backup>, Error>;
    /// Writes the backup atomically.
    fn save(&self, backup: &Backup) -> Result<(), Error>;
    /// Removes the backup file.
    fn remove(&self) -> Result<(), Error>;
}

/// File-backed [`BackupStore`].
pub struct FileBackup(pub std::path::PathBuf);

impl BackupStore for FileBackup {
    fn load(&self) -> Result<Option<Backup>, Error> {
        let bytes = match std::fs::read(&self.0) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(Error::Backup(err.to_string())),
        };
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|err| Error::Backup(err.to_string()))
    }

    fn save(&self, backup: &Backup) -> Result<(), Error> {
        if let Some(parent) = self.0.parent() {
            std::fs::create_dir_all(parent).map_err(|err| Error::Backup(err.to_string()))?;
        }
        let bytes =
            serde_json::to_vec_pretty(backup).map_err(|err| Error::Backup(err.to_string()))?;
        std::fs::write(&self.0, bytes).map_err(|err| Error::Backup(err.to_string()))
    }

    fn remove(&self) -> Result<(), Error> {
        match std::fs::remove_file(&self.0) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(Error::Backup(err.to_string())),
        }
    }
}

/// Whether `value` names an `arke_dialog.dll` copy.
#[must_use]
pub fn is_proxy_path(value: &RegValue) -> bool {
    value.as_sz().is_some_and(|text| {
        Path::new(&text)
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case(PROXY_DLL_NAME))
    })
}

fn entry_id(key: &str, value: &str) -> String {
    format!("{key}\0{value}")
}

fn split_entry_id(id: &str) -> Option<(&str, &str)> {
    id.split_once('\0')
}

/// Registers `dll` as the per-user handler for `CLSID_FileOpenDialog` and `CLSID_FileSaveDialog`.
/// Saves any pre-existing values before writing so [`restore`] can undo every change exactly.
pub fn register(
    registry: &dyn Registry,
    backup_store: &dyn BackupStore,
    dll: &Path,
) -> Result<usize, Error> {
    let dll_text = dll.to_string_lossy().into_owned();
    let mut backup = backup_store.load()?.unwrap_or_default();
    let mut changed = false;
    let mut written = 0usize;
    let specs = [
        ("", RegValue::sz(&dll_text)),
        ("ThreadingModel", RegValue::sz("Apartment")),
    ];
    for key in clsid_server_keys() {
        if !key.starts_with(r"Software\Classes\") {
            return Err(Error::Outside(key));
        }
        let key_existed = registry.key_exists(&key)?;
        for (value, target) in &specs {
            let id = entry_id(&key, value);
            let current = registry.read(&key, value)?;
            if let std::collections::btree_map::Entry::Vacant(slot) = backup.entries.entry(id) {
                let ours = value.is_empty() && current.as_ref().is_some_and(is_proxy_path);
                if !ours {
                    slot.insert(SavedValue {
                        key_existed,
                        previous: current.clone(),
                    });
                    changed = true;
                }
            }
            if current.as_ref() != Some(target) {
                registry.write(&key, value, target)?;
                written += 1;
            }
        }
    }
    if changed {
        backup_store.save(&backup)?;
    }
    Ok(written)
}

/// Restores the registry keys modified by [`register`] and removes the backup file.
pub fn restore(registry: &dyn Registry, backup_store: &dyn BackupStore) -> Result<usize, Error> {
    let mut restored = 0usize;
    if let Some(backup) = backup_store.load()? {
        for (id, saved) in &backup.entries {
            let Some((key, value)) = split_entry_id(id) else {
                continue;
            };
            if !key.starts_with(r"Software\Classes\") {
                return Err(Error::Outside(key.to_owned()));
            }
            if value.is_empty()
                && registry
                    .read(key, value)?
                    .is_some_and(|now| !is_proxy_path(&now))
            {
                continue;
            }
            match &saved.previous {
                Some(prev) => registry.write(key, value, prev)?,
                None => registry.delete_value(key, value)?,
            }
            restored += 1;
        }
    } else {
        // No backup file: still clean up entries pointing at `arke_dialog.dll`.
        for key in clsid_server_keys() {
            let current = registry.read(&key, "")?;
            if current.as_ref().is_some_and(is_proxy_path) {
                registry.delete_value(&key, "")?;
                registry.delete_value(&key, "ThreadingModel")?;
                restored += 1;
            }
        }
    }
    for key in clsid_server_keys() {
        let _ = registry.delete_key_if_empty(&key)?;
        if let Some(parent) = key.strip_suffix(r"\InprocServer32") {
            let _ = registry.delete_key_if_empty(parent)?;
        }
    }
    backup_store.remove()?;
    Ok(restored)
}

/// Whether the current user's registry points either file dialog CLSID at `arke_dialog.dll`.
#[must_use]
pub fn is_registered(registry: &dyn Registry) -> bool {
    clsid_server_keys().iter().any(|key| {
        registry
            .read(key, "")
            .ok()
            .flatten()
            .is_some_and(|v| is_proxy_path(&v))
    })
}

/// Returns a `REG_SZ` check helper used by tests.
#[cfg(test)]
fn sz(s: &str) -> RegValue {
    RegValue::sz(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folder_handler::MemoryRegistry;
    use parking_lot::Mutex;

    #[derive(Default)]
    struct MemBackup(Mutex<Option<Backup>>);

    impl BackupStore for MemBackup {
        fn load(&self) -> Result<Option<Backup>, Error> {
            Ok(self.0.lock().clone())
        }
        fn save(&self, backup: &Backup) -> Result<(), Error> {
            *self.0.lock() = Some(backup.clone());
            Ok(())
        }
        fn remove(&self) -> Result<(), Error> {
            *self.0.lock() = None;
            Ok(())
        }
    }

    #[test]
    fn register_and_restore_clean_up_empty_keys() {
        let reg = MemoryRegistry::default();
        let backup = MemBackup::default();
        let dll = Path::new(r"C:\Tools\arke_dialog.dll");
        assert!(!is_registered(&reg));
        assert!(register(&reg, &backup, dll).unwrap() > 0);
        assert!(is_registered(&reg));
        for key in clsid_server_keys() {
            assert_eq!(
                reg.read(&key, "").unwrap(),
                Some(sz(r"C:\Tools\arke_dialog.dll"))
            );
            assert_eq!(
                reg.read(&key, "ThreadingModel").unwrap(),
                Some(sz("Apartment"))
            );
        }
        // Idempotent repeat write.
        assert_eq!(register(&reg, &backup, dll).unwrap(), 0);
        restore(&reg, &backup).unwrap();
        assert!(!is_registered(&reg));
        for key in clsid_server_keys() {
            assert!(!reg.key_exists(&key).unwrap());
        }
        assert!(backup.load().unwrap().is_none());
    }

    #[test]
    fn preserves_previous_values_on_restore() {
        let reg = MemoryRegistry::default();
        let backup = MemBackup::default();
        let keys = clsid_server_keys();
        reg.write(&keys[0], "", &sz(r"C:\Other\custom.dll"))
            .unwrap();
        reg.write(&keys[0], "ThreadingModel", &sz("Free")).unwrap();
        register(&reg, &backup, Path::new(r"C:\Arke\arke_dialog.dll")).unwrap();
        restore(&reg, &backup).unwrap();
        assert_eq!(
            reg.read(&keys[0], "").unwrap(),
            Some(sz(r"C:\Other\custom.dll"))
        );
        assert_eq!(
            reg.read(&keys[0], "ThreadingModel").unwrap(),
            Some(sz("Free"))
        );
        assert!(!reg.key_exists(&keys[1]).unwrap());
    }
}
