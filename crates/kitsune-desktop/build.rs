//! Incrusta el icono y metadatos de Windows en `kitsune-gui.exe`.
//! En el resto de plataformas es un no-op.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(windows)]
    {
        let icon = std::path::Path::new("../../resources/icon.ico");
        println!("cargo:rerun-if-changed={}", icon.display());
        if !icon.exists() {
            println!(
                "cargo:warning=resources/icon.ico no existe; el .exe usará el icono por defecto"
            );
            return;
        }
        let mut res = winresource::WindowsResource::new();
        res.set_icon(icon.to_string_lossy().as_ref());
        res.set("ProductName", "Kitsune");
        res.set("FileDescription", "Kitsune — Agent Harness");
        res.set("CompanyName", "Kitsune contributors");
        res.set("LegalCopyright", "GPL-3.0-only");
        res.set("FileVersion", "0.1.0");
        res.set("ProductVersion", "0.1.0");
        if let Err(err) = res.compile() {
            println!("cargo:warning=no se pudo incrustar el icono de Windows: {err}");
        }
    }
}
