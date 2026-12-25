//! Selector nativo de carpeta de trabajo y de archivos multimedia.
//!
//! - Windows: `IFileOpenDialog` con `FOS_PICKFOLDERS` para carpetas y sin él
//!   (con filtros de imagen/vídeo) para medios (diálogo moderno estilo
//!   Explorador, con navegación, búsqueda y accesos rápidos).
//! - macOS: `osascript` con `choose folder` / `choose file`.
//! - Linux/otros: `zenity` y, como alternativa, `kdialog`.
//!
//! Las funciones son síncronas: el diálogo nativo bloquea el hilo de UI mientras
//! está abierto, igual que el resto de diálogos nativos de GPUI.

use std::path::{Path, PathBuf};

/// Abre el diálogo nativo de selección de carpeta (Windows: IFileOpenDialog con
/// FOS_PICKFOLDERS; macOS: osascript choose folder; Linux: zenity/kdialog).
/// Devuelve None si el usuario cancela o no hay diálogo disponible.
pub fn pick_folder(initial: Option<&Path>) -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        windows_pick(initial)
    }
    #[cfg(target_os = "macos")]
    {
        macos_pick(initial)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        linux_pick(initial)
    }
}

/// Abre el diálogo nativo de selección de un archivo multimedia (imagen y,
/// si `allow_video`, también vídeo). Devuelve `None` si el usuario cancela o
/// no hay diálogo disponible.
pub fn pick_media_file(initial: Option<&Path>, allow_video: bool) -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        windows_pick_media(initial, allow_video)
    }
    #[cfg(target_os = "macos")]
    {
        macos_pick_media(initial, allow_video)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        linux_pick_media(initial, allow_video)
    }
}

/// Filtros del diálogo de medios: `(etiqueta, extensiones separadas por ';')`.
/// En macOS los tipos se expresan como UTIs y no se usa esta tabla.
#[cfg(not(target_os = "macos"))]
fn media_filters(allow_video: bool) -> Vec<(&'static str, &'static str)> {
    let mut filters = vec![("Imágenes", "*.png;*.jpg;*.jpeg;*.webp;*.gif;*.bmp")];
    if allow_video {
        filters.push(("Vídeos", "*.mp4;*.webm;*.mov;*.mkv;*.avi"));
    }
    filters.push(("Todos los archivos", "*.*"));
    filters
}

/// Limpia la salida de un diálogo externo (saltos de línea, NUL, espacios en
/// los extremos) sin tocar espacios internos de la ruta.
fn clean_dialog_output(raw: &str) -> String {
    raw.trim_matches(|c: char| c.is_whitespace() || c == '\0')
        .to_string()
}

/// Quita el prefijo verbatim `\\?\` de Windows para mostrar rutas legibles.
fn strip_verbatim_prefix(raw: &str) -> &str {
    match raw.strip_prefix(r"\\?\") {
        Some(rest) if rest.len() > 2 => rest,
        _ => raw,
    }
}

/// Aísla la ruta final de la salida de un diálogo: limpia extremos y, si la
/// ruta no existe pero venía entre comillas (algunos backends las añaden),
/// las recorta y vuelve a comprobar.
fn resolve_dialog_path(raw: &str) -> Option<PathBuf> {
    let cleaned = clean_dialog_output(raw);
    if cleaned.is_empty() {
        return None;
    }
    let direct = PathBuf::from(strip_verbatim_prefix(&cleaned));
    if direct.exists() {
        return Some(direct);
    }
    let unquoted = cleaned.trim_matches('"').trim();
    if unquoted.is_empty() || unquoted == cleaned {
        return Some(direct);
    }
    let candidate = PathBuf::from(strip_verbatim_prefix(unquoted));
    if candidate.exists() {
        Some(candidate)
    } else {
        Some(direct)
    }
}

