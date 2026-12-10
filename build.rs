//! Embeds the Snippy icon and version info into the Windows executable.
fn main() {
    println!("cargo:rerun-if-changed=assets/snippy.ico");
    println!("cargo:rerun-if-changed=assets/snippy.manifest");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        // Full file details and a standard manifest: programs without them look more
        // suspicious to antivirus heuristics.
        res.set_icon("assets/snippy.ico")
            .set_manifest_file("assets/snippy.manifest")
            .set("FileDescription", "Snippy - screen snipping and recording")
            .set("ProductName", "Snippy")
            .set("CompanyName", "Snippy")
            .set("LegalCopyright", "Copyright (c) 2026 Snippy contributors")
            .set("OriginalFilename", "snippy.exe")
            .set("InternalName", "snippy")
            .set("Comments", "Open source: https://github.com/briankass/Snippy");
        if let Err(e) = res.compile() {
            // Don't fail the build over an icon (e.g. no resource compiler available).
            println!("cargo:warning=couldn't embed the app icon: {e}");
        }
    }
}
