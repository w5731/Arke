// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Keeps the per-user file dialog proxy (`arke_core::dialog_handler`, `arke_dialog.dll`) in step
//! with Settings › Integration › "Replace Windows Open/Save dialogs with Arke", and implements
//! `arke --restore-dialog`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arke_core::dialog_handler::{self, BackupStore, FileBackup, PROXY_DLL_NAME};
use arke_core::folder_handler::Registry;
use gpui::{App, Entity};

use crate::settings::SettingsStore;

/// CLI flag to remove the file dialog proxy registration and turn the setting off.
pub(crate) const RESTORE_ARG: &str = "--restore-dialog";

/// Registers and restores `arke_dialog.dll` under `HKCU\Software\Classes\CLSID`.
pub(crate) struct Handler {
    registry: Arc<dyn Registry>,
    backup: Arc<dyn BackupStore>,
    dll: PathBuf,
}

impl Handler {
    /// Returns the real handler for the current user account and executable directory, or `None`
    /// in portable mode or when disabled by the environment.
    pub(crate) fn real() -> Option<Self> {
        if !super::folder_handler::shell_allowed() {
            log::info!("dialog handler: disabled by the environment");
            return None;
        }
        let exe = crate::paths::own_exe().ok()?;
        let dll = exe.parent()?.join(PROXY_DLL_NAME);
        let dir = crate::settings::default_path()?.parent()?.to_path_buf();
        Some(Self::new(
            Arc::new(super::registry::UserRegistry),
            Arc::new(FileBackup(dir.join(dialog_handler::BACKUP_FILE))),
            dll,
        ))
    }

    pub(crate) fn new(
        registry: Arc<dyn Registry>,
        backup: Arc<dyn BackupStore>,
        dll: PathBuf,
    ) -> Self {
        Self {
            registry,
            backup,
            dll,
        }
    }

    /// Ensures the registry matches `wanted`: enables when `wanted` is true and the proxy DLL
    /// exists beside `arke.exe`; restores otherwise.
    pub(crate) fn sync(&self, wanted: bool) {
        if wanted {
            if !self.dll.is_file() {
                log::warn!(
                    "dialog handler: {} not found beside arke.exe; keeping Windows dialogs",
                    self.dll.display()
                );
                return;
            }
            match dialog_handler::register(&*self.registry, &*self.backup, &self.dll) {
                Ok(0) => log::info!(
                    "dialog handler: already registered for {}",
                    self.dll.display()
                ),
                Ok(written) => log::info!(
                    "dialog handler: wrote {written} values for {}",
                    self.dll.display()
                ),
                Err(err) => log::warn!("dialog handler: cannot register: {err}"),
            }
        } else if dialog_handler::is_registered(&*self.registry)
            || matches!(self.backup.load(), Ok(Some(_)))
        {
            self.restore();
        }
    }

    /// Restores the registry keys modified by [`Self::sync`] and removes the backup file.
    pub(crate) fn restore(&self) -> bool {
        match dialog_handler::restore(&*self.registry, &*self.backup) {
            Ok(count) => {
                log::info!("dialog handler: restored {count} entries");
                true
            }
            Err(err) => {
                log::warn!("dialog handler: cannot restore: {err}");
                false
            }
        }
    }
}

/// Whether `arke_dialog.dll` sits beside the current executable.
pub(crate) fn proxy_dll_present() -> bool {
    crate::paths::own_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(PROXY_DLL_NAME)))
        .is_some_and(|path| Path::is_file(&path))
}

/// Watches Settings › "Replace Windows Open/Save dialogs with Arke" on a background thread.
pub(crate) fn follow_setting(store: &Entity<SettingsStore>, handler: Handler, cx: &mut App) {
    let (tx, rx) = flume::unbounded::<bool>();
    let _ = std::thread::Builder::new()
        .name("dialog-handler".into())
        .spawn(move || {
            while let Ok(mut wanted) = rx.recv() {
                while let Ok(newer) = rx.try_recv() {
                    wanted = newer;
                }
                handler.sync(wanted);
            }
        });
    let mut last: Option<bool> = None;
    let mut send = move |store: &SettingsStore| {
        if !store.loaded {
            return;
        }
        let wanted = store.settings.replace_file_dialogs && !crate::paths::is_portable();
        if last == Some(wanted) {
            return;
        }
        last = Some(wanted);
        let _ = tx.send(wanted);
    };
    send(store.read(cx));
    cx.observe(store, move |store, cx| send(store.read(cx)))
        .detach();
}

/// Undoes the registration from the uninstaller (`uninstall.rs`) or `--restore-dialog`.
pub(crate) fn restore_cli() -> std::process::ExitCode {
    if let Some(handler) = Handler::real() {
        let _ = handler.restore();
    }
    if let Some(path) = crate::settings::default_path()
        && let Ok(bytes) = std::fs::read(&path)
        && let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&bytes)
        && let Some(obj) = value.as_object_mut()
        && obj.get("replace_file_dialogs") == Some(&serde_json::Value::Bool(true))
    {
        obj.insert(
            "replace_file_dialogs".to_owned(),
            serde_json::Value::Bool(false),
        );
        if let Ok(out) = serde_json::to_vec_pretty(&value) {
            let _ = std::fs::write(path, out);
        }
    }
    std::process::ExitCode::SUCCESS
}