#[cfg(target_os = "windows")]
fn windows_pick(initial: Option<&Path>) -> Option<PathBuf> {
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
        CoInitializeEx, CoTaskMemFree, CoUninitialize, IBindCtx,
    };
    use windows::Win32::UI::Shell::{
        FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog,
        IShellItem, SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
    };
    use windows::core::HSTRING;

    /// Garantiza `CoUninitialize` solo cuando esta llamada inicializó COM.
    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: solo se crea tras un CoInitializeEx exitoso.
                unsafe { CoUninitialize() };
            }
        }
    }

    // SAFETY: todas las llamadas COM se hacen en el hilo de UI con COM
    // inicializado en modo apartment (o ya inicializado por GPUI) y los
    // punteros devueltos se liberan antes de salir de la función.
    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let owns_com = if hr.is_ok() {
            true
        } else if hr == RPC_E_CHANGED_MODE {
            // COM ya estaba inicializado en otro modo: no debemos desinicializar.
            false
        } else {
            return None;
        };
        let _com_guard = ComGuard(owns_com);

        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL).ok()?;

        if let Ok(current) = dialog.GetOptions() {
            let options = current | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST;
            let _ = dialog.SetOptions(options);
        }
        let _ = dialog.SetTitle(&HSTRING::from("Seleccionar carpeta de trabajo — Kitsune"));
        let _ = dialog.SetOkButtonLabel(&HSTRING::from("Seleccionar carpeta"));

        if let Some(dir) = initial.filter(|p| p.is_dir()) {
            let raw = dir.to_string_lossy();
            let cleaned = strip_verbatim_prefix(&raw);
            if let Ok(item) = SHCreateItemFromParsingName::<_, Option<&IBindCtx>, IShellItem>(
                &HSTRING::from(cleaned),
                None,
            ) {
                let _ = dialog.SetFolder(&item);
            }
        }

        // Err incluye cancelación (HRESULT 0x800704C7 = ERROR_CANCELLED).
        if dialog.Show(None).is_err() {
            return None;
        }

        let item = dialog.GetResult().ok()?;
        let name = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        // Copiamos el texto antes de liberar el buffer con CoTaskMemFree.
        let raw_text = name.to_string().ok();
        CoTaskMemFree(Some(name.0 as *const core::ffi::c_void));
        let text = raw_text?;
        resolve_dialog_path(&text)
    }
}

#[cfg(target_os = "windows")]
fn windows_pick_media(initial: Option<&Path>, allow_video: bool) -> Option<PathBuf> {
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
        CoInitializeEx, CoTaskMemFree, CoUninitialize, IBindCtx,
    };
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::{
        FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FileOpenDialog, IFileOpenDialog,
        IShellItem, SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
    };
    use windows::core::{HSTRING, PCWSTR};

    /// Garantiza `CoUninitialize` solo cuando esta llamada inicializó COM.
    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                // SAFETY: solo se crea tras un CoInitializeEx exitoso.
                unsafe { CoUninitialize() };
            }
        }
    }

    // SAFETY: todas las llamadas COM se hacen en el hilo de UI con COM
    // inicializado en modo apartment (o ya inicializado por GPUI) y los
    // punteros devueltos se liberan antes de salir de la función.
    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let owns_com = if hr.is_ok() {
            true
        } else if hr == RPC_E_CHANGED_MODE {
            // COM ya estaba inicializado en otro modo: no debemos desinicializar.
            false
        } else {
            return None;
        };
        let _com_guard = ComGuard(owns_com);

        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL).ok()?;

        if let Ok(current) = dialog.GetOptions() {
            let options = current | FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST | FOS_PATHMUSTEXIST;
            let _ = dialog.SetOptions(options);
        }
        let _ = dialog.SetTitle(&HSTRING::from("Seleccionar archivo — Kitsune"));
        let _ = dialog.SetOkButtonLabel(&HSTRING::from("Adjuntar"));

        // Los HSTRING deben permanecer vivos hasta después de SetFileTypes: los
        // COMDLG_FILTERSPEC solo guardan punteros a sus buffers.
        let filters = media_filters(allow_video);
        let wide_filters: Vec<(HSTRING, HSTRING)> = filters
            .iter()
            .map(|(name, spec)| (HSTRING::from(*name), HSTRING::from(*spec)))
            .collect();
        let filter_specs: Vec<COMDLG_FILTERSPEC> = wide_filters
            .iter()
            .map(|(name, spec)| COMDLG_FILTERSPEC {
                pszName: PCWSTR(name.as_ptr()),
                pszSpec: PCWSTR(spec.as_ptr()),
            })
            .collect();
        let _ = dialog.SetFileTypes(&filter_specs);
        let _ = dialog.SetFileTypeIndex(1);

        let start_dir = initial.and_then(|p| {
            if p.is_dir() {
                Some(p)
            } else {
                p.parent().filter(|parent| parent.is_dir())
            }
        });
        if let Some(dir) = start_dir {
            let raw = dir.to_string_lossy();
            let cleaned = strip_verbatim_prefix(&raw);
            if let Ok(item) = SHCreateItemFromParsingName::<_, Option<&IBindCtx>, IShellItem>(
                &HSTRING::from(cleaned),
                None,
            ) {
                let _ = dialog.SetFolder(&item);
            }
        }

        // Err incluye cancelación (HRESULT 0x800704C7 = ERROR_CANCELLED).
        if dialog.Show(None).is_err() {
            return None;
        }

        let item = dialog.GetResult().ok()?;
        let name = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        // Copiamos el texto antes de liberar el buffer con CoTaskMemFree.
        let raw_text = name.to_string().ok();
        CoTaskMemFree(Some(name.0 as *const core::ffi::c_void));
        let text = raw_text?;
        resolve_dialog_path(&text).filter(|path| path.is_file())
    }
}

