//! Acceso a internet para el agente: `web_search` (búsqueda web) y
//! `web_fetch` (lectura de URLs convertidas a texto legible).
//!
//! Seguridad: solo `http`/`https`, sin credenciales en la URL, bloqueo de
//! hosts locales/privados (incluida resolución DNS y cada redirección),
//! límite de bytes, timeout y cancelación.

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::Ordering;
use std::sync::{LazyLock, OnceLock};
use std::time::Duration;

use futures::StreamExt;
use regex::{Captures, Regex};
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, CONTENT_TYPE, LOCATION};
use reqwest::{Client, StatusCode, Url};
use tokio::net::lookup_host;

use crate::blood::runner::CancelFlag;

/// Error interno para señalar cancelación del usuario (se traduce a
/// `HandlerOutcome { cancelled: true }` en el runner).
pub const CANCELLED: &str = "__kitsune_web_cancelled__";

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36 Kitsune/0.1";
const MAX_FETCH_BYTES: usize = 2_000_000;
const MAX_SEARCH_BYTES: usize = 1_500_000;
const MAX_REDIRECTS: usize = 5;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(25);
const FETCH_TOTAL_TIMEOUT: Duration = Duration::from_secs(35);
const SEARCH_TOTAL_TIMEOUT: Duration = Duration::from_secs(30);
const DNS_TIMEOUT: Duration = Duration::from_secs(8);

/// Resultado de leer una URL.
pub struct FetchOutput {
    pub status: u16,
    pub text: String,
}

fn http_client() -> Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            Client::builder()
                .user_agent(USER_AGENT)
                .connect_timeout(CONNECT_TIMEOUT)
                // Redirecciones manuales para validar cada salto (anti-SSRF).
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_else(|_| Client::new())
        })
        .clone()
}

/// Ejecuta un futuro comprobando cancelación cada 100 ms.
async fn cancellable<F: Future>(fut: F, cancel: &CancelFlag) -> Result<F::Output, String> {
    tokio::pin!(fut);
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            result = &mut fut => return Ok(result),
            _ = tick.tick() => {
                if cancel.load(Ordering::Relaxed) {
                    return Err(CANCELLED.to_string());
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Validación de URL y protección SSRF
// ---------------------------------------------------------------------------

fn host_is_local_name(host: &str) -> bool {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || host == "local"
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host == "metadata.google.internal"
        || host == "metadata"
        || host == "instance-data"
}

/// ¿La IP es pública? Bloquea loopback, privadas, link-local, CGNAT, multicast,
/// documentación, reservadas e IPv4 mapeadas en IPv6 hacia rangos privados.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_public_ipv4(mapped);
            }
            is_public_ipv6(v6)
        }
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    if a == 0 || a == 10 || a == 127 || a >= 224 {
        return false;
    }
    if a == 100 && (64..=127).contains(&b) {
        return false;
    }
    if a == 169 && b == 254 {
        return false;
    }
    if a == 172 && (16..=31).contains(&b) {
        return false;
    }
    if a == 192 && b == 168 {
        return false;
    }
    if a == 192 && b == 0 && (c == 0 || c == 2) {
        return false;
    }
    if a == 198 && (b == 18 || b == 19) {
        return false;
    }
    if a == 198 && b == 51 && c == 100 {
        return false;
    }
    if a == 203 && b == 0 && c == 113 {
        return false;
    }
    true
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    let segments = ip.segments();
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    // fc00::/7 (unique local)
    if segments[0] & 0xfe00 == 0xfc00 {
        return false;
    }
    // fe80::/10 (link-local)
    if segments[0] & 0xffc0 == 0xfe80 {
        return false;
    }
    // 2001:db8::/32 (documentación)
    if segments[0] == 0x2001 && segments[1] == 0x0db8 {
        return false;
    }
    true
}

/// Valida una URL http(s) pública (sin resolver DNS todavía). Acepta URLs sin
/// esquema anteponiendo `https://`.
pub fn validate_url(raw: &str) -> Result<Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("web: la URL está vacía".to_string());
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let url = Url::parse(&candidate).map_err(|e| format!("web: URL inválida ({e})"))?;
    let scheme = url.scheme().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!(
            "web: solo se permite http/https (esquema '{scheme}' bloqueado)"
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("web: no se permiten credenciales incrustadas en la URL".to_string());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "web: la URL no tiene host".to_string())?;
    if host_is_local_name(host) {
        return Err(format!(
            "web: acceso bloqueado a host local/privado '{host}'"
        ));
    }
    let bare = host.trim_matches(|c| c == '[' || c == ']');
    if let Ok(ip) = bare.parse::<IpAddr>()
        && !is_public_ip(ip)
    {
        return Err(format!(
            "web: acceso bloqueado a dirección local/privada {ip}"
        ));
    }
    Ok(url)
}

