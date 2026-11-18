//! Embeds the application manifest (visual styles, per-monitor DPI, long
//! paths) into rivet.exe, and delay-loads DLLs the window doesn't need to
//! appear: the shell (dialogs, drop handling, "open folder"), COM, and the
//! TLS stack (only used once a job starts). That keeps start-up time and idle
//! memory down; each loads on first use. ws2_32 is not delay-loaded: both
//! the standard library and windows-sys import it, and MSVC's delay-load
//! helper faults on the second import table for the same DLL.

fn main() {
    println!("cargo:rerun-if-changed=rivet.manifest");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let m = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap())
            .join("rivet.manifest");
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}", m.display());
        for dll in [
            "shell32.dll",
            "comdlg32.dll",
            "ole32.dll",
            "combase.dll",
            "secur32.dll",
            "crypt32.dll",
            "powrprof.dll",
        ] {
            println!("cargo:rustc-link-arg-bins=/DELAYLOAD:{dll}");
        }
        println!("cargo:rustc-link-arg-bins=delayimp.lib");
        // The unit-test build of the binary uses fewer DLLs; no warning for that.
        println!("cargo:rustc-link-arg-bins=/IGNORE:4199");
    }
}
