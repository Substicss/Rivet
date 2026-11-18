//! Standard dialogs (open file, pick folder, save file) and a window
//! snapshot to a .bmp (for automated visual checks).

use crate::ui::{from_wide, wide};
use std::path::{Path, PathBuf};
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows_sys::Win32::UI::Controls::Dialogs::*;
use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect;

fn filter(parts: &[&str]) -> Vec<u16> {
    let mut v: Vec<u16> = Vec::new();
    for p in parts {
        v.extend(p.encode_utf16());
        v.push(0);
    }
    v.push(0);
    v
}

pub fn open_file(owner: HWND) -> Option<PathBuf> {
    let f = filter(&[
        "Archives and torrents",
        "*.zip;*.7z;*.tar;*.tgz;*.gz;*.txz;*.xz;*.tzst;*.zst;*.torrent",
        "All files",
        "*.*",
    ]);
    let mut buf = vec![0u16; 32768];
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: f.as_ptr(),
        lpstrFile: buf.as_mut_ptr(),
        nMaxFile: buf.len() as u32,
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_EXPLORER | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    // SAFETY: the struct and buffers outlive the call.
    (unsafe { GetOpenFileNameW(&mut ofn) } != 0).then(|| PathBuf::from(from_wide(&buf)))
}

pub fn save_csv(owner: HWND, name: &str) -> Option<PathBuf> {
    save_file(owner, name, "CSV (comma-separated)", "*.csv", "csv")
}

pub fn save_preset(owner: HWND) -> Option<PathBuf> {
    save_file(
        owner,
        "my-install.rivet.toml",
        "Rivet presets",
        "*.rivet.toml;*.toml",
        "toml",
    )
}

pub fn open_preset(owner: HWND) -> Option<PathBuf> {
    let f = filter(&["Rivet presets", "*.rivet.toml;*.toml", "All files", "*.*"]);
    let mut buf = vec![0u16; 32768];
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: f.as_ptr(),
        lpstrFile: buf.as_mut_ptr(),
        nMaxFile: buf.len() as u32,
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_EXPLORER | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    // SAFETY: the struct and buffers outlive the call.
    (unsafe { GetOpenFileNameW(&mut ofn) } != 0).then(|| PathBuf::from(from_wide(&buf)))
}

fn save_file(owner: HWND, name: &str, label: &str, pattern: &str, ext: &str) -> Option<PathBuf> {
    let f = filter(&[label, pattern]);
    let mut buf = vec![0u16; 32768];
    for (i, c) in name.encode_utf16().enumerate().take(buf.len() - 1) {
        buf[i] = c;
    }
    let ext = wide(ext);
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: f.as_ptr(),
        lpstrFile: buf.as_mut_ptr(),
        nMaxFile: buf.len() as u32,
        lpstrDefExt: ext.as_ptr(),
        Flags: OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_EXPLORER | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    // SAFETY: the struct and buffers outlive the call.
    (unsafe { GetSaveFileNameW(&mut ofn) } != 0).then(|| PathBuf::from(from_wide(&buf)))
}

pub fn pick_folder(owner: HWND) -> Option<PathBuf> {
    use windows_sys::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree,
    };
    use windows_sys::Win32::UI::Shell::{
        BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW, SHBrowseForFolderW,
        SHGetPathFromIDListW,
    };
    let title = wide("Install to:");
    let mut name = vec![0u16; 260];
    let bi = BROWSEINFOW {
        hwndOwner: owner,
        pszDisplayName: name.as_mut_ptr(),
        lpszTitle: title.as_ptr(),
        ulFlags: BIF_NEWDIALOGSTYLE | BIF_RETURNONLYFSDIRS,
        ..Default::default()
    };
    // SAFETY: COM is initialised for this (UI) thread once; the dialog
    // structures outlive the calls; the PIDL is freed with CoTaskMemFree.
    unsafe {
        CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let pidl = SHBrowseForFolderW(&bi);
        if pidl.is_null() {
            return None;
        }
        let mut path = vec![0u16; 32768];
        let ok = SHGetPathFromIDListW(pidl, path.as_mut_ptr());
        CoTaskMemFree(pidl as *const _);
        (ok != 0).then(|| PathBuf::from(from_wide(&path)))
    }
}

/// Render the whole window (with its frame) into a 32-bit .bmp.
pub fn snapshot(h: HWND, out: &Path) -> std::io::Result<()> {
    // SAFETY: standard GDI capture with objects released before return.
    unsafe {
        let mut r: RECT = std::mem::zeroed();
        GetWindowRect(h, &mut r);
        let (w, ht) = (r.right - r.left, r.bottom - r.top);
        let screen = GetDC(std::ptr::null_mut());
        let mem = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, w, ht);
        let old = SelectObject(mem, bmp as _);
        PrintWindow(h, mem, 2 as PRINT_WINDOW_FLAGS); // PW_RENDERFULLCONTENT
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -ht,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..std::mem::zeroed()
            },
            ..std::mem::zeroed()
        };
        let mut px = vec![0u8; (w * ht * 4) as usize];
        GetDIBits(
            mem,
            bmp,
            0,
            ht as u32,
            px.as_mut_ptr().cast(),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        SelectObject(mem, old);
        DeleteObject(bmp as _);
        DeleteDC(mem);
        ReleaseDC(std::ptr::null_mut(), screen);
        // BMP: file header + info header + bottom-up rows (we wrote top-down,
        // which a negative height expresses).
        let mut f = Vec::with_capacity(54 + px.len());
        let size = 54 + px.len() as u32;
        f.extend_from_slice(b"BM");
        f.extend_from_slice(&size.to_le_bytes());
        f.extend_from_slice(&0u32.to_le_bytes());
        f.extend_from_slice(&54u32.to_le_bytes());
        f.extend_from_slice(&40u32.to_le_bytes());
        f.extend_from_slice(&w.to_le_bytes());
        f.extend_from_slice(&(-ht).to_le_bytes());
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&32u16.to_le_bytes());
        f.extend_from_slice(&[0u8; 24]);
        f.extend_from_slice(&px);
        std::fs::write(out, f)
    }
}
