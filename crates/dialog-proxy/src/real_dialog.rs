// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Loads the real system `comdlg32.dll` directly (bypassing COM's registry lookup so we never
//! recurse back into `arke_dialog.dll`) and creates the authentic Windows file dialogs.

use std::ffi::c_void;
use std::sync::atomic::{AtomicPtr, Ordering};

use windows::Win32::Foundation::{CLASS_E_CLASSNOTAVAILABLE, E_FAIL, HMODULE};
use windows::Win32::System::Com::IClassFactory;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FILEOPENDIALOGOPTIONS, IFileDialog, IFileDialogEvents, IFileOpenDialog, IFileSaveDialog,
    IShellItem,
};
use windows::core::{GUID, HRESULT, Interface, PCWSTR, s};

use crate::protocol::FileTypeSpec;

type DllGetClassObjectFn =
    unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;

static COMDLG32: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

/// Loads `%SystemRoot%\System32\comdlg32.dll` once and keeps it loaded for the process lifetime.
fn comdlg32() -> windows::core::Result<HMODULE> {
    let cached = COMDLG32.load(Ordering::Acquire);
    if !cached.is_null() {
        return Ok(HMODULE(cached));
    }
    let mut buf = [0u16; 520];
    // SAFETY: `buf` is writable for `buf.len()` UTF-16 units.
    let len = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
    if len == 0 || len >= buf.len() {
        return Err(E_FAIL.into());
    }
    let mut path = String::from_utf16_lossy(&buf[..len]);
    if !path.ends_with('\\') {
        path.push('\\');
    }
    path.push_str("comdlg32.dll");
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is NUL-terminated and points to the system copy of `comdlg32.dll`.
    let module = unsafe { LoadLibraryW(PCWSTR(wide.as_ptr())) }?;
    if COMDLG32
        .compare_exchange(
            std::ptr::null_mut(),
            module.0,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        return Ok(HMODULE(COMDLG32.load(Ordering::Acquire)));
    }
    Ok(module)
}

/// Instantiates the genuine Windows dialog class from `System32\comdlg32.dll`.
pub(crate) fn create_real<T: Interface>(clsid: &GUID) -> windows::core::Result<T> {
    let module = comdlg32()?;
    // SAFETY: `module` is a loaded handle to `comdlg32.dll`, and the symbol name is NUL-terminated.
    let Some(proc_addr) = (unsafe { GetProcAddress(module, s!("DllGetClassObject")) }) else {
        return Err(CLASS_E_CLASSNOTAVAILABLE.into());
    };
    // SAFETY: `comdlg32.dll` exports `DllGetClassObject` with the standard COM signature.
    let get_class_object: DllGetClassObjectFn = unsafe { std::mem::transmute(proc_addr) };
    let mut raw_factory: *mut c_void = std::ptr::null_mut();
    // SAFETY: pointers are valid for the duration of the call.
    let hr = unsafe { get_class_object(clsid, &IClassFactory::IID, &raw mut raw_factory) };
    hr.ok()?;
    if raw_factory.is_null() {
        return Err(E_FAIL.into());
    }
    // SAFETY: `DllGetClassObject` returned an owning `IClassFactory` reference.
    let factory = unsafe { IClassFactory::from_raw(raw_factory) };
    // SAFETY: standard COM `CreateInstance` returning the requested interface.
    unsafe { factory.CreateInstance(None) }
}