#[cfg(target_os = "macos")]
fn macos_pick_media(initial: Option<&Path>, allow_video: bool) -> Option<PathBuf> {
    let types = if allow_video {
        "{\"public.image\", \"public.movie\"}"
    } else {
        "{\"public.image\"}"
    };
    let script = match initial.filter(|p| p.is_dir()) {
        Some(dir) => {
            let escaped = dir
                .display()
                .to_string()
                .replace('\\', "\\\\")
                .replace('"', "\\\"");
            format!(
                "POSIX path of (choose file with prompt \"Seleccionar archivo\" default location POSIX file \"{escaped}\" of type {types})"
            )
        }
        None => format!(
            "POSIX path of (choose file with prompt \"Seleccionar archivo\" of type {types})"
        ),
    };
    let output = std::process::Command::new("osascript")
        .args(["-e", &script])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let path = resolve_dialog_path(&stdout)?;
    if path.is_file() { Some(path) } else { None }
}

#[cfg(target_os = "macos")]
fn macos_pick(initial: Option<&Path>) -> Option<PathBuf> {
    let script = match initial.filter(|p| p.is_dir()) {
        Some(dir) => {
            let escaped = dir
                .display()
                .to_string()
                .replace('\\', "\\\\")
                .replace('"', "\\\"");
            format!(
                "POSIX path of (choose folder with prompt \"Seleccionar carpeta\" default location POSIX file \"{escaped}\")"
            )
        }
        None => "POSIX path of (choose folder with prompt \"Seleccionar carpeta\")".to_string(),
    };
    let output = std::process::Command::new("osascript")
        .args(["-e", &script])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let path = resolve_dialog_path(&stdout)?;
    if path.exists() { Some(path) } else { None }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn linux_pick(initial: Option<&Path>) -> Option<PathBuf> {
    let start_dir = initial.filter(|p| p.is_dir());

    // 1) zenity (GNOME/GTK).
    let mut zenity = std::process::Command::new("zenity");
    zenity.args([
        "--file-selection",
        "--directory",
        "--title=Seleccionar carpeta — Kitsune",
    ]);
    if let Some(dir) = start_dir {
        let base = dir.display().to_string();
        let sep = std::path::MAIN_SEPARATOR;
        let arg = if base.ends_with(sep) {
            format!("--filename={base}")
        } else {
            format!("--filename={base}{sep}")
        };
        zenity.arg(arg);
    }
    if let Ok(output) = zenity.output()
        && output.status.success()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        if let Some(path) = resolve_dialog_path(&stdout) {
            return Some(path);
        }
    }

    // 2) kdialog (KDE) como alternativa.
    let start = start_dir
        .map(|d| d.display().to_string())
        .or_else(|| std::env::var("HOME").ok())
        .unwrap_or_else(|| ".".to_string());
    let output = std::process::Command::new("kdialog")
        .args(["--getexistingdirectory", &start])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    resolve_dialog_path(&stdout)
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn linux_pick_media(initial: Option<&Path>, allow_video: bool) -> Option<PathBuf> {
    let start_dir = initial.and_then(|p| {
        if p.is_dir() {
            Some(p)
        } else {
            p.parent().filter(|parent| parent.is_dir())
        }
    });
    let filters = media_filters(allow_video);

    // 1) zenity (GNOME/GTK).
    let mut zenity = std::process::Command::new("zenity");
    zenity.args(["--file-selection", "--title=Seleccionar archivo — Kitsune"]);
    for (label, spec) in &filters {
        let patterns = if *spec == "*.*" {
            "*".to_string()
        } else {
            spec.replace(';', " ")
        };
        zenity.arg(format!("--file-filter={label} | {patterns}"));
    }
    if let Some(dir) = start_dir {
        let base = dir.display().to_string();
        let sep = std::path::MAIN_SEPARATOR;
        let arg = if base.ends_with(sep) {
            format!("--filename={base}")
        } else {
            format!("--filename={base}{sep}")
        };
        zenity.arg(arg);
    }
    if let Ok(output) = zenity.output()
        && output.status.success()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        if let Some(path) = resolve_dialog_path(&stdout)
            && path.is_file()
        {
            return Some(path);
        }
    }

    // 2) kdialog (KDE) como alternativa.
    let start = start_dir
        .map(|d| d.display().to_string())
        .or_else(|| std::env::var("HOME").ok())
        .unwrap_or_else(|| ".".to_string());
    let patterns = if allow_video {
        "*.png *.jpg *.jpeg *.webp *.gif *.bmp *.mp4 *.webm *.mov *.mkv *.avi"
    } else {
        "*.png *.jpg *.jpeg *.webp *.gif *.bmp"
    };
    let output = std::process::Command::new("kdialog")
        .args(["--getopenfilename", &start, patterns])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    resolve_dialog_path(&stdout).filter(|path| path.is_file())
}

