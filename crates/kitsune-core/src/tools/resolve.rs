//! Resolución de binarios: Blood empaquetado verificado → sistema → nada.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use crate::tools::{binary_search_dirs, find_manifest, platform_key, sha256_file, LockManifest};

/// Clave de la caché en proceso de binarios ya verificados: si la ruta, el
/// tamaño, la fecha de modificación o el hash esperado cambian, se recalcula.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct VerificationKey {
    path: PathBuf,
    expected: String,
    len: u64,
    modified: Option<SystemTime>,
}

static VERIFIED_HASHES: OnceLock<Mutex<HashMap<VerificationKey, bool>>> = OnceLock::new();

/// Verifica el SHA-256 de un binario Blood reutilizando el resultado dentro del
/// mismo proceso mientras el archivo no cambie en disco (misma ruta, tamaño y
/// mtime). Así una sesión del agente con decenas de tool-calls no relee ni
/// rehashea `bgrep`/`bfd`/… en cada llamada. `doctor` no pasa por esta caché y
/// siempre re-verifica todos los binarios.
pub fn verify_binary_hash(path: &Path, expected: &str) -> bool {
    let expected = expected.trim();
    if expected.is_empty() {
        return true;
    }
    let Ok(before) = std::fs::metadata(path) else {
        return false;
    };
    let modified = before.modified().ok();
    let key = VerificationKey {
        path: path.to_path_buf(),
        expected: expected.to_ascii_lowercase(),
        len: before.len(),
        modified,
    };
    let cache = VERIFIED_HASHES.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(ok) = guard.get(&key) {
            return *ok;
        }
    }
    let ok = sha256_file(path)
        .map(|hash| hash.eq_ignore_ascii_case(expected))
        .unwrap_or(false);
    // Solo cachea si el archivo no cambió entre la lectura de metadatos y el hash.
    let unchanged = std::fs::metadata(path)
        .map(|after| after.len() == before.len() && after.modified().ok() == modified)
        .unwrap_or(false);
    if unchanged {
        if let Ok(mut guard) = cache.lock() {
            if guard.len() >= 512 {
                guard.clear();
            }
            guard.insert(key, ok);
        }
    }
    ok
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Blood,
    System,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Blood => "blood",
            Origin::System => "sistema",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBinary {
    pub key: String,
    pub path: PathBuf,
    pub origin: Origin,
}

/// Resuelve un binario Blood empaquetado por su clave de manifiesto.
pub fn resolve_blood_binary(key: &str) -> Option<ResolvedBinary> {
    let manifest_path = find_manifest()?;
    let manifest = LockManifest::load_cached(&manifest_path).ok()?;
    let platform = platform_key();
    let target = manifest.targets.get(platform)?;
    let entry = target.binaries.get(key)?;
    let dirs = binary_search_dirs(platform);
    for dir in dirs {
        let candidate = dir.join(&entry.file);
        if !candidate.is_file() {
            continue;
        }
        let expected = entry.sha256.trim();
        if !expected.is_empty() && !verify_binary_hash(&candidate, expected) {
            continue;
        }
        return Some(ResolvedBinary {
            key: key.to_string(),
            path: candidate,
            origin: Origin::Blood,
        });
    }
    None
}

/// Busca un ejecutable en el `PATH` del proceso.
pub fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let extensions: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string())
            .split(';')
            .filter(|ext| !ext.trim().is_empty())
            .map(|ext| ext.trim().to_ascii_lowercase())
            .collect()
    } else {
        vec![String::new()]
    };
    for dir in std::env::split_paths(&path) {
        if cfg!(windows) && !name.contains('.') {
            for ext in &extensions {
                let candidate = dir.join(format!("{name}{ext}"));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        } else {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Resuelve una herramienta: Blood primero y, si no, los nombres del sistema.
pub fn resolve_binary(key: &str, system_candidates: &[&str]) -> Option<ResolvedBinary> {
    if let Some(found) = resolve_blood_binary(key) {
        return Some(found);
    }
    for name in system_candidates {
        if let Some(path) = find_in_path(name) {
            return Some(ResolvedBinary {
                key: key.to_string(),
                path,
                origin: Origin::System,
            });
        }
    }
    None
}

/// `true` si hay binario Blood o del sistema para la herramienta.
pub fn is_available(key: &str, system_candidates: &[&str]) -> bool {
    resolve_binary(key, system_candidates).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(tag: &str, bytes: &[u8]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kitsune-v2-verify-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("binario.exe");
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn cache_de_verificacion_reutiliza_y_detecta_cambios() {
        let path = temp_file("cache", b"contenido-bueno");
        let expected = sha256_file(&path).unwrap();
        assert!(verify_binary_hash(&path, &expected));
        // Segunda llamada: misma ruta/tamaño/mtime/hash -> sale de la caché.
        assert!(verify_binary_hash(&path, &expected));
        // Hash esperado distinto: no reutiliza la entrada anterior.
        let wrong = "00".repeat(32);
        assert!(!verify_binary_hash(&path, &wrong));
        // El archivo cambia en disco: la clave (tamaño/mtime) cambia y falla.
        std::fs::write(&path, b"contenido-malo-distinto").unwrap();
        assert!(!verify_binary_hash(&path, &expected));
        // Hash vacío en el manifiesto: se acepta sin leer el archivo.
        assert!(verify_binary_hash(&path, ""));
        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