/// Verifica que el host resuelva únicamente a direcciones públicas.
async fn ensure_public_target(url: &Url) -> Result<(), String> {
    let host = url
        .host_str()
        .ok_or_else(|| "web: la URL no tiene host".to_string())?;
    if host_is_local_name(host) {
        return Err(format!(
            "web: acceso bloqueado a host local/privado '{host}'"
        ));
    }
    let bare = host.trim_matches(|c| c == '[' || c == ']');
    if let Ok(ip) = bare.parse::<IpAddr>() {
        if is_public_ip(ip) {
            return Ok(());
        }
        return Err(format!(
            "web: acceso bloqueado a dirección local/privada {ip}"
        ));
    }
    let port = url.port_or_known_default().unwrap_or(443);
    let lookup = tokio::time::timeout(DNS_TIMEOUT, lookup_host((host, port)))
        .await
        .map_err(|_| format!("web: tiempo de espera agotado resolviendo '{host}'"))?
        .map_err(|e| format!("web: no se pudo resolver '{host}' ({e})"))?;
    let addrs: Vec<_> = lookup.collect();
    if addrs.is_empty() {
        return Err(format!("web: '{host}' no resolvió a ninguna dirección"));
    }
    for addr in &addrs {
        if !is_public_ip(addr.ip()) {
            return Err(format!(
                "web: acceso bloqueado: '{host}' resuelve a una dirección local/privada ({})",
                addr.ip()
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Descarga HTTP con redirecciones seguras
// ---------------------------------------------------------------------------

struct RawResponse {
    url: Url,
    status: StatusCode,
    content_type: Option<String>,
    body: Vec<u8>,
    truncated: bool,
}

async fn send_get(
    client: &Client,
    url: Url,
    cancel: &CancelFlag,
) -> Result<reqwest::Response, String> {
    let request = client
        .get(url)
        .header(
            ACCEPT,
            "text/html,application/xhtml+xml,application/json;q=0.9,text/plain;q=0.8,*/*;q=0.5",
        )
        .header(ACCEPT_LANGUAGE, "es-ES,es;q=0.9,en;q=0.8")
        .build()
        .map_err(|e| format!("web: no se pudo preparar la petición ({e})"))?;
    let fut = cancellable(client.execute(request), cancel);
    match tokio::time::timeout(REQUEST_TIMEOUT, fut).await {
        Ok(Ok(Ok(response))) => Ok(response),
        Ok(Ok(Err(err))) => Err(format!("web: error de red ({err})")),
        Ok(Err(reason)) => Err(reason),
        Err(_) => Err("web: tiempo de espera agotado".to_string()),
    }
}

async fn read_body_limited(
    response: reqwest::Response,
    limit: usize,
    cancel: &CancelFlag,
) -> Result<(Vec<u8>, bool), String> {
    let mut stream = response.bytes_stream();
    let mut out: Vec<u8> = Vec::new();
    let mut truncated = false;
    loop {
        let next = cancellable(stream.next(), cancel).await?;
        match next {
            Some(Ok(chunk)) => {
                let remaining = limit.saturating_sub(out.len());
                if chunk.len() > remaining {
                    out.extend_from_slice(&chunk[..remaining]);
                    truncated = true;
                    break;
                }
                out.extend_from_slice(&chunk);
                if out.len() >= limit {
                    truncated = true;
                    break;
                }
            }
            Some(Err(err)) => return Err(format!("web: error leyendo la respuesta ({err})")),
            None => break,
        }
    }
    Ok((out, truncated))
}

const CONTENT_TYPE_BODY_LIMIT: usize = MAX_FETCH_BYTES;

async fn get_with_redirects(
    start: Url,
    body_limit: usize,
    cancel: &CancelFlag,
) -> Result<RawResponse, String> {
    let client = http_client();
    let mut current = start;
    for hop in 0..=MAX_REDIRECTS {
        ensure_public_target(&current).await?;
        let response = send_get(&client, current.clone(), cancel).await?;
        let status = response.status();
        if status.is_redirection() {
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let Some(location) = location else {
                return Err(format!(
                    "web: redirección HTTP {} sin cabecera Location",
                    status.as_u16()
                ));
            };
            if hop == MAX_REDIRECTS {
                return Err(format!(
                    "web: demasiadas redirecciones (máximo {MAX_REDIRECTS})"
                ));
            }
            let next = current
                .join(location)
                .map_err(|e| format!("web: redirección inválida ({e})"))?;
            let scheme = next.scheme().to_ascii_lowercase();
            if scheme != "http" && scheme != "https" {
                return Err(format!("web: redirección bloqueada a esquema '{scheme}'"));
            }
            if !next.username().is_empty() || next.password().is_some() {
                return Err("web: redirección con credenciales bloqueada".to_string());
            }
            current = next;
            continue;
        }
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.to_string());
        let body_fut = read_body_limited(response, body_limit, cancel);
        let (body, truncated) = match tokio::time::timeout(REQUEST_TIMEOUT, body_fut).await {
            Ok(Ok(pair)) => pair,
            Ok(Err(err)) => return Err(err),
            Err(_) => return Err("web: tiempo de espera agotado leyendo la respuesta".to_string()),
        };
        return Ok(RawResponse {
            url: current,
            status,
            content_type,
            body,
            truncated,
        });
    }
    Err("web: demasiadas redirecciones".to_string())
}

// ---------------------------------------------------------------------------
// HTML → texto legible (markdown ligero)
// ---------------------------------------------------------------------------

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("regex estática de web")
}

static RE_COMMENT: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)<!--.*?-->"));
static RE_SCRIPT: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?is)<script\b[^>]*>.*?</script\s*>|<style\b[^>]*>.*?</style\s*>|<noscript\b[^>]*>.*?</noscript\s*>|<svg\b[^>]*>.*?</svg\s*>|<template\b[^>]*>.*?</template\s*>|<iframe\b[^>]*>.*?</iframe\s*>|<canvas\b[^>]*>.*?</canvas\s*>",
    )
});
static RE_TITLE: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)<title\b[^>]*>(.*?)</title\s*>"));
static RE_HEAD: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)<head\b[^>]*>.*?</head\s*>"));
static RE_ANCHOR: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)<a\b([^>]*)>(.*?)</a\s*>"));
static RE_HREF: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?is)href\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#));
static RE_HEADING_OPEN: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)<h([1-6])\b[^>]*>"));
static RE_HEADING_CLOSE: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)</h[1-6]\s*>"));
static RE_BR: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)<br\s*/?>"));
static RE_LI_OPEN: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)<li\b[^>]*>"));
static RE_BLOCK_OPEN: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?is)<(p|div|section|article|main|header|footer|aside|nav|ul|ol|table|blockquote|pre|figure|figcaption|dl|dt|dd|form|fieldset)\b[^>]*>",
    )
});
static RE_BLOCK_CLOSE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?is)</(p|div|section|article|main|header|footer|aside|nav|li|ul|ol|tr|table|blockquote|pre|figure|figcaption|dl|dt|dd|form|fieldset)\s*>",
    )
});
static RE_CELL: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)</?(td|th)\b[^>]*>"));
static RE_TAG: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)<[^>]*>"));

