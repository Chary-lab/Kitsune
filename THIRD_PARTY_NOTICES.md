# Avisos de terceros — Kitsune

Kitsune se distribuye bajo la licencia GNU General Public License v3.0 (ver `LICENSE`). Usa las
siguientes dependencias de terceros, cada una con su propia licencia:

## GPUI y gpui-component (GPUI Kit)

- **GPUI 0.3.0** — framework de interfaz GPU nativo de Zed Industries:
  https://github.com/zed-industries/gpui — licencia **Apache-2.0**.
- **gpui-component 1.1.0 / GPUI Kit 1.1.0** (paquetes `gpui-component`, `gpui-base`,
  `gpui-kit-assets`, `gpui-component-macros`, `gpui-kit-assets` de Longbridge):
  https://github.com/longbridge/gpui-kit — licencia **Apache-2.0**.
- **gpui_platform 0.3.0** (selección de backend de plataforma de GPUI) — **Apache-2.0**.

## Suite CLI de Blood

- Herramientas (`bgrep`, `bfd`, `bjq`, `bdu`, `bawk`, `bdiff`, `bbat`, `bsed`,
  `bsort`, `bwc`, `bmd`, `bcsv`, `btoml`, `bfzf`, `blood-loc`, `bsqlite`,
  `bhash`) del repositorio https://github.com/anomalyco/blood
- Licencia: MIT. Los binarios empaquetados se acompañan de sus avisos de
  licencia en `resources/blood-tools/LICENSE`.

## Crates Rust

Las licencias de los crates Rust se listan en `Cargo.lock` (MIT/Apache-2.0 en
su mayoría). La GUI de escritorio (`kitsune-desktop`) usa:

- `gpui`, `gpui-component`, `gpui_platform` (Apache-2.0) — interfaz nativa GPU y componentes.
- `tokio` (MIT) — runtime asíncrono para el motor agéntico y subprocesos.
- `reqwest` con `rustls-tls` (MIT/Apache-2.0) — cliente HTTP/SSE para proveedores LLM.
- `serde`, `serde_json` (MIT/Apache-2.0) — serialización y esquemas de herramientas.
- `async-channel` (Apache-2.0/MIT) — canales UI ↔ motor.
- `futures` (MIT/Apache-2.0) — composición asíncrona (`join_all`, streams SSE).
- `sha2` (MIT/Apache-2.0) — huellas de llamadas y determinismo.
- `regex` (MIT/Apache-2.0) — filtros de compresión y clasificación de shell.

La CLI (`kitsune-cli`) y el núcleo (`kitsune-core`) usan además `clap`, `thiserror`,
`rusqlite` (bundled SQLite, dominio público) y `reqwest` en modo bloqueante.

El código propio de Kitsune se distribuye bajo GNU GPLv3.

Este archivo se mantiene actualizado a medida que se añaden dependencias.
