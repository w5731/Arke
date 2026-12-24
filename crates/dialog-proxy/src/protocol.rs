// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! JSON wire format between `arke_dialog.dll` and `arke.exe --dialog`.

use serde::{Deserialize, Serialize};

/// Which kind of dialog the calling program asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DialogMode {
    /// Pick one or more existing files.
    Open,
    /// Pick a path to save a file to.
    Save,
    /// Pick a folder (`FOS_PICKFOLDERS`).
    Folder,
}

/// One entry in the file type filter dropdown (`COMDLG_FILTERSPEC`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTypeSpec {
    /// Human-readable label (e.g. `"Images"`).
    pub name: String,
    /// Semicolon-separated wildcard patterns (e.g. `"*.png;*.jpg"`).
    pub pattern: String,
}

/// Request written to `arke.exe --dialog`'s stdin as one JSON line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors Win32 FILEOPENDIALOGOPTIONS flags"
)]
pub struct DialogRequest {
    /// Open, save, or pick folder.
    pub mode: DialogMode,
    /// Calling window handle, if any.
    pub owner: Option<isize>,
    /// Custom dialog title.
    pub title: Option<String>,
    /// Custom confirm button label.
    pub ok_label: Option<String>,
    /// Custom file name label.
    pub file_name_label: Option<String>,
    /// Explicit initial folder (`SetFolder`).
    pub folder: Option<String>,
    /// Default initial folder (`SetDefaultFolder`).
    pub default_folder: Option<String>,
    /// Initial file name (`SetFileName`).
    pub file_name: Option<String>,
    /// Default extension without leading dot (`SetDefaultExtension`).
    pub default_ext: Option<String>,
    /// File type filters (`SetFileTypes`).
    pub file_types: Vec<FileTypeSpec>,
    /// 1-based selected filter index (`SetFileTypeIndex`).
    pub file_type_index: u32,
    /// Allow selecting multiple files (`FOS_ALLOWMULTISELECT`).
    pub multi_select: bool,
    /// Show hidden items (`FOS_FORCESHOWHIDDEN`).
    pub show_hidden: bool,
    /// Confirm before overwriting an existing file (`FOS_OVERWRITEPROMPT`).
    pub overwrite_prompt: bool,
    /// Require selected file to exist (`FOS_FILEMUSTEXIST`).
    pub file_must_exist: bool,
    /// Require parent folder to exist (`FOS_PATHMUSTEXIST`).
    pub path_must_exist: bool,
    /// Prompt when creating a new file (`FOS_CREATEPROMPT`).
    pub create_prompt: bool,
    /// Restrict results to file system paths (`FOS_FORCEFILESYSTEM`).
    pub force_filesystem: bool,
    /// Add chosen items to Recent (`!FOS_DONTADDTORECENT`).
    pub add_to_recent: bool,
}

/// Reply written to `arke.exe --dialog`'s stdout as one JSON line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DialogReply {
    /// User confirmed one or more paths.
    Selected {
        /// Selected file or folder paths.
        paths: Vec<String>,
        /// 1-based active filter index when confirmed.
        file_type_index: u32,
    },
    /// User cancelled the dialog.
    Cancelled,
    /// Fall back to Windows' native `comdlg32.dll` dialog.
    Fallback,
}