fn strip_tags(html: &str) -> String {
    RE_TAG.replace_all(html, "").into_owned()
}

fn collapse_inline(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Decodifica entidades HTML comunes (nominales y numéricas).
pub fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        let decoded = after
            .find(';')
            .filter(|&semi| semi > 0 && semi <= 12)
            .and_then(|semi| {
                let entity = &after[..semi];
                decode_entity(entity).map(|ch| (ch, after[semi + 1..].to_string()))
            });
        match decoded {
            Some((ch, tail)) => {
                out.push_str(&ch);
                // `tail` se procesa en la siguiente iteración; evitamos prestar
                // una referencia temporal guardando el resto en `after`.
                return finish_entities(out, tail);
            }
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn finish_entities(mut out: String, rest: String) -> String {
    out.push_str(&decode_html_entities(&rest));
    out
}

fn decode_entity(entity: &str) -> Option<String> {
    if let Some(hex) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
    {
        return u32::from_str_radix(hex, 16)
            .ok()
            .and_then(char::from_u32)
            .map(|ch| ch.to_string());
    }
    if let Some(dec) = entity.strip_prefix('#') {
        return dec
            .parse::<u32>()
            .ok()
            .and_then(char::from_u32)
            .map(|ch| ch.to_string());
    }
    let value = match entity {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => " ",
        "mdash" => "—",
        "ndash" => "–",
        "hellip" => "…",
        "laquo" => "«",
        "raquo" => "»",
        "middot" => "·",
        "copy" => "©",
        "reg" => "®",
        "trade" => "™",
        "times" => "×",
        "divide" => "÷",
        "iquest" => "¿",
        "iexcl" => "¡",
        "aacute" => "á",
        "eacute" => "é",
        "iacute" => "í",
        "oacute" => "ó",
        "uacute" => "ú",
        "ntilde" => "ñ",
        "uuml" => "ü",
        "Aacute" => "Á",
        "Eacute" => "É",
        "Iacute" => "Í",
        "Oacute" => "Ó",
        "Uacute" => "Ú",
        "Ntilde" => "Ñ",
        "Uuml" => "Ü",
        _ => return None,
    };
    Some(value.to_string())
}

/// Convierte HTML en texto legible tipo Markdown ligero. Devuelve `(title, text)`.
pub fn html_to_readable(html: &str, base_url: &Url, max_chars: usize) -> (Option<String>, String) {
    let title = RE_TITLE
        .captures(html)
        .and_then(|caps| caps.get(1))
        .map(|m| {
            let inner = strip_tags(m.as_str());
            collapse_inline(&decode_html_entities(&inner))
        })
        .filter(|title| !title.is_empty());

    let cleaned = RE_COMMENT.replace_all(html, " ");
    let cleaned = RE_SCRIPT.replace_all(&cleaned, " ");
    // Extrae enlaces como [texto](url absoluta) antes de quitar etiquetas.
    let cleaned = RE_ANCHOR.replace_all(&cleaned, |caps: &Captures| {
        let attrs = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let inner = caps.get(2).map(|m| m.as_str()).unwrap_or("");
        let text = collapse_inline(&strip_tags(&decode_html_entities(inner)));
        if text.is_empty() {
            return String::new();
        }
        let href = RE_HREF.captures(attrs).and_then(|h| {
            h.get(1)
                .or_else(|| h.get(2))
                .or_else(|| h.get(3))
                .map(|m| decode_html_entities(m.as_str().trim()))
        });
        let Some(href) = href.filter(|href| !href.is_empty()) else {
            return text;
        };
        let lower = href.to_ascii_lowercase();
        if href.starts_with('#')
            || lower.starts_with("javascript:")
            || lower.starts_with("mailto:")
            || lower.starts_with("data:")
        {
            return text;
        }
        match base_url.join(&href) {
            Ok(resolved) if matches!(resolved.scheme(), "http" | "https") => {
                format!("[{text}]({resolved})")
            }
            _ => text,
        }
    });
    let cleaned = RE_HEAD.replace_all(&cleaned, " ");
    let cleaned = RE_HEADING_OPEN.replace_all(&cleaned, |caps: &Captures| {
        let level: usize = caps
            .get(1)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(1)
            .clamp(1, 6);
        format!("\n\n{} ", "#".repeat(level))
    });
    let cleaned = RE_HEADING_CLOSE.replace_all(&cleaned, "\n");
    let cleaned = RE_BR.replace_all(&cleaned, "\n");
    let cleaned = RE_LI_OPEN.replace_all(&cleaned, "\n- ");
    let cleaned = RE_BLOCK_OPEN.replace_all(&cleaned, "\n");
    let cleaned = RE_BLOCK_CLOSE.replace_all(&cleaned, "\n");
    let cleaned = RE_CELL.replace_all(&cleaned, " | ");
    let text = strip_tags(&cleaned);
    let text = decode_html_entities(&text);

    let mut lines: Vec<String> = Vec::new();
    let mut blank_run = 0usize;
    for raw_line in text.lines() {
        let line = collapse_inline(raw_line);
        if line.is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !lines.is_empty() {
                lines.push(String::new());
            }
        } else {
            blank_run = 0;
            lines.push(line);
        }
    }
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    let readable = truncate_chars(&lines.join("\n"), max_chars);
    (title, readable)
}

fn truncate_chars(text: &str, max: usize) -> String {
    let total = text.chars().count();
    if total <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push_str(&format!(
        "\n\n…(contenido truncado: {max} de {total} caracteres)"
    ));
    out
}

fn is_binary_body(bytes: &[u8], content_type_lower: &str) -> bool {
    if content_type_lower.starts_with("image/")
        || content_type_lower.starts_with("audio/")
        || content_type_lower.starts_with("video/")
        || content_type_lower.starts_with("font/")
        || content_type_lower.contains("application/pdf")
        || content_type_lower.contains("application/zip")
        || content_type_lower.contains("application/octet-stream")
        || content_type_lower.contains("application/x-")
    {
        return true;
    }
    let sample = &bytes[..bytes.len().min(1024)];
    sample.contains(&0) && !content_type_lower.starts_with("text/")
}

fn render_body(
    bytes: &[u8],
    content_type: &str,
    base_url: &Url,
    max_chars: usize,
    truncated_bytes: bool,
) -> String {
    let ct = content_type.to_ascii_lowercase();
    let ct_main = ct.split(';').next().unwrap_or("").trim().to_string();
    if is_binary_body(bytes, &ct_main) {
        return format!(
            "(contenido binario: {} · {} bytes; no es texto legible)",
            if ct_main.is_empty() {
                "tipo desconocido"
            } else {
                ct_main.as_str()
            },
            bytes.len()
        );
    }
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]).to_ascii_lowercase();
    let looks_html = ct_main.contains("html")
        || ct_main.contains("xml") && head.contains("<html")
        || head.contains("<!doctype html")
        || head.contains("<html");
    let raw = String::from_utf8_lossy(bytes).into_owned();
    let (title, body) = if looks_html {
        html_to_readable(&raw, base_url, max_chars)
    } else if ct_main.contains("json")
        || raw.trim_start().starts_with('{')
        || raw.trim_start().starts_with('[')
    {
        match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(value) => (
                None,
                truncate_chars(
                    &serde_json::to_string_pretty(&value).unwrap_or_else(|_| raw.clone()),
                    max_chars,
                ),
            ),
            Err(_) => (None, truncate_chars(&raw, max_chars)),
        }
    } else {
        (None, truncate_chars(&raw, max_chars))
    };
    let mut out = String::new();
    if let Some(title) = title.filter(|title| !title.is_empty()) {
        out.push_str("Título: ");
        out.push_str(&title);
        out.push('\n');
    }
    if truncated_bytes {
        out.push_str("(respuesta truncada a 2 MB)\n");
    }
    out.push('\n');
    out.push_str(&body);
    out
}