/// Snapshot of dialog properties replayed onto the real Windows dialog on fallback.
pub(crate) struct ReplayState {
    pub(crate) options: Option<FILEOPENDIALOGOPTIONS>,
    pub(crate) title: Option<String>,
    pub(crate) ok_label: Option<String>,
    pub(crate) file_name_label: Option<String>,
    pub(crate) file_name: Option<String>,
    pub(crate) default_ext: Option<String>,
    pub(crate) file_types: Vec<FileTypeSpec>,
    pub(crate) file_type_index: u32,
    pub(crate) folder: Option<IShellItem>,
    pub(crate) default_folder: Option<IShellItem>,
    pub(crate) save_as_item: Option<IShellItem>,
    pub(crate) client_guid: Option<GUID>,
    pub(crate) site: Option<windows::core::IUnknown>,
    pub(crate) events: Vec<IFileDialogEvents>,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Applies captured state onto a real `IFileDialog`.
pub(crate) fn apply_common(real: &IFileDialog, state: &ReplayState) {
    if let Some(guid) = state.client_guid {
        // SAFETY: valid GUID copied by value.
        let _ = unsafe { real.SetClientGuid(&raw const guid) };
    }
    if let Some(options) = state.options {
        // SAFETY: valid option bitmask captured from the caller.
        let _ = unsafe { real.SetOptions(options) };
    }
    if !state.file_types.is_empty() {
        let wide_pairs: Vec<(Vec<u16>, Vec<u16>)> = state
            .file_types
            .iter()
            .map(|spec| (wide(&spec.name), wide(&spec.pattern)))
            .collect();
        let specs: Vec<COMDLG_FILTERSPEC> = wide_pairs
            .iter()
            .map(|(name, pattern)| COMDLG_FILTERSPEC {
                pszName: PCWSTR(name.as_ptr()),
                pszSpec: PCWSTR(pattern.as_ptr()),
            })
            .collect();
        // SAFETY: all wide buffers outlive the `SetFileTypes` call.
        let _ = unsafe { real.SetFileTypes(&specs) };
        if state.file_type_index > 0 {
            // SAFETY: 1-based index captured from the caller.
            let _ = unsafe { real.SetFileTypeIndex(state.file_type_index) };
        }
    }
    if let Some(title) = &state.title {
        let text = wide(title);
        // SAFETY: `text` is NUL-terminated and outlives the call.
        let _ = unsafe { real.SetTitle(PCWSTR(text.as_ptr())) };
    }
    if let Some(label) = &state.ok_label {
        let text = wide(label);
        // SAFETY: `text` is NUL-terminated and outlives the call.
        let _ = unsafe { real.SetOkButtonLabel(PCWSTR(text.as_ptr())) };
    }
    if let Some(label) = &state.file_name_label {
        let text = wide(label);
        // SAFETY: `text` is NUL-terminated and outlives the call.
        let _ = unsafe { real.SetFileNameLabel(PCWSTR(text.as_ptr())) };
    }
    if let Some(name) = &state.file_name {
        let text = wide(name);
        // SAFETY: `text` is NUL-terminated and outlives the call.
        let _ = unsafe { real.SetFileName(PCWSTR(text.as_ptr())) };
    }
    if let Some(ext) = &state.default_ext {
        let text = wide(ext);
        // SAFETY: `text` is NUL-terminated and outlives the call.
        let _ = unsafe { real.SetDefaultExtension(PCWSTR(text.as_ptr())) };
    }
    if let Some(folder) = &state.default_folder {
        // SAFETY: valid `IShellItem` retained by the caller state.
        let _ = unsafe { real.SetDefaultFolder(folder) };
    }
    if let Some(folder) = &state.folder {
        // SAFETY: valid `IShellItem` retained by the caller state.
        let _ = unsafe { real.SetFolder(folder) };
    }
    if let Some(site) = &state.site
        && let Ok(with_site) = real.cast::<windows::Win32::System::Ole::IObjectWithSite>()
    {
        // SAFETY: valid `IUnknown` retained by the caller state.
        let _ = unsafe { with_site.SetSite(site) };
    }
    for sink in &state.events {
        // SAFETY: valid `IFileDialogEvents` retained by the caller state.
        let _ = unsafe { real.Advise(sink) };
    }
}

/// Applies captured state onto a real `IFileOpenDialog`.
pub(crate) fn create_open_with_state(
    clsid: &GUID,
    state: &ReplayState,
) -> windows::core::Result<IFileOpenDialog> {
    let real: IFileOpenDialog = create_real(clsid)?;
    apply_common(&real.cast()?, state);
    Ok(real)
}

/// Applies captured state onto a real `IFileSaveDialog`.
pub(crate) fn create_save_with_state(
    clsid: &GUID,
    state: &ReplayState,
) -> windows::core::Result<IFileSaveDialog> {
    let real: IFileSaveDialog = create_real(clsid)?;
    apply_common(&real.cast()?, state);
    if let Some(item) = &state.save_as_item {
        // SAFETY: valid `IShellItem` retained by the caller state.
        let _ = unsafe { real.SetSaveAsItem(item) };
    }
    Ok(real)
}
