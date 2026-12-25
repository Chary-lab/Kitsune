#![allow(dead_code)]

//! Sanitización de trayectorias del Data Flywheel: rutas absolutas → `/workspace/...`
//! y secretos/credenciales → `<REDACTED>`.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

fn re_pem() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----")
            .ok()
    })
    .as_ref()
}

fn re_bearer() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    CELL.get_or_init(|| Regex::new(r"(?i)\bbearer\s+[A-Za-z0-9._\-]{12,}").ok())
        .as_ref()
}

fn re_json_secret() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(
            r##"(?i)("(?:api[_-]?key|token|secret|password|authorization)"\s*:\s*)"[^"\n]*""##,
        )
        .ok()
    })
    .as_ref()
}

fn re_var_secret() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(
            r##"(?i)\b((?:[A-Z0-9]+_)*(?:API_KEY|APIKEY|TOKEN|SECRET|PASSWORD|PASSWD|PRIVATE_KEY|ACCESS_KEY)(?:_[A-Z0-9]+)*)\s*[:=]\s*("[^"\n]*"|'[^'\n]*'|[^\s,;]+)"##,
        )
        .ok()
    })
    .as_ref()
}

fn re_sk() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    CELL.get_or_init(|| Regex::new(r"\bsk-[A-Za-z0-9_-]{16,}").ok())
        .as_ref()
}

fn re_prefix_token() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    CELL.get_or_init(|| Regex::new(r"\b(hf|ghp|gho|ghu|ghs|ghr|npm|pypi)_[A-Za-z0-9_-]{16,}").ok())
        .as_ref()
}

fn re_github_pat() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    CELL.get_or_init(|| Regex::new(r"\bgithub_pat_[A-Za-z0-9_]{20,}").ok())
        .as_ref()
}

fn re_xox() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    CELL.get_or_init(|| Regex::new(r"\bxox[baprs]-[A-Za-z0-9-]{10,}").ok())
        .as_ref()
}

fn re_aiza() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    CELL.get_or_init(|| Regex::new(r"\bAIza[0-9A-Za-z_-]{30,}").ok())
        .as_ref()
}

fn re_nvapi() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    CELL.get_or_init(|| Regex::new(r"\bnvapi-[A-Za-z0-9_-]{20,}").ok())
        .as_ref()
}

fn re_akia() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    CELL.get_or_init(|| Regex::new(r"\bAKIA[0-9A-Z]{16}").ok())
        .as_ref()
}

fn re_win_user() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(
            r##"(?i)(^|[^A-Za-z0-9_])[A-Za-z]:[\\/]Users[\\/][^\\/\s"'`<>|*?;:,()]+(?:[\\/]([^\s"'`<>|*?;:,()]*))?"##,
        )
        .ok()
    })
    .as_ref()
}

fn re_unix_home() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(
            r##"(^|[^A-Za-z0-9_])/(?:home|Users)/[^/\s"'`<>|*?;:,()]+(?:/([^\s"'`<>|*?;:,()]*))?"##,
        )
        .ok()
    })
    .as_ref()
}

fn re_unc() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(
            r##"(^|[^A-Za-z0-9_\\])\\\\[^\\/\s"'`<>|*?;:,()]+[\\/][^\\/\s"'`<>|*?;:,()]+(?:[\\/]([^\s"'`<>|*?;:,()]*))?"##,
        )
        .ok()
    })
    .as_ref()
}

fn re_win_generic() -> Option<&'static Regex> {
    static CELL: OnceLock<Option<Regex>> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(r##"(^|[^A-Za-z0-9_])[A-Za-z]:[\\/]([^\s"'`<>|*?;:,()]*)"##).ok()
    })
    .as_ref()
}

/// Sustituye una ruta absoluta capturada (prefijo en grupo 1, resto en grupo 2)
/// por `<prefijo>/workspace/<resto con separadores normalizados>`.
fn path_workspace(caps: &regex::Captures<'_>) -> String {
    let prefix = caps.get(1).map_or("", |m| m.as_str());
    let rest = caps.get(2).map(|m| m.as_str());
    let mut out = String::with_capacity(prefix.len() + 24);
    out.push_str(prefix);
    out.push_str("/workspace");
    if let Some(rest) = rest {
        let normalized = rest.replace('\\', "/");
        let trimmed = normalized.trim_matches('/');
        if !trimmed.is_empty() {
            out.push('/');
            out.push_str(trimmed);
        }
    }
    out
}

/// Limpia rutas absolutas, API keys/tokens y variables sensibles en un texto.
pub fn sanitize_text(text: &str) -> String {
    let mut out = text.to_string();

    // 1) Secretos y credenciales.
    if let Some(re) = re_pem() {
        out = re.replace_all(&out, "<REDACTED>").into_owned();
    }
    if let Some(re) = re_bearer() {
        out = re.replace_all(&out, "Bearer <REDACTED>").into_owned();
    }
    if let Some(re) = re_json_secret() {
        out = re
            .replace_all(&out, |caps: &regex::Captures<'_>| {
                let key = caps.get(1).map_or("", |m| m.as_str());
                format!("{key}\"<REDACTED>\"")
            })
            .into_owned();
    }
    if let Some(re) = re_var_secret() {
        out = re
            .replace_all(&out, |caps: &regex::Captures<'_>| {
                let name = caps.get(1).map_or("", |m| m.as_str());
                format!("{name}=<REDACTED>")
            })
            .into_owned();
    }
    for re in [
        re_sk(),
        re_prefix_token(),
        re_github_pat(),
        re_xox(),
        re_aiza(),
        re_nvapi(),
        re_akia(),
    ]
    .into_iter()
    .flatten()
    {
        out = re.replace_all(&out, "<REDACTED>").into_owned();
    }

    // 2) Rutas absolutas → /workspace/...
    for re in [re_win_user(), re_unix_home(), re_unc(), re_win_generic()]
        .into_iter()
        .flatten()
    {
        out = re
            .replace_all(&out, |caps: &regex::Captures<'_>| path_workspace(caps))
            .into_owned();
    }

    out
}

