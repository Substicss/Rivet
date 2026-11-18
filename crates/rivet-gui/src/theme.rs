//! Colours for light and dark mode (following the system setting).
//! Colours are `0xRRGGBB`; [`cref`] converts for GDI.

#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub dark: bool,
    pub bg: u32,
    pub surface: u32,
    pub border: u32,
    pub text: u32,
    pub dim: u32,
    pub accent: u32,
    pub accent_hot: u32,
    pub accent_text: u32,
    pub error: u32,
    pub warn: u32,
    /// Process bar background.
    pub track: u32,
    pub pending: u32,
    pub download: u32,
    pub band_partial: u32,
    pub extract: u32,
    pub write: u32,
    pub done: u32,
    pub skipped: u32,
    pub failed: u32,
}

pub fn palette(dark: bool) -> Palette {
    if dark {
        Palette {
            dark,
            bg: 0x1f1f1f,
            surface: 0x2b2b2b,
            border: 0x3d3d3d,
            text: 0xf0f0f0,
            dim: 0xa0a0a0,
            accent: 0x3b82f6,
            accent_hot: 0x5b9bff,
            accent_text: 0xffffff,
            error: 0xff6b6b,
            warn: 0xf5b942,
            track: 0x262626,
            pending: 0x3a3a3a,
            download: 0x3b82f6,
            band_partial: 0x1e4b8f,
            extract: 0xf59e0b,
            write: 0xa78bfa,
            done: 0x22c55e,
            skipped: 0x4a4a4a,
            failed: 0xef4444,
        }
    } else {
        Palette {
            dark,
            bg: 0xf7f7f7,
            surface: 0xffffff,
            border: 0xd0d0d0,
            text: 0x1a1a1a,
            dim: 0x666666,
            accent: 0x2563eb,
            accent_hot: 0x1d4ed8,
            accent_text: 0xffffff,
            error: 0xc62828,
            warn: 0xa15c00,
            track: 0xe6e6e6,
            pending: 0xd4d4d4,
            download: 0x3b82f6,
            band_partial: 0xa8c7fa,
            extract: 0xf59e0b,
            write: 0x8b5cf6,
            done: 0x16a34a,
            skipped: 0xbdbdbd,
            failed: 0xdc2626,
        }
    }
}

/// `0xRRGGBB` -> GDI COLORREF (`0x00BBGGRR`).
pub const fn cref(c: u32) -> u32 {
    ((c & 0xff) << 16) | (c & 0xff00) | ((c >> 16) & 0xff)
}

/// Is the system in dark mode for apps? (Registry: AppsUseLightTheme = 0.)
#[cfg(windows)]
pub fn system_dark() -> bool {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    let key = crate::ui::wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let val = crate::ui::wide("AppsUseLightTheme");
    let mut data: u32 = 1;
    let mut len = 4u32;
    // SAFETY: valid strings, a u32 out-buffer with its size.
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            val.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut data as *mut u32).cast(),
            &mut len,
        )
    };
    r == 0 && data == 0
}

#[cfg(not(windows))]
pub fn system_dark() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colorref_swaps_red_and_blue() {
        assert_eq!(cref(0x112233), 0x332211);
    }

    #[test]
    fn stage_colours_are_distinct() {
        for dark in [false, true] {
            let p = palette(dark);
            let v = [p.pending, p.download, p.extract, p.write, p.done, p.failed];
            for (i, a) in v.iter().enumerate() {
                for b in &v[i + 1..] {
                    assert_ne!(a, b);
                }
            }
        }
    }
}
