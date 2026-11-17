//! rivet.exe: native GUI. Placeholder until milestone (g). It exists now so
//! the two-executable layout and its size are tracked from the start.
#![windows_subsystem = "windows"]

#[cfg(windows)]
fn main() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONINFORMATION, MB_OK, MessageBoxW};
    let w = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let text = w(&format!(
        "Rivet {}\n\nThe graphical installer arrives in milestone (g).\nUse rivet-cli.exe for now:\n\n  rivet-cli <URL> --dest <DIR>",
        env!("CARGO_PKG_VERSION")
    ));
    let title = w("Rivet");
    // Keep the engine linked so size measurements reflect the real dependency set.
    let _ = rivet_core::download::DownloadSpec::new("", "");
    // SAFETY: valid NUL-terminated UTF-16 strings.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("The Rivet GUI is Windows-only for now; use rivet-cli.");
}
