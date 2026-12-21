fn main() {
    tauri_build::build();

    #[cfg(windows)]
    {
        // 1. Link Windows resources/manifest to binaries and tests so Common Controls v6 is activated
        //    (required by `rfd`/`TaskDialogIndirect` to prevent 0xc0000139 STATUS_ENTRYPOINT_NOT_FOUND).
        let out_dir = std::env::var("OUT_DIR").unwrap_or_default();
        let gnu_res = std::path::Path::new(&out_dir).join("libresource.a");
        if gnu_res.exists() {
            println!("cargo:rustc-link-arg={}", gnu_res.display());
        }
        // On Windows MSVC, `tauri_build` emits `resource.lib` only for `bins` via
        // `cargo:rustc-link-arg-bins`. Link it for integration tests (`tests/*.rs`) via
        // `rustc-link-arg-tests`, and expose `OUT_DIR` on the native library search path
        // so `src/lib.rs`'s `#[cfg(test)] #[link(name = "resource", kind = "dylib")]`
        // embeds the Common Controls v6 manifest in `p2pstud_lib` unit test binaries too
        // without duplicating the resource on `[[bin]]` targets.
        let msvc_res = std::path::Path::new(&out_dir).join("resource.lib");
        if msvc_res.exists() {
            println!("cargo:rustc-link-search=native={out_dir}");
            println!("cargo:rustc-link-arg-tests={}", msvc_res.display());
        }

        // 2. Under Windows GNU target, ensure GCC runtime library search path is provided
        if std::env::var("TARGET")
            .map(|t| t.contains("windows-gnu"))
            .unwrap_or(false)
        {
            if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
                let winlibs = std::path::Path::new(&local_app_data)
                    .join("Microsoft\\WinGet\\Packages\\BrechtSanders.WinLibs.POSIX.UCRT_Microsoft.Winget.Source_8wekyb3d8bbwe\\mingw64\\lib\\gcc\\x86_64-w64-mingw32\\16.2.0");
                if winlibs.exists() {
                    println!("cargo:rustc-link-search=native={}", winlibs.display());
                }
            }
        }
    }
}