// ---------------------------------------------------------------------------
// web_fetch
// ---------------------------------------------------------------------------

/// Descarga una URL pública y devuelve el contenido convertido a texto legible.
pub async fn fetch_url(
    raw_url: &str,
    max_chars: usize,
    cancel: &CancelFlag,
) -> Result<FetchOutput, String> {
    let max_chars = max_chars.clamp(500, 60_000);
    let url = validate_url(raw_url)?;
    let future = get_with_redirects(url, CONTENT_TYPE_BODY_LIMIT, cancel);
    let response = match tokio::time::timeout(FETCH_TOTAL_TIMEOUT, future).await {
        Ok(Ok(response)) => response,
        Ok(Err(err)) => return Err(err),
        Err(_) => return Err("web_fetch: tiempo de espera agotado".to_string()),
    };
    let content_type = response.content_type.unwrap_or_default();
    let body = render_body(
        &response.body,
        &content_type,
        &response.url,
        max_chars,
        response.truncated,
    );
    let status = response.status.as_u16();
    let text = format!(
        "URL: {}\nHTTP: {}\nContent-Type: {}\n\n{}",
        response.url,
        status,
        if content_type.trim().is_empty() {
            "(desconocido)"
        } else {
            content_type.trim()
        },
        body
    );
    Ok(FetchOutput { status, text })
}