/// Aplica `sanitize_text` a todas las cadenas (claves y valores) de un JSON recursivamente.
pub fn sanitize_value(value: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(sanitize_text(s)),
        Value::Array(items) => Value::Array(items.iter().map(sanitize_value).collect()),
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (key, val) in map {
                out.insert(sanitize_text(key), sanitize_value(val));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sanitiza_rutas_windows_de_usuario() {
        assert_eq!(
            sanitize_text(r"C:\Users\alice\proj\a.rs"),
            "/workspace/proj/a.rs"
        );
        assert_eq!(
            sanitize_text("C:/Users/Alice/proj/a.rs"),
            "/workspace/proj/a.rs"
        );
        assert_eq!(
            sanitize_text("error en D:\\Users\\bob\\src\\main.rs:10"),
            "error en /workspace/src/main.rs:10"
        );
        assert_eq!(sanitize_text(r"D:\repo\main.rs"), "/workspace/repo/main.rs");
    }

    #[test]
    fn sanitiza_rutas_unix_y_unc() {
        assert_eq!(sanitize_text("/home/bob/proyecto"), "/workspace/proyecto");
        assert_eq!(
            sanitize_text("abre /home/bob/proyecto/src/lib.rs y listo"),
            "abre /workspace/proyecto/src/lib.rs y listo"
        );
        assert_eq!(
            sanitize_text("/Users/carol/Documentos/nota.md"),
            "/workspace/Documentos/nota.md"
        );
        assert_eq!(
            sanitize_text(r"\\server\share\dir\archivo.txt"),
            "/workspace/dir/archivo.txt"
        );
    }

    #[test]
    fn no_rompe_urls_https() {
        let text =
            "consulta https://example.com/home/bob/docs y https://api.test/v1/chat/completions";
        assert_eq!(sanitize_text(text), text);
    }

    #[test]
    fn redacta_tokens_y_claves() {
        let sk = sanitize_text("usa sk-proj-abcdefghijklmnopqrstuvwxyz0123456789 ahora");
        assert_eq!(sk, "usa <REDACTED> ahora");

        let hf = sanitize_text("modelo con hf_abcdefghijklmnopqrstuvwxyz");
        assert_eq!(hf, "modelo con <REDACTED>");

        let env = sanitize_text(
            "OPENAI_API_KEY=sk-proj-abcdefghijklmnopqrstuvwxyz0123456789\nmax_tokens=4096",
        );
        assert!(env.starts_with("OPENAI_API_KEY=<REDACTED>"), "env = {env}");
        assert!(env.contains("max_tokens=4096"), "env = {env}");
        assert!(!env.contains("sk-proj"));

        let hf_env = sanitize_text("HF_TOKEN=hf_abcdefghijklmnopqrstuvwxyz");
        assert_eq!(hf_env, "HF_TOKEN=<REDACTED>");

        let json_txt = sanitize_text(r#"{"api_key": "secreto123", "max_tokens": 512}"#);
        assert!(
            json_txt.contains(r#""api_key": "<REDACTED>""#),
            "json_txt = {json_txt}"
        );
        assert!(
            json_txt.contains(r#""max_tokens": 512"#),
            "json_txt = {json_txt}"
        );

        let bearer = sanitize_text("Authorization: Bearer abcdefghijklmnopqrstuvwxyz");
        assert_eq!(bearer, "Authorization: Bearer <REDACTED>");

        let intacto = "max_tokens: 4096 y tokenizer intacto";
        assert_eq!(sanitize_text(intacto), intacto);
    }

    #[test]
    fn redacta_prefijos_conocidos() {
        for secret in [
            "ghp_abcdefghijklmnopqrstuvwxyz012345",
            "github_pat_abcdefghijklmnopqrstuvwxyz0123456789",
            "xoxb-1234567890-abcdef",
            "AIzaSyA1234567890abcdefghijklmnopqrstu",
            "nvapi-abcdefghijklmnopqrstuvwxyz0123",
            "AKIAIOSFODNN7EXAMPLE",
        ] {
            let out = sanitize_text(&format!("valor {secret} fin"));
            assert_eq!(out, "valor <REDACTED> fin", "secreto: {secret}");
        }
    }

    #[test]
    fn redacta_bloque_pem() {
        let pem = "inicio\n-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----\nfin";
        assert_eq!(sanitize_text(pem), "inicio\n<REDACTED>\nfin");
    }

    #[test]
    fn sanitiza_valores_y_claves_json() {
        let value = json!({
            "C:\\Users\\alice\\nota.txt": "clave sk-proj-abcdefghijklmnopqrstuvwxyz123456",
            "lista": ["/home/bob/proyecto", 42, null],
            "ok": true
        });
        let clean = sanitize_value(&value);
        let text = clean.to_string();
        assert!(!text.contains("alice"), "text = {text}");
        assert!(!text.contains("sk-proj"), "text = {text}");
        assert!(!text.contains("/home/bob"), "text = {text}");
        assert!(text.contains("/workspace/proyecto"), "text = {text}");
        assert_eq!(clean["lista"][1], json!(42));
        assert_eq!(clean["ok"], json!(true));
    }
}
