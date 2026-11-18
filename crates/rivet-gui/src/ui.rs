//! Thin Win32 helpers: strings, control creation, fonts, painting, dark mode.

use std::cell::RefCell;
use std::collections::HashMap;
use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DT_END_ELLIPSIS,
    DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DrawTextW, FillRect, HBRUSH, HDC, HFONT, SelectObject,
    SetBkMode, SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::UI::Controls::SetWindowTheme;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, GetWindowTextLengthW, GetWindowTextW, SendMessageW, SetWindowTextW, WM_SETFONT,
};

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

pub fn from_wide(b: &[u16]) -> String {
    let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf16_lossy(&b[..n])
}

pub fn send(h: HWND, msg: u32, w: usize, l: isize) -> isize {
    // SAFETY: plain message send; callers pass parameters valid for `msg`.
    unsafe { SendMessageW(h, msg, w as WPARAM, l as LPARAM) }
}

pub fn get_text(h: HWND) -> String {
    // SAFETY: buffer sized from the reported length (+1 for the NUL).
    unsafe {
        let n = GetWindowTextLengthW(h).max(0) as usize;
        let mut buf = vec![0u16; n + 1];
        GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32);
        from_wide(&buf)
    }
}

pub fn set_text(h: HWND, s: &str) {
    if get_text(h) == s {
        return;
    }
    let w = wide(s);
    // SAFETY: NUL-terminated string.
    unsafe { SetWindowTextW(h, w.as_ptr()) };
}

/// Create a child control. `id` becomes its control ID.
pub fn child(class: &str, text: &str, style: u32, ex: u32, parent: HWND, id: u16) -> HWND {
    let c = wide(class);
    let t = wide(text);
    // SAFETY: valid class/text strings; parent is a live window.
    unsafe {
        CreateWindowExW(
            ex,
            c.as_ptr(),
            t.as_ptr(),
            style,
            0,
            0,
            10,
            10,
            parent,
            id as usize as _,
            GetModuleHandleW(std::ptr::null()),
            std::ptr::null(),
        )
    }
}

pub fn set_font(h: HWND, f: HFONT) {
    send(h, WM_SETFONT, f as usize, 1);
}

/// Segoe UI at `pt` points for `dpi`.
pub fn font(pt: i32, weight: i32, dpi: u32) -> HFONT {
    let face = wide("Segoe UI");
    let h = -(pt * dpi as i32 + 36) / 72;
    // SAFETY: valid face name; all other parameters are plain values.
    unsafe {
        CreateFontW(
            h,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            0,
            0,
            CLEARTYPE_QUALITY as u32,
            0,
            face.as_ptr(),
        )
    }
}

thread_local! {
    static BRUSHES: RefCell<HashMap<u32, HBRUSH>> = RefCell::new(HashMap::new());
}

/// A cached solid brush for `0xRRGGBB` (kept for the app's lifetime).
pub fn brush(c: u32) -> HBRUSH {
    BRUSHES.with(|b| {
        *b.borrow_mut()
            .entry(c)
            // SAFETY: plain GDI object creation.
            .or_insert_with(|| unsafe { CreateSolidBrush(crate::theme::cref(c)) })
    })
}

pub fn fill(hdc: HDC, r: &RECT, c: u32) {
    // SAFETY: valid DC and rect.
    unsafe { FillRect(hdc, r, brush(c)) };
}

pub fn rect(x: i32, y: i32, w: i32, h: i32) -> RECT {
    RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    }
}

/// Draw one line of text in `r` (vertically centred, ellipsis if too long).
pub fn text(hdc: HDC, s: &str, r: &RECT, color: u32, f: HFONT, extra: u32) {
    if s.is_empty() {
        // An empty Vec's pointer is dangling, and DrawTextW reads it anyway.
        return;
    }
    let w: Vec<u16> = s.encode_utf16().collect();
    let mut r = *r;
    // SAFETY: valid DC, font and rect; text length passed explicitly.
    unsafe {
        let old = SelectObject(hdc, f as _);
        SetBkMode(hdc, TRANSPARENT as i32);
        SetTextColor(hdc, crate::theme::cref(color));
        DrawTextW(
            hdc,
            w.as_ptr(),
            w.len() as i32,
            &mut r,
            DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS | extra,
        );
        SelectObject(hdc, old);
    }
}

/// Dark title bar (Windows 10 20H1+ / 11).
pub fn dark_title(h: HWND, dark: bool) {
    let v: i32 = dark as i32;
    // SAFETY: documented attribute with a BOOL-sized value.
    unsafe {
        DwmSetWindowAttribute(
            h,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            (&v as *const i32).cast(),
            4,
        );
    }
}

/// Let common controls (scrollbars, edit/combo borders) use their dark
/// themes. Uses uxtheme's SetPreferredAppMode (ordinal 135, Windows 10
/// 1903+); without it controls simply stay light.
pub fn allow_dark_app(dark: bool) {
    let name = wide("uxtheme.dll");
    // SAFETY: uxtheme is a system DLL; the ordinal's signature is
    // `int (int mode)`. GetProcAddress returns None if it's missing.
    unsafe {
        let m = LoadLibraryW(name.as_ptr());
        if m.is_null() {
            return;
        }
        if let Some(f) = GetProcAddress(m, 135usize as *const u8) {
            let set: extern "system" fn(i32) -> i32 = std::mem::transmute(f);
            set(if dark { 1 } else { 0 });
        }
    }
}

/// Theme a common control for dark or light mode.
pub fn theme(h: HWND, dark: bool, class: &str) {
    let app = wide(if dark {
        match class {
            "edit" | "combo" => "DarkMode_CFD",
            "header" => "DarkMode_ItemsView",
            _ => "DarkMode_Explorer",
        }
    } else {
        "Explorer"
    });
    // SAFETY: valid window and NUL-terminated theme name.
    unsafe { SetWindowTheme(h, app.as_ptr(), std::ptr::null()) };
}

pub fn scale(v: i32, dpi: u32) -> i32 {
    (v * dpi as i32 + 48) / 96
}