#[cfg(test)]
mod tests {
    use super::{clean_dialog_output, resolve_dialog_path, strip_verbatim_prefix};

    #[test]
    fn limpia_saltos_de_linea_y_nulos() {
        assert_eq!(
            clean_dialog_output("C:\\Users\\demo\r\n"),
            "C:\\Users\\demo"
        );
        assert_eq!(clean_dialog_output("  /home/demo \0"), "/home/demo");
        assert_eq!(clean_dialog_output("\0\0"), "");
        assert_eq!(clean_dialog_output("   \r\n\t"), "");
    }

    #[test]
    fn conserva_espacios_internos_de_la_ruta() {
        assert_eq!(
            clean_dialog_output("  C:\\Proyectos\\Mi Carpeta \r\n"),
            "C:\\Proyectos\\Mi Carpeta"
        );
    }

    #[test]
    fn quita_prefijo_verbatim_de_windows() {
        assert_eq!(
            strip_verbatim_prefix(r"\\?\C:\Users\demo"),
            r"C:\Users\demo"
        );
        assert_eq!(strip_verbatim_prefix(r"C:\Users\demo"), r"C:\Users\demo");
        assert_eq!(strip_verbatim_prefix(r"\\?"), r"\\?");
        assert_eq!(strip_verbatim_prefix(r"\\?\\"), r"\\?\\");
    }

    #[test]
    fn ruta_vacia_o_solo_espacios_devuelve_none() {
        assert!(resolve_dialog_path("").is_none());
        assert!(resolve_dialog_path(" \r\n\0").is_none());
    }

    #[test]
    fn resuelve_ruta_inexistente_limpia() {
        // No depende de que la ruta exista en disco: devuelve la ruta limpia.
        let resolved = resolve_dialog_path("/ruta/que/no/existe/kitsune-test\n");
        assert_eq!(
            resolved,
            Some(std::path::PathBuf::from("/ruta/que/no/existe/kitsune-test"))
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn filtros_de_medios_incluyen_video_solo_si_se_permite() {
        use super::media_filters;
        let images = media_filters(false);
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].0, "Imágenes");
        assert!(images[0].1.contains("*.png"));
        assert!(images.iter().all(|(label, _)| *label != "Vídeos"));

        let both = media_filters(true);
        assert_eq!(both.len(), 3);
        let video = both
            .iter()
            .find(|(label, _)| *label == "Vídeos")
            .expect("filtro de vídeos");
        assert!(video.1.contains("*.mp4"));
        assert!(video.1.contains("*.webm"));
        assert!(video.1.contains("*.mkv"));
        assert_eq!(both.last().map(|(_, spec)| *spec), Some("*.*"));
    }
}
