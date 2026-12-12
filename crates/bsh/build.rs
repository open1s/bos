//! Rebuild when a locale file changes.

fn main() {
    println!("cargo:rerun-if-changed=locales/en.yml");
    println!("cargo:rerun-if-changed=locales/zh.yml");
    println!("cargo:rerun-if-changed=locales");
    println!("cargo:rerun-if-changed=src/assets/bos-harness-icon.ico");

    #[cfg(windows)]
    embed_windows_resources();
}

/// Compile the icon and version metadata into the Windows executable.
#[cfg(windows)]
fn embed_windows_resources() {
    let mut resource = winresource::WindowsResource::new();
    resource.set_icon("src/assets/bos-harness-icon.ico");
    resource.set("ProductName", "BSH");
    resource.set("FileDescription", "BOS Harness");
    resource.set("CompanyName", "BrickOS Team");
    resource.set("LegalCopyright", "Copyright (c) 2026 open1s");
    resource.set("FileVersion", env!("CARGO_PKG_VERSION"));
    resource.set("ProductVersion", env!("CARGO_PKG_VERSION"));
    if let Err(error) = resource.compile() {
        panic!("embed Windows resources: {error}");
    }
}