// ---------------------------------------------------------------------------
// web_search
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchHit {
    title: String,
    url: String,
    snippet: String,
}

/// Decodifica un href de DuckDuckGo Lite (`//duckduckgo.com/l/?uddg=...`).
fn decode_ddg_href(raw: &str) -> Option<String> {
    let href = decode_html_entities(raw.trim());
    if href.is_empty() {
        return None;
    }
    if let Some(pos) = href.find("uddg=") {
        let after = &href[pos + "uddg=".len()..];
        let encoded = after.split('&').next().unwrap_or("");
        let decoded = percent_decode(encoded);
        if decoded.starts_with("http://") || decoded.starts_with("https://") {
            return Some(decoded);
        }
    }
    if let Some(rest) = href.strip_prefix("//") {
        let candidate = format!("https://{rest}");
        if candidate.contains("duckduckgo.com/l/") {
            return None;
        }
        return Some(candidate);
    }
    if href.starts_with("http://") || href.starts_with("https://") {
        return Some(href);
    }
    None
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

static RE_SEARCH_ANCHOR: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)<a\b([^>]*)>(.*?)</a\s*>"));
static RE_RESULT_SNIPPET: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?is)<(?:td|div|span)\b[^>]*class\s*=\s*["'][^"']*result-snippet[^"']*["'][^>]*>(.*?)</(?:td|div|span)\s*>"#,
    )
});
static RE_BING_ANCHOR: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?is)<h2\b[^>]*>\s*<a\b([^>]*)>(.*?)</a\s*>"));
static RE_BING_SNIPPET: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)<p\b[^>]*>(.*?)</p\s*>"));
static RE_CLASS_ATTR: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?is)class\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#));

fn attr_value(attrs: &str, re: &Regex) -> Option<String> {
    re.captures(attrs).and_then(|caps| {
        caps.get(1)
            .or_else(|| caps.get(2))
            .or_else(|| caps.get(3))
            .map(|m| m.as_str().to_string())
    })
}

fn clean_fragment(html: &str) -> String {
    collapse_inline(&decode_html_entities(&strip_tags(html)))
}

/// Parsea los resultados de DuckDuckGo Lite (`lite.duckduckgo.com/lite/`).
fn parse_ddg_lite(html: &str, max_results: usize) -> Vec<SearchHit> {
    let anchors: Vec<(usize, usize, String, String)> = RE_SEARCH_ANCHOR
        .captures_iter(html)
        .filter_map(|caps| {
            let whole = caps.get(0)?;
            let attrs = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let class = attr_value(attrs, &RE_CLASS_ATTR).unwrap_or_default();
            if !class.to_ascii_lowercase().contains("result-link") {
                return None;
            }
            let href = attr_value(attrs, &RE_HREF)?;
            let url = decode_ddg_href(&href)?;
            let title = clean_fragment(caps.get(2).map(|m| m.as_str()).unwrap_or(""));
            Some((whole.start(), whole.end(), title, url))
        })
        .collect();
    let snippets: Vec<(usize, String)> = RE_RESULT_SNIPPET
        .captures_iter(html)
        .filter_map(|caps| {
            let whole = caps.get(0)?;
            let text = clean_fragment(caps.get(1).map(|m| m.as_str()).unwrap_or(""));
            Some((whole.start(), text))
        })
        .collect();
    let mut hits: Vec<SearchHit> = Vec::new();
    for (idx, (start, end, title, url)) in anchors.iter().enumerate() {
        if hits.len() >= max_results {
            break;
        }
        if title.is_empty() || hits.iter().any(|hit| &hit.url == url) {
            continue;
        }
        let next_start = anchors.get(idx + 1).map(|(s, _, _, _)| *s);
        let snippet = snippets
            .iter()
            .find(|(pos, _)| *pos >= *end && next_start.is_none_or(|next| *pos < next))
            .map(|(_, text)| text.clone())
            .unwrap_or_default();
        let _ = start;
        hits.push(SearchHit {
            title: title.clone(),
            url: url.clone(),
            snippet,
        });
    }
    hits
}

/// Fallback: parsea resultados de Bing (`bing.com/search`).
fn parse_bing(html: &str, max_results: usize) -> Vec<SearchHit> {
    let anchors: Vec<(usize, usize, String, String)> = RE_BING_ANCHOR
        .captures_iter(html)
        .filter_map(|caps| {
            let whole = caps.get(0)?;
            let attrs = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let href = decode_html_entities(&attr_value(attrs, &RE_HREF)?);
            let lower = href.to_ascii_lowercase();
            if !(lower.starts_with("http://") || lower.starts_with("https://"))
                || lower.contains("bing.com")
                || lower.contains("microsoft.com/")
            {
                return None;
            }
            let title = clean_fragment(caps.get(2).map(|m| m.as_str()).unwrap_or(""));
            Some((whole.start(), whole.end(), title, href))
        })
        .collect();
    let snippets: Vec<(usize, String)> = RE_BING_SNIPPET
        .captures_iter(html)
        .filter_map(|caps| {
            let whole = caps.get(0)?;
            let text = clean_fragment(caps.get(1).map(|m| m.as_str()).unwrap_or(""));
            Some((whole.start(), text))
        })
        .collect();
    let mut hits: Vec<SearchHit> = Vec::new();
    for (idx, (_start, end, title, url)) in anchors.iter().enumerate() {
        if hits.len() >= max_results {
            break;
        }
        if title.is_empty() || hits.iter().any(|hit| &hit.url == url) {
            continue;
        }
        let next_start = anchors.get(idx + 1).map(|(s, _, _, _)| *s);
        let snippet = snippets
            .iter()
            .find(|(pos, _)| *pos >= *end && next_start.is_none_or(|next| *pos < next))
            .map(|(_, text)| text.clone())
            .unwrap_or_default();
        hits.push(SearchHit {
            title: title.clone(),
            url: url.clone(),
            snippet,
        });
    }
    hits
}

fn format_results(query: &str, hits: &[SearchHit]) -> String {
    let mut out = format!(
        "Resultados web para \"{}\" ({}):\n",
        collapse_inline(query),
        hits.len()
    );
    for (idx, hit) in hits.iter().enumerate() {
        out.push_str(&format!("\n{}. {}\n   {}\n", idx + 1, hit.title, hit.url));
        if !hit.snippet.is_empty() {
            out.push_str("   ");
            out.push_str(&truncate_chars(&collapse_inline(&hit.snippet), 320));
            out.push('\n');
        }
    }
    out.push_str("\nUsa web_fetch con la URL más relevante para leer la página completa.");
    out
}

async fn fetch_search_page(url: Url, cancel: &CancelFlag) -> Result<String, String> {
    let response = get_with_redirects(url, MAX_SEARCH_BYTES, cancel).await?;
    if !response.status.is_success() {
        return Err(format!("HTTP {} en el buscador", response.status.as_u16()));
    }
    Ok(String::from_utf8_lossy(&response.body).into_owned())
}

/// Busca en la web (DuckDuckGo Lite; fallback Bing) y devuelve título, URL y
/// resumen de los mejores resultados.
pub async fn search(
    query: &str,
    max_results: usize,
    cancel: &CancelFlag,
) -> Result<String, String> {
    let query = collapse_inline(query);
    if query.is_empty() {
        return Err("web_search: falta 'query'".to_string());
    }
    let query: String = query.chars().take(400).collect();
    let max_results = max_results.clamp(1, 10);
    let future = async {
        let mut errors: Vec<String> = Vec::new();
        // 1) DuckDuckGo Lite (página ligera sin captcha).
        if let Ok(url) = Url::parse_with_params(
            "https://lite.duckduckgo.com/lite/",
            &[("q", query.as_str())],
        ) {
            match fetch_search_page(url, cancel).await {
                Ok(html) => {
                    let hits = parse_ddg_lite(&html, max_results);
                    if !hits.is_empty() {
                        return Ok(format_results(&query, &hits));
                    }
                    errors.push("DuckDuckGo no devolvió resultados".to_string());
                }
                Err(err) if err == CANCELLED => return Err(err),
                Err(err) => errors.push(err),
            }
        }
        // 2) Fallback: Bing HTML.
        if let Ok(url) = Url::parse_with_params(
            "https://www.bing.com/search",
            &[("q", query.as_str()), ("setlang", "es")],
        ) {
            match fetch_search_page(url, cancel).await {
                Ok(html) => {
                    let hits = parse_bing(&html, max_results);
                    if !hits.is_empty() {
                        return Ok(format_results(&query, &hits));
                    }
                    errors.push("Bing no devolvió resultados".to_string());
                }
                Err(err) if err == CANCELLED => return Err(err),
                Err(err) => errors.push(err),
            }
        }
        Err(format!(
            "web_search: no se pudo completar la búsqueda ({})",
            errors.join("; ")
        ))
    };
    match tokio::time::timeout(SEARCH_TOTAL_TIMEOUT, future).await {
        Ok(result) => result,
        Err(_) => Err("web_search: tiempo de espera agotado".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_url_bloquea_esquemas_y_hosts_privados() {
        assert!(validate_url("https://example.com/docs").is_ok());
        assert!(validate_url("http://example.com").is_ok());
        assert!(validate_url("example.com").is_ok(), "antepone https://");
        assert!(validate_url("https://es.wikipedia.org/wiki/Rust").is_ok());
        for bad in [
            "",
            "ftp://example.com/file",
            "file:///C:/Windows/win.ini",
            "javascript:alert(1)",
            "http://localhost:8080/admin",
            "http://127.0.0.1/",
            "http://[::1]/",
            "http://10.0.0.5/",
            "http://192.168.1.1/",
            "http://172.16.0.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://0.0.0.0/",
            "http://100.64.0.1/",
            "http://foo.localhost/",
            "http://servidor.local/",
            "http://metadata.google.internal/",
            "https://user:pass@example.com/",
        ] {
            assert!(validate_url(bad).is_err(), "debe bloquear: {bad}");
        }
    }

    #[test]
    fn is_public_ip_distingue_rangos() {
        for ip in [
            "8.8.8.8",
            "1.1.1.1",
            "93.184.216.34",
            "2606:4700:4700::1111",
        ] {
            assert!(is_public_ip(ip.parse().unwrap()), "debe ser pública: {ip}");
        }
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.31.255.255",
            "192.168.0.1",
            "169.254.1.1",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:192.168.1.1",
        ] {
            assert!(!is_public_ip(ip.parse().unwrap()), "debe bloquearse: {ip}");
        }
    }

    #[test]
    fn entidades_html_y_enlaces() {
        assert_eq!(
            decode_html_entities("a &amp; b &lt;x&gt; &quot;y&quot; &#39;z&#39; &#x41; &nbsp;ñ"),
            "a & b <x> \"y\" 'z' A  ñ"
        );
        let base = Url::parse("https://example.com/docs/guide.html").unwrap();
        let html = r#"<html><head><title>Guía &amp; API</title><style>.x{color:red}</style></head>
            <body><script>alert(1)</script><h1>Introducción</h1>
            <p>Lee la <a href="/api?x=1&amp;y=2">referencia</a> y el <a href="https://rust-lang.org/">sitio</a>.</p>
            <ul><li>Uno</li><li>Dos &amp; tres</li></ul>
            <!-- comentario --><pre>fn main() {}</pre></body></html>"#;
        let (title, text) = html_to_readable(html, &base, 5000);
        assert_eq!(title.as_deref(), Some("Guía & API"));
        assert!(!text.contains("alert(1)"), "sin scripts: {text}");
        assert!(!text.contains("color:red"), "sin estilos: {text}");
        assert!(!text.contains("comentario"), "sin comentarios: {text}");
        assert!(text.contains("# Introducción"), "{text}");
        assert!(
            text.contains("[referencia](https://example.com/api?x=1&y=2)"),
            "resuelve enlaces relativos: {text}"
        );
        assert!(
            text.contains("[sitio](https://rust-lang.org/)"),
            "conserva enlaces absolutos: {text}"
        );
        assert!(text.contains("- Uno"), "{text}");
        assert!(text.contains("- Dos & tres"), "{text}");
        assert!(text.contains("fn main() {}"), "{text}");

        // Truncado con aviso.
        let (_, short) = html_to_readable(html, &base, 40);
        assert!(short.contains("contenido truncado"), "{short}");
        assert!(short.chars().count() < 160, "{short}");
    }

    #[test]
    fn parsea_resultados_de_duckduckgo_lite() {
        let html = r#"
        <a rel="nofollow" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fgpui.rs%2F&amp;rut=abc" class='result-link'>GPUI</a>
        <td class='result-snippet'>Build fast apps in <b>Rust</b> with <b>GPUI</b>.</td>
        <a rel="nofollow" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fdocs.rs%2Fgpui%2Flatest%2Fgpui%2F&amp;rut=def" class='result-link'>gpui - Rust</a>
        <td class='result-snippet'>API documentation for the Rust `gpui` crate.</td>
        <a rel="nofollow" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fgpui.rs%2F&amp;rut=dup" class='result-link'>Duplicado</a>
        <td class='result-snippet'>No debe repetirse.</td>
        "#;
        let hits = parse_ddg_lite(html, 5);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].title, "GPUI");
        assert_eq!(hits[0].url, "https://gpui.rs/");
        assert_eq!(hits[0].snippet, "Build fast apps in Rust with GPUI.");
        assert_eq!(hits[1].url, "https://docs.rs/gpui/latest/gpui/");
        assert!(hits[1].snippet.contains("API documentation"));
        assert_eq!(parse_ddg_lite(html, 1).len(), 1);
    }

    #[test]
    fn parsea_resultados_de_bing() {
        let html = r#"
        <li class="b_algo"><h2><a href="https://www.rust-lang.org/">Rust Programming Language</a></h2>
        <p>Empowering everyone to build reliable and efficient software.</p></li>
        <li class="b_algo"><h2><a href="https://doc.rust-lang.org/book/">The Rust Book</a></h2>
        <p>Learn Rust with the official book.</p></li>
        "#;
        let hits = parse_bing(html, 5);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].url, "https://www.rust-lang.org/");
        assert_eq!(hits[0].title, "Rust Programming Language");
        assert!(hits[0].snippet.contains("Empowering"));
        assert_eq!(hits[1].url, "https://doc.rust-lang.org/book/");
    }

    #[test]
    fn render_body_detecta_json_y_binario() {
        let base = Url::parse("https://example.com/").unwrap();
        let json = render_body(
            br#"{"a":1,"b":[true,"x"]}"#,
            "application/json",
            &base,
            5000,
            false,
        );
        assert!(json.contains("\"a\": 1"), "{json}");
        let binary = render_body(&[0u8, 1, 2, 3, 4], "image/png", &base, 5000, false);
        assert!(binary.contains("contenido binario"), "{binary}");
        assert!(binary.contains("image/png"), "{binary}");
        let text = render_body(
            b"hola mundo",
            "text/plain; charset=utf-8",
            &base,
            5000,
            false,
        );
        assert!(text.contains("hola mundo"), "{text}");
    }

    /// Prueba real contra internet (ignorada por defecto).
    /// Ejecutar: cargo test -p kitsune-desktop live_web -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "en vivo: requiere acceso a internet"]
    async fn live_web_fetch_y_web_search() {
        let cancel: CancelFlag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let page = fetch_url("https://example.com", 5000, &cancel)
            .await
            .expect("web_fetch example.com");
        assert_eq!(page.status, 200);
        assert!(page.text.contains("Example Domain"), "{}", page.text);
        assert!(page.text.contains("HTTP: 200"), "{}", page.text);

        let results = search("rust gpui", 4, &cancel)
            .await
            .expect("web_search rust gpui");
        assert!(
            results.contains("Resultados web para \"rust gpui\""),
            "{results}"
        );
        assert!(results.contains("https://"), "{results}");
        assert!(results.contains("Usa web_fetch"), "{results}");

        // SSRF: localhost nunca debe permitirse.
        let blocked = fetch_url("http://127.0.0.1:12345/", 2000, &cancel).await;
        assert!(blocked.is_err(), "debe bloquear localhost");
    }
}
