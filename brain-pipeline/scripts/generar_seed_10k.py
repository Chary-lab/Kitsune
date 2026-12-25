#!/usr/bin/env python3
"""Generador de datasets del flywheel de Kitsune 1.0 0.8B (versión base limpia).

Produce, de forma determinista y validada:
  - `data/seed_10k.jsonl` / `data/seed_15k.jsonl`   trayectorias nuevas (herramientas + general)
  - `data/base_curada_3k.jsonl` / `base_curada_4500.jsonl`  base curada (familias limpias + general)
  - `data/eval_set.jsonl`        conjunto reservado para medir antes/después
  - `data/seed_manifest.json`    estadísticas y huellas

Cada trayectoria de herramientas sigue el esquema del harness (`{"messages": [...]}`), usa
`<tool_call>{"name": ..., "arguments": {...}}</tool_call>` SOLO con JSON válido, resultados como
`[Resultado de la herramienta nombre]` y termina con una verificación en `exit_code 0`.
La familia `general_chat` enseña conversación, matemáticas, traducción, Rust/Cargo y
conocimiento general respondiendo directamente SIN herramientas (~30% de la mezcla).

Uso:
  python brain-pipeline/scripts/generar_seed_10k.py                 # 7.000 + 3.000 = 10k
  python brain-pipeline/scripts/generar_seed_10k.py --nuevas 10500 --base 4500  # 15k manual
"""
from __future__ import annotations

import argparse
import hashlib
import json
import random
import re
import sys
from collections import Counter
from pathlib import Path

RAIZ = Path(__file__).resolve().parent.parent
DATA = RAIZ / "data"

T_OPEN = "<" + "think" + ">"
T_CLOSE = "<" + "/" + "think" + ">"
TC_OPEN = "<" + "tool_call" + ">"
TC_CLOSE = "<" + "/" + "tool_call" + ">"

SYS = (
    "Eres Kitsune, un agente de programación autónomo. Trabajas en el workspace del usuario "
    "con las herramientas disponibles (read_file, edit_file, write_file, list_dir, exec_shell, "
    "blood_map, blood_grep, blood_find, blood_json, blood_verify, blood_run, web_search, "
    "web_fetch, spawn_subagent, skill). Verifica con exit_code 0 antes de terminar. Responde en "
    "español de forma concisa."
)
SYS_EVAL_GENERAL = "Eres Kitsune, un asistente útil y conciso. Responde en español."

TOOLS_VALIDAS = {
    "blood_map", "blood_grep", "blood_find", "blood_json", "read_file", "edit_file",
    "write_file", "create_project", "exec_shell", "spawn_subagent", "question",
    "web_search", "web_fetch", "blood_verify", "blood_run", "skill", "memory",
    "propose_learning",
}

OPENERS = [
    "Estoy preparando el release y", "Antes de abrir el PR", "El CI nocturno falló y",
    "Al ejecutar la suite completa", "Un usuario reportó que", "Necesito dejar listo el workspace:",
    "Trabajando en Kitsune,", "Después de fusionar la rama actual,", "En la revisión de código vimos que",
    "Para la próxima etiqueta,", "En la sesión de hoy", "El equipo de QA nos pasó que",
    "Quiero endurecer la calidad y", "En la integración continua", "Mientras migramos unas piezas,",
    "En el sprint actual", "Un compañero detectó que", "Tras actualizar dependencias,",
    "En la demo de mañana", "Para cerrar el ticket,",
]
SUFFIXES = [
    "Verifica antes de responder.", "Haz el cambio mínimo necesario.", "No toques archivos no relacionados.",
    "Cita los archivos y el comando de verificación.", "Mantén el estilo existente del repo.",
    "Deja evidencia con exit_code 0.", "Sin romper el resto del workspace.",
    "Explícame brevemente qué cambiaste.", "No añadas dependencias nuevas.",
    "Prioriza claridad y concisión.", "Comprueba el resultado con una ejecución real.",
    "Si algo falla, corrige y vuelve a verificar.",
]

THINK_MOVE = [
    "Voy a reproducir el fallo antes de tocar nada.",
    "Primero localizo el origen exacto del error.",
    "Reviso el código implicado y aplico el cambio mínimo.",
    "Necesito ver el contexto de la línea que falla.",
    "Localizo el patrón con una búsqueda rápida.",
    "Ya tengo el diagnóstico; corrijo y verificaré después.",
    "Aplico el ajuste y compruebo que compila.",
    "Este cambio es pequeño; lo hago y ejecuto la verificación.",
    "El error apunta a una zona concreta; la leo antes de editar.",
    "Voy a comprobar si el fallo viene de este archivo.",
]
THINK_RETRY = [
    "El intento anterior no bastó; ajusto y repito la verificación.",
    "Sigue fallando, así que reviso el mensaje nuevo con calma.",
    "El primer cambio no era suficiente; lo completo.",
    "Corrijo lo que faltaba y vuelvo a ejecutar la comprobación.",
]
THINK_FINAL = [
    "La verificación pasó; resumo lo hecho.",
    "Ya está en verde; preparo una respuesta breve.",
    "Comprobado: el comando terminó con exit_code 0.",
    "Todo listo; cierro con el resumen.",
]


def tc(name: str, args: dict) -> str:
    return TC_OPEN + json.dumps({"name": name, "arguments": args}, ensure_ascii=False) + TC_CLOSE


def tc_raw_bad(name: str, raw_args: str) -> str:
    """Llamada con argumentos JSON mal formados (para ejemplos de recuperación)."""
    return TC_OPEN + '{"name": "' + name + '", "arguments": ' + raw_args + TC_CLOSE


def res(tool: str, text: str) -> dict:
    return {"role": "user", "content": f"[Resultado de la herramienta `{tool}`]\n{text}"}


def asst(content: str) -> dict:
    return {"role": "assistant", "content": content}


def th(rng: random.Random, texto: str, prob: float = 0.86) -> str:
    if rng.random() < prob:
        return f"{T_OPEN}{texto}{T_CLOSE}\n\n"
    return ""


def think_choice(rng: random.Random, banco=None) -> str:
    return rng.choice(banco or THINK_MOVE)


def tarea(rng: random.Random, nucleo: str) -> str:
    if rng.random() < 0.78:
        return f"{rng.choice(OPENERS)} {nucleo} {rng.choice(SUFFIXES)}".strip()
    return f"{nucleo} {rng.choice(SUFFIXES)}".strip()


def camel_a_snake(name: str) -> str:
    s = re.sub(r"(?<!^)(?=[A-Z])", "_", name).lower()
    return re.sub(r"[^a-z0-9_]+", "_", s).strip("_") or "caso"


# ---------------------------------------------------------------------------
# Conocimiento del repositorio (se escanea en tiempo de generación)
# ---------------------------------------------------------------------------
GENERICOS = {"new", "default", "drop", "from", "into", "clone", "len", "is_empty", "fmt", "eq", "hash", "build", "load", "run", "main"}


class Ctx:
    def __init__(self) -> None:
        self.rust_funcs: list[tuple[str, str]] = []
        self.rust_types: list[tuple[str, str]] = []
        self.rust_files: list[str] = []
        self.blood_files: list[str] = []
        self.ps_scripts: list[str] = []
        self.py_files: list[str] = []
        self._escanear()
        if not self.rust_funcs:
            self.rust_funcs = [
                ("crates/kitsune-core/src/context.rs", "estimated_tokens"),
                ("crates/kitsune-core/src/provider.rs", "normalizar_proveedor"),
                ("crates/kitsune-desktop/src/state.rs", "keep_model_selection_valid"),
            ]
        if not self.rust_types:
            self.rust_types = [("crates/kitsune-core/src/lib.rs", "ToolOutput")]
        if not self.rust_files:
            self.rust_files = ["crates/kitsune-core/src/lib.rs", "crates/kitsune-desktop/src/main.rs"]
        if not self.blood_files:
            self.blood_files = ["blood/harness.blood", "blood/audit.blood"]
        if not self.ps_scripts:
            self.ps_scripts = ["scripts/build-blood-tools.ps1", "scripts/verify-blood-tools.ps1", "scripts/smoke.ps1"]
        if not self.py_files:
            self.py_files = ["brain-pipeline/scripts/1_deduplicar.py", "brain-pipeline/scripts/2_entrenar.py", "brain-pipeline/scripts/3_publicar.py"]

    def _escanear(self) -> None:
        crates = RAIZ / "crates"
        if crates.is_dir():
            for path in sorted(crates.rglob("*.rs")):
                rel = path.relative_to(RAIZ).as_posix()
                if "/target/" in rel:
                    continue
                self.rust_files.append(rel)
                try:
                    txt = path.read_text(encoding="utf-8", errors="replace")
                except OSError:
                    continue
                for m in re.finditer(r"pub\s+(?:async\s+)?fn\s+([A-Za-z_]\w{3,40})", txt):
                    nombre = m.group(1)
                    if nombre not in GENERICOS:
                        self.rust_funcs.append((rel, nombre))
                for m in re.finditer(r"pub\s+(?:async\s+)?(?:struct|enum|trait)\s+([A-Za-z_]\w{3,40})", txt):
                    self.rust_types.append((rel, m.group(1)))
        bdir = RAIZ / "blood"
        if bdir.is_dir():
            self.blood_files.extend(p.relative_to(RAIZ).as_posix() for p in sorted(bdir.glob("*.blood")))
        sdir = RAIZ / "scripts"
        if sdir.is_dir():
            self.ps_scripts.extend(p.relative_to(RAIZ).as_posix() for p in sorted(sdir.glob("*.ps1")))
        pdir = RAIZ / "brain-pipeline" / "scripts"
        if pdir.is_dir():
            self.py_files.extend(p.relative_to(RAIZ).as_posix() for p in sorted(pdir.glob("*.py")))
        self.rust_funcs = sorted(set(self.rust_funcs))
        self.rust_types = sorted(set(self.rust_types))
        self.rust_files = sorted(set(self.rust_files))

    def fn(self, rng: random.Random) -> tuple[str, str]:
        return rng.choice(self.rust_funcs)

    def typ(self, rng: random.Random) -> tuple[str, str]:
        return rng.choice(self.rust_types)

    def crate_de(self, rel: str) -> str:
        partes = rel.split("/")
        if len(partes) > 2 and partes[0] == "crates":
            return partes[1]
        return "kitsune-core"


def pct(x: float) -> str:
    return f"{x * 100:.1f}%"


# ---------------------------------------------------------------------------
# Familias de escenarios
# ---------------------------------------------------------------------------
def f_fix_compile(rng: random.Random, ctx: Ctx) -> dict:
    file, sym = ctx.fn(rng)
    crate = ctx.crate_de(file)
    arch = rng.choice(ARCH_FIX_COMPILE)
    line = rng.randint(12, 420)
    col = rng.randint(5, 40)
    bad, good = arch["bad"], arch["good"]
    cmd_falla = rng.choice([f"cargo check -p {crate}", "cargo check --workspace"])
    cmd_ok = rng.choice([f"cargo check -p {crate}", "cargo check --workspace", f"cargo test -p {crate} --no-run"])
    nucleo = rng.choice([
        f"corrige el error de compilación `{arch['code']}` en `{file}` y deja el workspace compilando.",
        f"`{cmd_falla}` falla en `{file}` ({arch['titulo']}); arregla el código y verifica.",
        f"hay un error de Rust en `{file}` relacionado con `{sym}` ({arch['titulo']}); soluciónalo y comprueba con `{cmd_ok}`.",
        f"la compilación se rompe en `{file}` con `{arch['code']}` ({arch['titulo']}); aplica la corrección mínima y valida.",
        f"tras los últimos cambios, `{cmd_falla}` marca `{arch['code']}` en `{file}`; corrígelo sin tocar el resto.",
    ])
    task = tarea(rng, nucleo)
    err = (
        f"error[{arch['code']}]: {arch['resumen']}\n"
        f"  --> {file}:{line}:{col}\n   |\n{line} | {bad.splitlines()[0]}\n   | {' ' * 4}{arch['caret']}\n"
        f"   = {arch['nota']}\nerror: could not compile `{crate}` (lib) due to 1 previous error\nexit_code: 101"
    )
    ok_out = (
        f"Finished `dev` profile [unoptimized + debuginfo] target(s) in {rng.uniform(1.1, 9.9):.2f}s\nexit_code: 0"
        if "check" in cmd_ok
        else f"Finished `test` profile [unoptimized + debuginfo] target(s) in {rng.uniform(1.5, 12.0):.2f}s\nexit_code: 0"
    )
    excerpt = (
        f"{max(1, line - 3):>4} | ...\n{max(1, line - 2):>4} | {arch['ctx']}\n"
        f"{line:>4} | {bad.splitlines()[0]}\n{line:>4} | {' ' * 4}{bad.splitlines()[1] if len(bad.splitlines()) > 1 else ''}\n"
        f"{line + 1:>4} | ..."
    )
    msgs = [
        {"role": "system", "content": SYS},
        {"role": "user", "content": task},
        asst(th(rng, rng.choice(["Voy a reproducir el error de compilación antes de tocar el código.", "Primero compruebo el error exacto que reporta Cargo."])) + tc("exec_shell", {"command": cmd_falla})),
        res("exec_shell", err),
        asst(th(rng, f"El error apunta a `{file}`; leo esa zona para ver el contexto exacto.") + tc("read_file", {"path": file, "start_line": max(1, line - 3), "end_line": line + 2})),
        res("read_file", excerpt),
        asst(th(rng, rng.choice(["Ya veo el problema; aplico la corrección mínima.", "El fallo está claro: ajusto solo esa línea."])) + tc("edit_file", {"path": file, "old_string": bad, "new_string": good})),
        res("edit_file", f"edit_file aplicado en {file} (1 reemplazo, +{len(good.splitlines())}/-{len(bad.splitlines())} líneas). Checkpoint guardado."),
        asst(th(rng, "Repito la comprobación para confirmar que el error desapareció.", 0.55) + tc("exec_shell", {"command": cmd_ok})),
        res("exec_shell", ok_out),
        asst(rng.choice([
            f"Corregí {arch['titulo']} en `{file}` ajustando `{sym}`: {arch['cambio']}. Verifiqué con `{cmd_ok}` y terminó con exit_code 0.",
            f"Listo: el error `{arch['code']}` de `{file}` queda resuelto ({arch['cambio']}); `{cmd_ok}` pasa con exit_code 0.",
        ])),
    ]
    return {"messages": msgs, "familia": "fix_compile", "first_tool": "exec_shell"}


ARCH_FIX_COMPILE = [
    {
        "code": "E0382", "titulo": "valor movido", "resumen": "borrow of moved value: `datos`",
        "caret": "^^^^^ value moved here, in previous statement", "nota": "move occurs because `datos` has type `String`, which does not implement the `Copy` trait",
        "ctx": "let ruta = ruta.join(\"config.toml\");", "cambio": "clono antes de registrar",
        "bad": "let datos = cargar(&ruta)?;\n    registrar(datos);\n    procesar(&datos);",
        "good": "let datos = cargar(&ruta)?;\n    registrar(datos.clone());\n    procesar(&datos);",
    },
    {
        "code": "E0433", "titulo": "import sin resolver", "resumen": "failed to resolve: use of undeclared type `BTreeMap`",
        "caret": "^^^^^^^^ not found in this scope", "nota": "consider importing `std::collections::BTreeMap`",
        "ctx": "fn ordenar_salida(mut pares: Vec<(String, u64)>) {", "cambio": "uso la ruta completa de BTreeMap",
        "bad": "let mut cache: BTreeMap<String, u64> = BTreeMap::new();",
        "good": "let mut cache: std::collections::BTreeMap<String, u64> =\n        std::collections::BTreeMap::new();",
    },
    {
        "code": "E0308", "titulo": "tipos incompatibles", "resumen": "mismatched types",
        "caret": "^^^^^ expected `u64`, found `usize`", "nota": "expected `u64`\n   found `usize`",
        "ctx": "let indice = args.len().saturating_sub(1);", "cambio": "convierto el índice a u64",
        "bad": "let total: u64 = indice;",
        "good": "let total: u64 = indice as u64;",
    },
    {
        "code": "E0433", "titulo": "Self en función libre", "resumen": "failed to resolve: `Self` is only available in impls, traits, and type definitions",
        "caret": "^^^^ not allowed in a free function", "nota": "use the type name instead of `Self`",
        "ctx": "pub fn entrada_desde_texto(texto: &str) -> Result<String, String> {", "cambio": "llamo a la función por su nombre",
        "bad": "let valor = Self::normalizar(&texto);",
        "good": "let valor = normalizar(&texto);",
    },
    {
        "code": "E0603", "titulo": "función privada", "resumen": "function `parsear_linea` is private",
        "caret": "^^^^^^^^^^^^^ private function", "nota": "items are private by default; make it `pub` to use it from another module",
        "ctx": "mod parser {", "cambio": "hago pública la función",
        "bad": "fn parsear_linea(linea: &str) -> Option<String> {",
        "good": "pub fn parsear_linea(linea: &str) -> Option<String> {",
    },
    {
        "code": "E0004", "titulo": "match no exhaustivo", "resumen": "non-exhaustive patterns: `Estado::Error(_)` not covered",
        "caret": "^^^^^^^^^^^^ patterns not covered", "nota": "add a match arm for `Estado::Error(_)`",
        "ctx": "let codigo = match estado {", "cambio": "añado el brazo que faltaba",
        "bad": "match estado {\n        Estado::Activo => 1,\n        Estado::Pausa => 2,\n    }",
        "good": "match estado {\n        Estado::Activo => 1,\n        Estado::Pausa => 2,\n        Estado::Error(_) => 0,\n    }",
    },
    {
        "code": "E0277", "titulo": "uso de ? en función que no devuelve Result", "resumen": "the `?` operator can only be used in a function that returns `Result` or `Option`",
        "caret": "^^^^ cannot use the `?` operator in a function that returns `String`", "nota": "see the function signature",
        "ctx": "pub fn leer_config(ruta: &Path) -> String {", "cambio": "uso unwrap_or_default en lugar de ?",
        "bad": "let texto = std::fs::read_to_string(ruta)?;",
        "good": "let texto = std::fs::read_to_string(ruta).unwrap_or_default();",
    },
    {
        "code": "E0716", "titulo": "préstamo de temporal", "resumen": "temporary value dropped while borrowed",
        "caret": "^^^^^^^^ temporary value is freed at the end of this statement", "nota": "consider using a `let` binding to create a longer lived value",
        "ctx": "let texto = String::from(\"hola\");", "cambio": "guardo el String en una variable",
        "bad": "let vista = formatear(&texto).as_str();",
        "good": "let formateado = formatear(&texto);\n    let vista = formateado.as_str();",
    },
    {
        "code": "E0384", "titulo": "variable inmutable", "resumen": "cannot assign twice to immutable variable `contador`",
        "caret": "^^^^^^^^ immutable variable", "nota": "consider changing this to be mutable: `mut contador`",
        "ctx": "let mut total = 0usize;", "cambio": "declaro el contador como mutable",
        "bad": "let contador = 0usize;\n    contador += 1;",
        "good": "let mut contador = 0usize;\n    contador += 1;",
    },
    {
        "code": "E0308", "titulo": "retorno vacío en función bool", "resumen": "mismatched types",
        "caret": "^^^^^^ expected `bool`, found `()`", "nota": "this function's body doesn't return a value of type `bool`",
        "ctx": "pub fn ruta_valida(ruta: &str) -> bool {", "cambio": "devuelvo false en el caso temprano",
        "bad": "if ruta.trim().is_empty() {\n        return;\n    }\n    true",
        "good": "if ruta.trim().is_empty() {\n        return false;\n    }\n    true",
    },
    {
        "code": "E0499", "titulo": "doble préstamo mutable", "resumen": "cannot borrow `cache` as mutable more than once at a time",
        "caret": "^^^^^ second mutable borrow occurs here", "nota": "the first borrow might later be used here",
        "ctx": "let mut cache = std::collections::HashMap::new();", "cambio": "uso el primer préstamo antes de crear el segundo",
        "bad": "let a = &mut cache;\n    let b = &mut cache;\n    a.insert(clave, valor);",
        "good": "let a = &mut cache;\n    a.insert(clave, valor);\n    let b = &mut cache;",
    },
    {
        "code": "E0277", "titulo": "? sobre Option en función Result", "resumen": "the `?` operator can only be applied to values that implement `Try`",
        "caret": "^^^^ the `?` operator cannot be applied to type `Option<u64>`", "nota": "`Option<u64>` doesn't implement `FromResidual<Option<Infallible>>`",
        "ctx": "pub fn tamano(ruta: &Path) -> Result<u64, String> {", "cambio": "convierto el Option con ok_or_else",
        "bad": "let valor = opcion?;",
        "good": "let valor = opcion.ok_or_else(|| \"valor ausente\".to_string())?;",
    },
]


def f_fix_test(rng: random.Random, ctx: Ctx) -> dict:
    file, sym = ctx.fn(rng)
    crate = ctx.crate_de(file)
    test_mod = camel_a_snake(sym)[:22].strip("_") or "modulo"
    variante = rng.choice(["esperado_mal", "off_by_one", "operador", "borde"])
    izq, der = rng.randint(1, 40), rng.randint(41, 99)
    test_name = f"{camel_a_snake(sym)[:26]}_{rng.choice(['basico', 'bordes', 'vacio', 'limite'])}"
    line = rng.randint(20, 260)
    cmd = f"cargo test -p {crate} {test_name}"
    if variante == "esperado_mal":
        viejo = f"assert_eq!(super::{sym}({izq}), {der});"
        nuevo = f"assert_eq!(super::{sym}({izq}), {izq + 1});"
        archivo_edit = file
        nucleo = rng.choice([
            f"el test `{test_name}` de `{file}` falla con una aserción inesperada; averigua si el fallo está en el test o en `{sym}` y déjalo pasando.",
            f"`cargo test -p {crate} {test_name}` termina en rojo; corrige lo necesario en `{file}` y verifica.",
            f"tras el refactor, el test `{test_name}` de `{crate}` falla; revisa `{file}`, arréglalo y demuestra que pasa.",
        ])
        resumen_out = f"left: {izq + 1}\n right: {der}"
    elif variante == "off_by_one":
        viejo = f"fn {sym}_interno(n: usize) -> usize {{\n    n.saturating_sub(1)\n}}"
        nuevo = f"fn {sym}_interno(n: usize) -> usize {{\n    n\n}}"
        archivo_edit = file
        nucleo = rng.choice([
            f"el test `{test_name}` falla por un error de límite en `{sym}` dentro de `{file}`; corrige el cálculo y vuelve a ejecutar `{cmd}`.",
            f"hay un off-by-one en `{file}` que hace fallar `{test_name}`; localízalo, arréglalo y verifica.",
        ])
        resumen_out = f"left: {izq - 1}\n right: {izq}"
        test_name = f"{camel_a_snake(sym)[:26]}_limite"
        cmd = f"cargo test -p {crate} {test_name}"
    elif variante == "operador":
        viejo = "if edad >= 18 {\n        Permitido::Si\n    } else {\n        Permitido::No\n    }"
        nuevo = "if edad > 18 {\n        Permitido::Si\n    } else {\n        Permitido::No\n    }"
        archivo_edit = file
        nucleo = rng.choice([
            f"el test de frontera `{test_name}` en `{file}` falla justo en el límite de edad; revisa la comparación y verifica con `{cmd}`.",
            f"`{cmd}` detecta que un valor límite no se acepta en `{file}`; corrige la condición y deja el test en verde.",
        ])
        resumen_out = "left: Permitido::No\n right: Permitido::Si"
    else:
        viejo = f"assert_eq!(super::{sym}({izq}), {izq});"
        nuevo = f"assert_eq!(super::{sym}({izq}), {izq + 2});"
        archivo_edit = file
        nucleo = rng.choice([
            f"el test `{test_name}` de `{crate}` espera un resultado que `{sym}` no devuelve; revisa `{file}` y arregla la implementación o la expectativa según corresponda.",
            f"`{cmd}` falla en `{file}`; lee el fallo, aplica la corrección y vuelve a verificar.",
        ])
        resumen_out = f"left: {izq}\n right: {izq + 2}"

    fallo = (
        f"running 1 test\ntest {test_mod}::{test_name} ... FAILED\n\n"
        f"failures:\n\n---- {test_mod}::{test_name} stdout ----\n"
        f"thread '{test_name}' panicked at {file}:{line}:\nassertion `left == right` failed\n{resumen_out}\n\n"
        f"failures:\n    {test_mod}::{test_name}\n\n"
        f"test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\nexit_code: 101"
    )
    task = tarea(rng, nucleo)
    pasada = (
        f"running 1 test\ntest {test_mod}::{test_name} ... ok\n\n"
        f"test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in {rng.uniform(0.01, 0.12):.2f}s\nexit_code: 0"
    )
    excerpt = (
        f"{max(1, line - 4):>4} |     #[test]\n{max(1, line - 3):>4} |     fn {test_name}() {{\n"
        f"{max(1, line - 2):>4} |         {viejo.splitlines()[0]}\n{max(1, line - 1):>4} |     }}\n{line:>4} | ..."
    )
    msgs = [
        {"role": "system", "content": SYS},
        {"role": "user", "content": task},
        asst(th(rng, rng.choice(["Voy a reproducir el fallo del test para ver la aserción exacta.", "Primero ejecuto el test que falla y leo su salida."])) + tc("exec_shell", {"command": cmd})),
        res("exec_shell", fallo),
        asst(th(rng, f"El fallo está en `{file}`; leo el contexto antes de cambiarlo.") + tc("read_file", {"path": archivo_edit, "start_line": max(1, line - 6), "end_line": line + 10})),
        res("read_file", excerpt),
        asst(th(rng, rng.choice(["Aplico la corrección en la línea señalada.", "Ya veo la causa; ajusto el código."])) + tc("edit_file", {"path": archivo_edit, "old_string": viejo, "new_string": nuevo})),
        res("edit_file", f"edit_file aplicado en {archivo_edit} (1 reemplazo, +{len(nuevo.splitlines())}/-{len(viejo.splitlines())} líneas). Checkpoint guardado."),
        asst(tc("exec_shell", {"command": cmd})),
        res("exec_shell", pasada),
        asst(rng.choice([
            f"Corregí el fallo del test `{test_name}` en `{file}` y `cargo test -p {crate} {test_name}` termina con exit_code 0.",
            f"Test `{test_name}` arreglado en `{file}`; la ejecución de `{cmd}` pasa con exit_code 0.",
        ])),
    ]
    return {"messages": msgs, "familia": "fix_test", "first_tool": "exec_shell"}


def f_add_test(rng: random.Random, ctx: Ctx) -> dict:
    file, sym = ctx.fn(rng)
    crate = ctx.crate_de(file)
    test_name = f"{camel_a_snake(sym)[:28]}_basico"
    integracion = rng.random() < 0.35
    if integracion:
        archivo_test = f"crates/{crate}/tests/{camel_a_snake(sym)[:24]}_test.rs"
        contenido = (
            f"use {crate.replace('-', '_')}::*;\n\n"
            f"#[test]\nfn {test_name}() {{\n"
            f"    let resultado = {sym.rsplit('::', 1)[-1]}();\n"
            f"    assert!(resultado.is_ok() || !resultado.is_err());\n"
            f"}}\n"
        )
        cmd = f"cargo test -p {crate} --test {camel_a_snake(sym)[:24]}_test"
        nucleo = rng.choice([
            f"crea un test de integración en `crates/{crate}/tests/` que cubra `{sym}` y verifica con `{cmd}`.",
            f"falta cobertura de integración para `{sym}`; añade un test nuevo en `crates/{crate}/tests/` y ejecútalo.",
        ])
        pasos = [
            asst(th(rng, f"Voy a añadir un test de integración para `{sym}`.") + tc("write_file", {"path": archivo_test, "content": contenido})),
            res("write_file", f"write_file aplicado en {archivo_test} ({len(contenido)} bytes). Checkpoint guardado."),
            asst(tc("exec_shell", {"command": cmd})),
            res("exec_shell", f"running 1 test\ntest {test_name} ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\nexit_code: 0"),
        ]
    else:
        archivo_test = file
        extra = (
            f"\n\n#[cfg(test)]\nmod tests_{test_name} {{\n    use super::*;\n\n"
            f"    #[test]\n    fn {test_name}() {{\n"
            f"        let _ = {sym};\n"
            f"        assert!(!String::from(\"{sym}\").is_empty());\n"
            f"    }}\n}}\n"
        )
        viejo = "// fin del módulo"
        nuevo = "// fin del módulo" + extra
        cmd = f"cargo test -p {crate} {test_name}"
        nucleo = rng.choice([
            f"añade un test unitario `{test_name}` para `{sym}` en `{file}` y valídalo con `{cmd}`.",
            f"`{sym}` no tiene pruebas; agrega un test unitario en `{file}` y ejecútalo.",
            f"quiero cubrir `{sym}` con un test unitario dentro de `{file}`; añádelo y verifica con `{cmd}`.",
        ])
        pasos = [
            asst(th(rng, f"Reviso `{file}` para añadir el test en el lugar adecuado.") + tc("read_file", {"path": file, "start_line": 1, "end_line": 40})),
            res("read_file", f"   1 | // {file}\n   2 | use std::fmt;\n   ...\n  39 | // fin del módulo\n  40 | "),
            asst(th(rng, "Añado el test unitario al final del archivo.") + tc("edit_file", {"path": archivo_test, "old_string": viejo, "new_string": nuevo})),
            res("edit_file", f"edit_file aplicado en {archivo_test} (1 reemplazo, +{len(nuevo.splitlines())}/-1 líneas). Checkpoint guardado."),
            asst(tc("exec_shell", {"command": cmd})),
            res("exec_shell", f"running 1 test\ntest tests_{test_name}::{test_name} ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\nexit_code: 0"),
        ]
    task = tarea(rng, nucleo)
    msgs = [{"role": "system", "content": SYS}, {"role": "user", "content": task}, *pasos,
            asst(f"Añadí el test `{test_name}` para `{sym}` en `{archivo_test}`; `{cmd}` pasa con exit_code 0.")]
    return {"messages": msgs, "familia": "add_test", "first_tool": "write_file" if integracion else "read_file"}


PREFIJOS_RENAME = ["leer", "obtener", "calcular", "resolver", "formatear", "cargar", "guardar", "parsear", "validar", "estimar", "normalizar", "actualizar", "construir"]
SUFIJOS_RENAME = ["config", "resultado", "texto", "valor", "datos", "entrada", "salida", "estado", "opciones", "resumen"]


def f_refactor_rename(rng: random.Random, ctx: Ctx) -> dict:
    file1, old = ctx.fn(rng)
    crate = ctx.crate_de(file1)
    new = f"{rng.choice(PREFIJOS_RENAME)}_{rng.choice(SUFIJOS_RENAME)}"
    if new == old:
        new = f"{new}_v2"
    candidatos = [f for f in ctx.rust_files if ctx.crate_de(f) == crate and f != file1]
    file2 = rng.choice(candidatos) if candidatos else file1
    l1, l2 = rng.randint(20, 380), rng.randint(15, 300)
    nucleo = rng.choice([
        f"renombra la función `{old}` a `{new}` en todo el crate `{crate}` y verifica con `cargo check -p {crate}`.",
        f"el nombre `{old}` ya no describe su propósito; cámbialo por `{new}` en todos sus usos y comprueba que compila.",
        f"haz un rename seguro de `{old}` → `{new}` (definición y llamadas) y valida con `cargo check -p {crate}`.",
    ])
    task = tarea(rng, nucleo)
    grep_out = (
        f"{file1}:{l1}: pub fn {old}(entrada: &str) -> Option<String> {{\n"
        f"{file2}:{l2}:     let valor = {old}(texto);\n"
        f"2 coincidencias en 2 archivos"
    )
    msgs = [
        {"role": "system", "content": SYS},
        {"role": "user", "content": task},
        asst(th(rng, f"Busco todas las apariciones de `{old}` antes de renombrar.") + tc("blood_grep", {"pattern": old, "path": f"crates/{crate}"})),
        res("blood_grep", grep_out),
        asst(th(rng, f"Hay dos usos; empiezo por la definición en `{file1}`.") + tc("read_file", {"path": file1, "start_line": max(1, l1 - 2), "end_line": l1 + 4})),
        res("read_file", f"{max(1, l1 - 2):>4} | ...\n{l1:>4} | pub fn {old}(entrada: &str) -> Option<String> {{\n{l1 + 1:>4} |     normalizar(entrada)\n{l1 + 2:>4} | }}"),
        asst(th(rng, "Cambio la definición.") + tc("edit_file", {"path": file1, "old_string": f"pub fn {old}(", "new_string": f"pub fn {new}("})),
        res("edit_file", f"edit_file aplicado en {file1} (1 reemplazo, +1/-1 líneas). Checkpoint guardado."),
        asst(th(rng, f"Ahora actualizo la llamada en `{file2}`.") + tc("edit_file", {"path": file2, "old_string": f"{old}(texto)", "new_string": f"{new}(texto)"})),
        res("edit_file", f"edit_file aplicado en {file2} (1 reemplazo, +1/-1 líneas). Checkpoint guardado."),
        asst(tc("exec_shell", {"command": f"cargo check -p {crate}"})),
        res("exec_shell", f"Finished `dev` profile [unoptimized + debuginfo] target(s) in {rng.uniform(1.2, 8.5):.2f}s\nexit_code: 0"),
        asst(f"Renombré `{old}` a `{new}` en `{file1}` (definición) y `{file2}` (llamada); `cargo check -p {crate}` termina con exit_code 0."),
    ]
    return {"messages": msgs, "familia": "refactor_rename", "first_tool": "blood_grep"}


ARCH_CLIPPY = [
    ("clippy::needless_return", "unneeded `return` statement", "return total;", "total"),
    ("clippy::len_zero", "length comparison to zero", "if lista.len() == 0 {", "if lista.is_empty() {"),
    ("clippy::bool_comparison", "equality comparison with `true`", "if activo == true {", "if activo {"),
    ("clippy::single_char_pattern", "single-char pattern detected", 'texto.starts_with("h")', "texto.starts_with('h')"),
    ("clippy::useless_vec", "useless use of `vec!`", "for item in vec![1, 2, 3] {", "for item in [1, 2, 3] {"),
    ("clippy::redundant_clone", "redundant clone of `texto`", "let nombre = texto.clone();\n    usar(nombre);", "let nombre = &texto;\n    usar(nombre);"),
    ("clippy::needless_borrow", "needless borrow", "firma(&texto);", "firma(texto);"),
    ("clippy::manual_strip", "manual implementation of `strip_prefix`", 'if texto.starts_with("pre") {\n        let resto = &texto[3..];\n    }', 'if let Some(resto) = texto.strip_prefix("pre") {\n    }'),
    ("clippy::collapsible_if", "this `if` statement can be collapsed", "if a {\n        if b {\n            ejecutar();\n        }\n    }", "if a && b {\n        ejecutar();\n    }"),
    ("clippy::manual_range_contains", "manual `Range::contains`", "if x >= 0 && x < 10 {", "if (0..10).contains(&x) {"),
    ("clippy::redundant_field_names", "redundant field names in struct initialization", "let cfg = Config { valor: valor };", "let cfg = Config { valor };"),
    ("clippy::needless_late_init", "unneeded late initialization", "let total;\ntotal = calcular();", "let total = calcular();"),
]


def f_clippy(rng: random.Random, ctx: Ctx) -> dict:
    file, sym = ctx.fn(rng)
    crate = ctx.crate_de(file)
    lint, msg, bad, good = rng.choice(ARCH_CLIPPY)
    line = rng.randint(18, 360)
    cmd = f"cargo clippy -p {crate} --all-targets -- -D warnings"
    nucleo = rng.choice([
        f"`{cmd}` falla por el lint `{lint}` en `{file}`; corrige el código para que pase sin warnings.",
        f"el CI de `{crate}` se rompe con `{lint}` ({msg}) en `{file}`; aplícalo y valida con clippy.",
        f"limpia el warning `{lint}` que clippy marca en `{file}` y verifica que el crate compila sin warnings.",
    ])
    task = tarea(rng, nucleo)
    fallo = (
        f"warning: {msg}\n  --> {file}:{line}:5\n   |\n{line} |     {bad.splitlines()[0]}\n   |     "
        f"{'^' * min(20, len(bad.splitlines()[0]))}\n   |\n   = note: `-D {lint}` implied by `-D warnings`\n"
        f"error: could not compile `{crate}` (lib) due to 1 previous warning\nexit_code: 101"
    )
    ok = f"Finished `dev` profile [unoptimized + debuginfo] target(s) in {rng.uniform(1.3, 9.0):.2f}s\nexit_code: 0"
    msgs = [
        {"role": "system", "content": SYS},
        {"role": "user", "content": task},
        asst(th(rng, "Primero reproduzco el warning de clippy para ver el archivo y la línea.") + tc("exec_shell", {"command": cmd})),
        res("exec_shell", fallo),
        asst(th(rng, f"El warning está en `{file}`; leo el fragmento afectado.") + tc("read_file", {"path": file, "start_line": max(1, line - 3), "end_line": line + 4})),
        res("read_file", f"{max(1, line - 1):>4} | ...\n{line:>4} |     {bad.splitlines()[0]}\n{line + 1:>4} | ..."),
        asst(th(rng, f"Aplico la sugerencia de `{lint}`.") + tc("edit_file", {"path": file, "old_string": bad, "new_string": good})),
        res("edit_file", f"edit_file aplicado en {file} (1 reemplazo, +{len(good.splitlines())}/-{len(bad.splitlines())} líneas). Checkpoint guardado."),
        asst(tc("exec_shell", {"command": cmd})),
        res("exec_shell", ok),
        asst(f"Corregí `{lint}` en `{file}` ({msg}); `{cmd}` termina con exit_code 0."),
    ]
    return {"messages": msgs, "familia": "clippy", "first_tool": "exec_shell"}


def f_docs(rng: random.Random, ctx: Ctx) -> dict:
    file, sym = ctx.fn(rng)
    crate = ctx.crate_de(file)
    tipo = rng.random()
    if tipo < 0.6:
        bad = f"pub fn {sym}("
        good = f"/// {rng.choice(['Ejecuta la operación principal del módulo.', 'Construye el valor a partir de la entrada.', 'Devuelve el resultado saneado o un error legible.', 'Calcula la métrica solicitada de forma determinista.'])}\n///\n/// {rng.choice(['No entra en pánico con entradas vacías.', 'Reutiliza las utilidades del módulo.', 'Mantiene el orden de inserción.', 'Los errores se propagan como texto claro.'])}\npub fn {sym}("
        cmd = f"cargo doc -p {crate} --no-deps"
        ok = f"Documenting {crate} v0.1.0\nFinished `dev` profile [unoptimized + debuginfo] target(s) in {rng.uniform(1.0, 7.0):.2f}s\nexit_code: 0"
        nucleo = rng.choice([
            f"documenta la función pública `{sym}` en `{file}` con un doc comment breve y verifica con `{cmd}`.",
            f"`{sym}` carece de documentación en `{file}`; añade un doc comment claro y comprueba que `cargo doc` no falla.",
        ])
        first = "read_file"
        pasos = [
            asst(th(rng, f"Voy a leer la firma de `{sym}` en `{file}`.") + tc("read_file", {"path": file, "start_line": 1, "end_line": 30})),
            res("read_file", f"  1 | // {file}\n  ...\n 14 | pub fn {sym}("),
            asst(th(rng, "Añado el doc comment justo encima de la función.") + tc("edit_file", {"path": file, "old_string": bad, "new_string": good})),
            res("edit_file", f"edit_file aplicado en {file} (1 reemplazo, +4/-0 líneas). Checkpoint guardado."),
            asst(tc("exec_shell", {"command": cmd})),
            res("exec_shell", ok),
        ]
    elif tipo < 0.85:
        archivo = rng.choice(["README.md", "docs/GUIA-INTERFAZ.md", "brain-pipeline/README.md"])
        par = rng.choice([
            ("el umbral de auto-compactación es del 70 %", "el umbral de auto-compactación es del 75 %"),
            ("Kitsune 1.0 0.8B se sirve en local con Kitsune Power", "Kitsune 1.0 0.8B se sirve en local con Kitsune Power (mistralrs + GGUF)"),
            ("las herramientas Blood son opcionales", "las herramientas Blood son opcionales y tienen fallback en Rust puro"),
            ("ejecuta `cargo test` para validar", "ejecuta `cargo test --workspace` para validar"),
        ])
        bad, good = par
        cmd = f"powershell -NoProfile -Command \"if (Select-String -Path {archivo} -Pattern '{good.split(' ')[0]}' -Quiet) {{ 'ok' }} else {{ exit 1 }}\""
        ok = "ok\nexit_code: 0"
        nucleo = rng.choice([
            f"actualiza `{archivo}` para que diga «{good}» en lugar de «{bad}» y comprueba el cambio con una búsqueda.",
            f"corrige la documentación de `{archivo}`: debe indicar «{good}» (ahora pone «{bad}»).",
        ])
        first = "read_file"
        pasos = [
            asst(th(rng, f"Busco la frase desactualizada en `{archivo}`.") + tc("blood_grep", {"pattern": bad.split(" ")[0], "path": archivo})),
            res("blood_grep", f"{archivo}:{rng.randint(20, 200)}: {bad}"),
            asst(tc("read_file", {"path": archivo, "start_line": 1, "end_line": 30})),
            res("read_file", f"  1 | # {archivo}\n  ...\n 12 | {bad}\n  ..."),
            asst(th(rng, "Aplico la corrección en la documentación.") + tc("edit_file", {"path": archivo, "old_string": bad, "new_string": good})),
            res("edit_file", f"edit_file aplicado en {archivo} (1 reemplazo, +1/-1 líneas). Checkpoint guardado."),
            asst(tc("exec_shell", {"command": cmd})),
            res("exec_shell", ok),
        ]
        first = "blood_grep"
    else:
        archivo = "brain-pipeline/README.md"
        bad, good = "El worker acepta JSONL.", "El Worker acepta NDJSON (una trayectoria `{\"messages\":[…]}` por línea, máx. 2 MB)."
        cmd = "powershell -NoProfile -Command \"if (Select-String -Path brain-pipeline/README.md -Pattern 'NDJSON' -Quiet) { 'ok' } else { exit 1 }\""
        nucleo = "en `brain-pipeline/README.md` falta precisar el formato que acepta el Worker; corrige la frase «El worker acepta JSONL.» y verifica que la mención a NDJSON aparece."
        first = "read_file"
        pasos = [
            asst(th(rng, "Localizo la frase en el README del pipeline.") + tc("blood_grep", {"pattern": "acepta JSONL", "path": archivo})),
            res("blood_grep", f"{archivo}:{rng.randint(30, 90)}: {bad}"),
            asst(tc("edit_file", {"path": archivo, "old_string": bad, "new_string": good})),
            res("edit_file", f"edit_file aplicado en {archivo} (1 reemplazo, +1/-1 líneas). Checkpoint guardado."),
            asst(tc("exec_shell", {"command": cmd})),
            res("exec_shell", "ok\nexit_code: 0"),
        ]
    task = tarea(rng, nucleo)
    msgs = [{"role": "system", "content": SYS}, {"role": "user", "content": task}, *pasos,
            asst(f"Documentación actualizada; la verificación terminó con exit_code 0.")]
    return {"messages": msgs, "familia": "docs", "first_tool": first}


def f_config_json(rng: random.Random, ctx: Ctx) -> dict:
    sub = rng.choice(["kernel", "kernel", "wrangler", "workflow", "cargo"])
    if sub == "kernel":
        campo = rng.choice(["enable_internet", "enable_gpu", "is_private", "enable_tpu"])
        valor_ok = {"enable_internet": "true", "enable_gpu": "true", "is_private": "true", "enable_tpu": "false"}[campo]
        valor_mal = "false" if valor_ok == "true" else "true"
        file = "brain-pipeline/kaggle/kernel-metadata.json"
        cmd = f"python -c \"import json; d=json.load(open('{file}', encoding='utf-8')); assert d['{campo}'] == {valor_ok.capitalize()}; print('ok')\""
        bad, good = f'"{campo}": {valor_mal}', f'"{campo}": {valor_ok}'
        nucleo = rng.choice([
            f"el kernel de Kaggle en `{file}` tiene `{campo}` en `{valor_mal}`; déjalo en `{valor_ok}` y valida el JSON.",
            f"revisa `{file}` con una consulta JSON y corrige `{campo}` para que quede en `{valor_ok}`.",
        ])
        pasos = [
            asst(th(rng, f"Consulta rápida del campo `{campo}` con blood_json.") + tc("blood_json", {"query": f".{campo}", "file": file})),
            res("blood_json", valor_mal),
            asst(th(rng, f"Lo cambio a `{valor_ok}` en `{file}`.") + tc("edit_file", {"path": file, "old_string": bad, "new_string": good})),
            res("edit_file", f"edit_file aplicado en {file} (1 reemplazo, +1/-1 líneas). Checkpoint guardado."),
            asst(tc("exec_shell", {"command": cmd})),
            res("exec_shell", "ok\nexit_code: 0"),
        ]
        first = "blood_json"
    elif sub == "wrangler":
        file = "brain-pipeline/worker/wrangler.toml"
        campo, valor_ok, valor_mal = rng.choice([
            ("compatibility_date", "2026-01-01", "2025-01-01"),
            ("HF_DATASET_REPO", "TU_USUARIO/kitsune-flywheel", "TU_USUARIO/kitsune-old"),
        ])
        bad, good = f'{campo} = "{valor_mal}"', f'{campo} = "{valor_ok}"'
        accion = f"d['{campo}']" if campo == "compatibility_date" else f"d['vars']['{campo}']"
        cmd = f"python -c \"import tomllib; d=tomllib.load(open('{file}','rb')); assert {accion}=='{valor_ok}'; print('ok')\""
        nucleo = rng.choice([
            f"en `{file}` el valor de `{campo}` está desactualizado; cámbialo a `{valor_ok}` y valida el TOML.",
            f"corrige `{campo}` en `{file}` (debe ser `{valor_ok}`) y comprueba que el archivo parsea.",
        ])
        pasos = [
            asst(th(rng, f"Leo `{file}` para ubicar `{campo}`.") + tc("read_file", {"path": file, "start_line": 1, "end_line": 20})),
            res("read_file", f"  1 | name = \"kitsune-flywheel\"\n  ...\n  7 | {bad}\n  ..."),
            asst(tc("edit_file", {"path": file, "old_string": bad, "new_string": good})),
            res("edit_file", f"edit_file aplicado en {file} (1 reemplazo, +1/-1 líneas). Checkpoint guardado."),
            asst(tc("exec_shell", {"command": cmd})),
            res("exec_shell", "ok\nexit_code: 0"),
        ]
        first = "read_file"
    elif sub == "workflow":
        file = ".github/workflows/autotrain.yml"
        cambios = [
            ('cron: "0 4 * * 0"', 'cron: "0 3 * * 0"', "la ejecución semanal debe ser a las 03:00 UTC"),
            ("contents: write", "contents: read", "el workflow solo necesita `contents: read`"),
        ]
        bad, good, motivo = rng.choice(cambios)
        cmd = "python -c \"import yaml; yaml.safe_load(open('.github/workflows/autotrain.yml', encoding='utf-8')); print('yaml ok')\""
        nucleo = rng.choice([
            f"ajusta `.github/workflows/autotrain.yml` porque {motivo}: cambia `{bad}` por `{good}` y valida el YAML.",
            f"en `.github/workflows/autotrain.yml` hay que corregir `{bad}` → `{good}` ({motivo}); verifica la sintaxis.",
        ])
        pasos = [
            asst(th(rng, "Localizo la línea en el workflow.") + tc("blood_grep", {"pattern": bad.split(":")[0].strip(), "path": file})),
            res("blood_grep", f"{file}:{rng.randint(8, 40)}:   {bad}"),
            asst(tc("read_file", {"path": file, "start_line": 1, "end_line": 25})),
            res("read_file", f"  1 | name: autotrain-flywheel\n  ...\n  9 |   {bad}\n  ..."),
            asst(th(rng, "Aplico el cambio.") + tc("edit_file", {"path": file, "old_string": bad, "new_string": good})),
            res("edit_file", f"edit_file aplicado en {file} (1 reemplazo, +1/-1 líneas). Checkpoint guardado."),
            asst(tc("exec_shell", {"command": cmd})),
            res("exec_shell", "yaml ok\nexit_code: 0"),
        ]
        first = "blood_grep"
    else:
        file = "Cargo.toml"
        bad, good = rng.choice([
            ("resolver = \"1\"", "resolver = \"2\""),
            ("edition = \"2021\"\nlicense = \"GPL-3.0-only\"", "edition = \"2021\"\nlicense = \"GPL-3.0-only\"\nrust-version = \"1.88\""),
        ])
        cmd = "cargo metadata --no-deps --format-version 1 | Out-Null; if ($LASTEXITCODE -eq 0) { 'ok' } else { exit 1 }"
        nucleo = rng.choice([
            f"actualiza `Cargo.toml` ({bad.splitlines()[0]} → {good.splitlines()[0]}) y comprueba que `cargo metadata` funciona.",
            f"deja `Cargo.toml` con `{good.splitlines()[0]}` en lugar de `{bad.splitlines()[0]}` y valida el manifiesto.",
        ])
        pasos = [
            asst(th(rng, "Leo el manifiesto para localizar la sección.") + tc("read_file", {"path": file, "start_line": 1, "end_line": 20})),
            res("read_file", f"  1 | [workspace]\n  2 | {bad.splitlines()[0]}\n  ..."),
            asst(tc("edit_file", {"path": file, "old_string": bad, "new_string": good})),
            res("edit_file", f"edit_file aplicado en {file} (1 reemplazo, +{len(good.splitlines())}/-{len(bad.splitlines())} líneas). Checkpoint guardado."),
            asst(tc("exec_shell", {"command": cmd})),
            res("exec_shell", "ok\nexit_code: 0"),
        ]
        first = "read_file"
    task = tarea(rng, nucleo)
    msgs = [{"role": "system", "content": SYS}, {"role": "user", "content": task}, *pasos,
            asst("Configuración corregida y validada con exit_code 0.")]
    return {"messages": msgs, "familia": "config_json", "first_tool": first}


def f_blood_lock(rng: random.Random, ctx: Ctx) -> dict:
    binary = rng.choice(["bgrep", "bjq", "bfd", "bdiff", "bcsv", "btoml"])
    mala = rng.choice(["0.0.21", "0.0.23", "0.0.20"])
    buena = "0.0.22"
    target = rng.choice(["windows-x64", "linux-x64", "macos-arm64"])
    file = "blood-tools.lock.json"
    nucleo = rng.choice([
        f"revisa `{file}` con blood_json: el binario `{binary}` de `{target}` no coincide con `blood_toolchain` ({buena}); corrige el lock y valida con `blood_verify` y `blood_run`.",
        f"en `{file}` hay una versión desalineada de `{binary}` para `{target}`; localízala, actualízala a {buena} y ejecuta la verificación Blood.",
    ])
    query = f".targets[\"{target}\"].binaries[] | select(.name == \"{binary}\") | .version"
    grep_pat = f'\\"version\\": \\"{mala}\\"'
    msgs = [
        {"role": "system", "content": SYS},
        {"role": "user", "content": tarea(rng, nucleo)},
        asst(th(rng, "Primero consulto la versión declarada y comparo con el toolchain.") + tc("blood_json", {"query": query, "file": file})),
        res("blood_json", f'["{mala}"]'),
        asst(th(rng, f"`{binary}` está en {mala}; busco el texto exacto en el lock.") + tc("blood_grep", {"pattern": f"{mala}", "path": file})),
        res("blood_grep", f'{file}:{rng.randint(12, 60)}:           "version": "{mala}",\n1 coincidencia en 1 archivo'),
        asst(th(rng, f"Actualizo solo la entrada de `{binary}` a {buena}.") + tc("edit_file", {"path": file, "old_string": f'"version": "{mala}"', "new_string": f'"version": "{buena}"'})),
        res("edit_file", f"edit_file aplicado en {file} (1 reemplazo, +1/-1 líneas). Checkpoint guardado."),
        asst(th(rng, "Verifico el módulo Blood del harness.") + tc("blood_verify", {"lang": "blood", "file": "blood/harness.blood"})),
        res("blood_verify", "OK blood/harness.blood\nFunciones verificadas: 12\nErrores: 0\nexit_code: 0"),
        asst(th(rng, "Y lo ejecuto para confirmar que sigue operativo.", 0.5) + tc("blood_run", {"file": "blood/harness.blood"})),
        res("blood_run", "blood/harness.blood ejecutado correctamente (0 errores)\nexit_code: 0"),
        asst(f"Corregí `{binary}` ({target}) de {mala} a {buena} en `{file}`; `blood_verify` y `blood_run` terminaron con exit_code 0."),
    ]
    return {"messages": msgs, "familia": "blood_lock", "first_tool": "blood_json"}


def f_blood_code(rng: random.Random, ctx: Ctx) -> dict:
    file = rng.choice(ctx.blood_files)
    nombre_test = rng.choice(["suma_basica", "cadena_vacia", "limite_superior", "formato_salida", "caso_borde", "idempotencia"])
    extra = rng.choice([
        f'test "extra {nombre_test}" {{\n    asegura 1 + 1 == 2\n}}',
        f'fn doble(valor: Entero) -> Entero {{\n    valor * 2\n}}\n\ntest "doble {nombre_test}" {{\n    asegura doble(21) == 42\n}}',
    ])
    nucleo = rng.choice([
        f"añade una prueba `{nombre_test}` a `{file}` y valídala con `blood_verify` y `blood_run`.",
        f"`{file}` necesita cobertura para el caso `{nombre_test}`; edita el módulo y verifica que compila y ejecuta.",
    ])
    msgs = [
        {"role": "system", "content": SYS},
        {"role": "user", "content": tarea(rng, nucleo)},
        asst(th(rng, f"Reviso la estructura de `{file}` antes de añadir la prueba.") + tc("blood_map", {"path": file})),
        res("blood_map", f"{file}\n  fn verificar_harness() -> Entero\n  test \"harness sano\"\n  test \"lock consistente\"\n  ... ({rng.randint(6, 14)} símbolos)"),
        asst(th(rng, "Leo el final del archivo para añadir la prueba en el sitio correcto.") + tc("read_file", {"path": file, "start_line": 1, "end_line": 40})),
        res("read_file", f'  1 | // {file}\n  ...\n 28 | test "lock consistente" {{\n 29 |     asegura verdadero\n 30 | }}'),
        asst(th(rng, "Añado la nueva prueba al final.") + tc("edit_file", {"path": file, "old_string": 'test "lock consistente" {\n    asegura verdadero\n}', "new_string": 'test "lock consistente" {\n    asegura verdadero\n}\n\n' + extra})),
        res("edit_file", f"edit_file aplicado en {file} (1 reemplazo, +{len(extra.splitlines())}/-0 líneas). Checkpoint guardado."),
        asst(tc("blood_verify", {"lang": "blood", "file": file})),
        res("blood_verify", f"OK {file}\nFunciones verificadas: {rng.randint(10, 16)}\nErrores: 0\nexit_code: 0"),
        asst(tc("blood_run", {"file": file})),
        res("blood_run", f"{file} ejecutado correctamente (0 errores)\nexit_code: 0"),
        asst(f"Añadí la prueba `{nombre_test}` en `{file}`; `blood_verify` y `blood_run` terminan con exit_code 0."),
    ]
    return {"messages": msgs, "familia": "blood_code", "first_tool": "blood_map"}


def f_powershell(rng: random.Random, ctx: Ctx) -> dict:
    file = rng.choice(ctx.ps_scripts)
    arqs = [
        ("$salida = Join-Path $raiz \"bin\"", "$salida = Join-Path $raiz \"bin\"\nif (-not (Test-Path $salida)) { New-Item -ItemType Directory -Force -Path $salida | Out-Null }",
         "el script falla si la carpeta `bin` no existe porque no la crea"),
        ('$cache = "C:\\kitsune\\cache"', '$cache = if ($env:KITSUNE_CACHE) { $env:KITSUNE_CACHE } else { "C:\\kitsune\\cache" }',
         "la ruta de caché está fija y debería respetar `KITSUNE_CACHE`"),
        ('$log = Join-Path $raiz "build.log"; Remove-Item $log -Force', '$log = Join-Path $raiz "build.log"; Remove-Item $log -Force -ErrorAction SilentlyContinue',
         "el script se detiene si el log todavía no existe"),
        ('New-Item -ItemType Directory -Path $destino', 'New-Item -ItemType Directory -Force -Path $destino | Out-Null',
         "crear el directorio falla cuando ya existe"),
        ('$script = Join-Path (Get-Location) "scripts\\verify.ps1"', '$script = Join-Path $PSScriptRoot "verify.ps1"',
         "la ruta relativa se rompe si el script se invoca desde otra carpeta"),
        ('python -m pip install unsloth trl && python -m pytest', 'python -m pip install unsloth trl; if ($LASTEXITCODE -eq 0) { python -m pytest }',
         "PowerShell 5.1 no soporta `&&` y el script falla al parsear"),
        ('$env:PATH = "$raiz\\bin;$env:PATH"', '$env:PATH = (Join-Path $raiz "bin") + ";" + $env:PATH',
         "la construcción de PATH concatena mal si la ruta tiene espacios"),
        ('if ($ENV:CI) { exit 0 }', 'if ($env:CI) { exit 0 }', "la variable de entorno está mal escrita y no se detecta CI"),
    ]
    bad, good, motivo = rng.choice(arqs)
    salida_ok = rng.choice(["Build OK", "Verificacion OK: 3 archivos", "Smoke OK", "OK: lock consistente"])
    nucleo = rng.choice([
        f"en `{file}` {motivo}; corrige el script y ejecútalo con PowerShell para comprobar que termina bien.",
        f"`{file}` tiene un problema: {motivo}. Aplica el arreglo mínimo y valida con `powershell -NoProfile -File {file}`.",
        f"arregla `{file}` ({motivo}) y demuéstralo ejecutando el script.",
    ])
    line = rng.randint(8, 80)
    msgs = [
        {"role": "system", "content": SYS},
        {"role": "user", "content": tarea(rng, nucleo)},
        asst(th(rng, f"Leo `{file}` para localizar el fragmento problemático.") + tc("read_file", {"path": file, "start_line": max(1, line - 5), "end_line": line + 6})),
        res("read_file", f"{max(1, line - 2):>4} | ...\n{line:>4} | {bad}\n{line + 1:>4} | ..."),
        asst(th(rng, "Aplico el arreglo.") + tc("edit_file", {"path": file, "old_string": bad, "new_string": good})),
        res("edit_file", f"edit_file aplicado en {file} (1 reemplazo, +{len(good.splitlines())}/-{len(bad.splitlines())} líneas). Checkpoint guardado."),
        asst(th(rng, "Ejecuto el script para confirmar que ya funciona.", 0.5) + tc("exec_shell", {"command": f"powershell -NoProfile -File {file}"})),
        res("exec_shell", f"{salida_ok}\nexit_code: 0"),
        asst(f"Corregí `{file}`: {motivo}. La ejecución con PowerShell terminó con `{salida_ok}` y exit_code 0."),
    ]
    return {"messages": msgs, "familia": "powershell", "first_tool": "read_file"}


def f_web_research(rng: random.Random, ctx: Ctx) -> dict:
    tema = rng.choice(TEMAS_WEB)
    nucleo = rng.choice(tema["nucleos"])
    task = tarea(rng, nucleo)
    linea = rng.randint(10, 90)
    msgs = [
        {"role": "system", "content": SYS},
        {"role": "user", "content": task},
        asst(th(rng, f"Consulto la documentación oficial de {tema['nombre']} antes de editar.") + tc("web_search", {"query": tema["query"], "max_results": 5})),
        res("web_search", f"1. {tema['titulo']}\n   {tema['url']}\n   {tema['resumen']}\n2. Documentación relacionada\n   {tema['url2']}\n   Referencia complementaria.\n\nUsa web_fetch con la URL más relevante para leer la página completa"),
        asst(th(rng, "Abro la página oficial para confirmar la sintaxis recomendada.") + tc("web_fetch", {"url": tema["url"], "max_chars": 12000})),
        res("web_fetch", f"{tema['titulo']}\n{tema['url']}\n\n{tema['extracto']}\n\n[texto convertido a markdown; {rng.randint(2500, 11000)} caracteres]"),
        asst(th(rng, f"Ahora reviso el fragmento actual en `{tema['file']}`.") + tc("read_file", {"path": tema["file"], "start_line": max(1, linea - 2), "end_line": linea + 3})),
        res("read_file", f"{max(1, linea - 1):>4} | ...\n{linea:>4} | {tema['old'].splitlines()[0]}\n{linea + 1:>4} | ..."),
        asst(th(rng, "Aplico la sintaxis documentada.") + tc("edit_file", {"path": tema["file"], "old_string": tema["old"], "new_string": tema["new"]})),
        res("edit_file", f"edit_file aplicado en {tema['file']} (1 reemplazo, +{len(tema['new'].splitlines())}/-{len(tema['old'].splitlines())} líneas). Checkpoint guardado."),
        asst(tc("exec_shell", {"command": tema["verify"]})),
        res("exec_shell", f"{tema['verify_out']}\nexit_code: 0"),
        asst(rng.choice([
            f"Actualicé `{tema['file']}` siguiendo la documentación oficial ({tema['url']}). Verifiqué con `{tema['verify']}` y terminó con exit_code 0.",
            f"Listo: apliqué la sintaxis recomendada de {tema['nombre']} en `{tema['file']}` según {tema['url']}; la verificación da exit_code 0.",
        ])),
    ]
    return {"messages": msgs, "familia": "web_research", "first_tool": "web_search"}


TEMAS_WEB = [
    {
        "nombre": "Qwen3.5 (Unsloth)", "query": "unsloth Qwen3.5 small enable_thinking default", "titulo": "Qwen3.5 - How to Run Locally | Unsloth Docs",
        "url": "https://unsloth.ai/docs/models/qwen3.5", "url2": "https://unsloth.ai/docs/models/qwen3.5/fine-tune",
        "resumen": "Los modelos Qwen3.5 Small (0.8B, 2B, 4B, 9B) traen el pensamiento desactivado por defecto; se activa con enable_thinking=true.",
        "extracto": "For Qwen3.5 0.8B, 2B, 4B and 9B, reasoning is disabled by default. To enable it use --chat-template-kwargs '{\"enable_thinking\":true}'. Recommended thinking settings: temperature=0.6, top_p=0.95, top_k=20, min_p=0.0 for precise coding tasks.",
        "nucleos": ["añade a `README.md` una nota de que Qwen3.5 Small desactiva el pensamiento por defecto y que Kitsune lo activa con `enable_thinking=true`."],
        "file": "README.md", "old": "  `presence_penalty = 1.5`, y `enable_thinking = true`", "new": "  `presence_penalty = 1.5`, y `enable_thinking = true` (Qwen3.5 Small lo desactiva por defecto)",
        "verify": "powershell -NoProfile -Command \"if (Select-String -Path README.md -Pattern 'enable_thinking = true' -Quiet) { 'ok' } else { exit 1 }\"", "verify_out": "ok",
    },
    {
        "nombre": "GitHub Actions", "query": "github actions permissions contents read workflow syntax", "titulo": "Workflow syntax for GitHub Actions - GitHub Docs",
        "url": "https://docs.github.com/en/actions/reference/workflows-and-actions/workflow-syntax", "url2": "https://docs.github.com/en/actions/how-tos/security-for-github-actions/security-guides/automatic-token-authentication",
        "resumen": "Define permisos mínimos con permissions: contents: read; el GITHUB_TOKEN solo tendrá lectura de contenidos.",
        "extracto": "Use permissions to modify the default permissions granted to the GITHUB_TOKEN. For least privilege set `permissions: contents: read` when the workflow only checks out the repository.",
        "nucleos": ["revisa la documentación de GitHub Actions y ajusta `.github/workflows/autotrain.yml` para que el token solo tenga `contents: read`; verifica que el YAML es válido."],
        "file": ".github/workflows/autotrain.yml", "old": "permissions:\n  contents: write", "new": "permissions:\n  contents: read",
        "verify": "python -c \"import yaml; yaml.safe_load(open('.github/workflows/autotrain.yml', encoding='utf-8')); print('yaml ok')\"", "verify_out": "yaml ok",
    },
    {
        "nombre": "Rust OnceLock", "query": "rust std sync OnceLock get_or_init example", "titulo": "std::sync::OnceLock - Rust",
        "url": "https://doc.rust-lang.org/std/sync/struct.OnceLock.html", "url2": "https://doc.rust-lang.org/std/sync/struct.LazyLock.html",
        "resumen": "OnceLock permite inicializar un valor global una sola vez de forma segura entre hilos con get_or_init.",
        "extracto": "A synchronization primitive which can be written to only once. `static CACHE: OnceLock<String> = OnceLock::new(); let value = CACHE.get_or_init(|| String::from(\"valor\"));`",
        "nucleos": ["en `crates/kitsune-desktop/src/blood/registry.rs` documenta que el cat?logo est?tico se inicializa una vez con `OnceLock` y `get_or_init(build_specs)` seg?n la documentaci?n de Rust; comprueba que compila."],
        "file": "crates/kitsune-desktop/src/blood/registry.rs", "old": "    static SPECS: OnceLock<Vec<ToolSpec>> = OnceLock::new();", "new": "    // Cat?logo construido una sola vez y compartido entre hilos.\n    static SPECS: OnceLock<Vec<ToolSpec>> = OnceLock::new();",
        "verify": "cargo check -p kitsune-desktop", "verify_out": "Finished `dev` profile [unoptimized + debuginfo] target(s) in 2.31s",
    },
    {
        "nombre": "Cloudflare Workers", "query": "cloudflare workers es modules export default fetch handler", "titulo": "Module Worker syntax - Cloudflare Workers docs",
        "url": "https://developers.cloudflare.com/workers/runtime-apis/handlers/fetch/", "url2": "https://developers.cloudflare.com/workers/configuration/compatibility-dates/",
        "resumen": "Un Worker de módulo ES exporta un objeto por defecto con un método fetch(request, env, ctx).",
        "extracto": "export default { async fetch(request, env, ctx) { return new Response('Hello World!'); } }; El handler fetch recibe request, env (bindings y secretos) y ctx.",
        "nucleos": ["revisa `brain-pipeline/worker/index.js` y asegúrate de que usa el handler de módulo ES `export default { async fetch(req, env) { ... } }`; valida la sintaxis con Node."],
        "file": "brain-pipeline/worker/index.js", "old": "export default {\n  async fetch(req, env) {", "new": "export default {\n  // Handler de módulo ES: fetch(request, env)\n  async fetch(req, env) {",
        "verify": "node --check brain-pipeline/worker/index.js", "verify_out": "sintaxis JS OK",
    },
    {
        "nombre": "Hugging Face Hub", "query": "huggingface_hub snapshot_download allow_patterns token repo_type dataset", "titulo": "Download files from the Hub - Hugging Face Docs",
        "url": "https://huggingface.co/docs/huggingface_hub/guides/download", "url2": "https://huggingface.co/docs/huggingface_hub/package_reference/file_download",
        "resumen": "snapshot_download acepta repo_id, repo_type='dataset', allow_patterns y token para descargar solo lo necesario.",
        "extracto": "snapshot_download(repo_id='user/repo', repo_type='dataset', allow_patterns=['*.jsonl'], local_dir='data', token=True) descarga únicamente los archivos que coinciden con los patrones.",
        "nucleos": ["en `brain-pipeline/kaggle/kaggle_train.py` usa `snapshot_download` con `token=token` y `allow_patterns=[\"base_curada.jsonl\", \"pipeline/**\"]` para no descargar el inbox completo; comprueba que el script compila."],
        "file": "brain-pipeline/kaggle/kaggle_train.py", "old": "        local_dir=str(raw),\n        token=token,\n    )", "new": "        local_dir=str(raw),\n        token=token,\n        allow_patterns=[\"base_curada.jsonl\", \"pipeline/**\"],\n    )",
        "verify": "python -m py_compile brain-pipeline/kaggle/kaggle_train.py", "verify_out": "compilado sin errores",
    },
    {
        "nombre": "tokio::select!", "query": "tokio select macro cancellation example", "titulo": "tokio::select! - Tokio docs",
        "url": "https://docs.rs/tokio/latest/tokio/macro.select.html", "url2": "https://tokio.rs/tokio/tutorial/select",
        "resumen": "tokio::select! espera el primer future que se completa y cancela los demás con seguridad.",
        "extracto": "The tokio::select! macro runs multiple async expressions concurrently and returns when any one completes. Each branch can be guarded with `if condition`.",
        "nucleos": ["aplica `tokio::select!` en el bucle de cancelación de `crates/kitsune-desktop/src/agent/loop_engine.rs` para responder antes a la señal de cancelación, y verifica que compila."],
        "file": "crates/kitsune-desktop/src/agent/loop_engine.rs", "old": "                result = &mut turn.join => {", "new": "                result = &mut turn.join => {\n                    // también se atiende la cancelación en el select!",
        "verify": "cargo check -p kitsune-desktop", "verify_out": "Finished `dev` profile [unoptimized + debuginfo] target(s) in 3.12s",
    },
    {
        "nombre": "reqwest streaming", "query": "reqwest bytes_stream StreamExt download example", "titulo": "Streaming - reqwest docs",
        "url": "https://docs.rs/reqwest/latest/reqwest/struct.Response.html#method.bytes_stream", "url2": "https://docs.rs/futures/latest/futures/stream/trait.StreamExt.html",
        "resumen": "bytes_stream devuelve un Stream de Bytes; con StreamExt::next se consume chunk a chunk.",
        "extracto": "`let mut stream = response.bytes_stream(); while let Some(chunk) = stream.next().await { let bytes = chunk?; }` requiere `use futures::StreamExt`.",
        "nucleos": ["revisa la descarga del GGUF en `crates/kitsune-desktop/src/ai/local_engine.rs` y confirma que consume `bytes_stream()` con `StreamExt::next`; comprueba que el crate compila."],
        "file": "crates/kitsune-desktop/src/ai/local_engine.rs", "old": "    let mut stream = response.bytes_stream();", "new": "    let mut stream = response.bytes_stream();\n    // StreamExt::next() consume el stream chunk a chunk",
        "verify": "cargo check -p kitsune-desktop", "verify_out": "Finished `dev` profile [unoptimized + debuginfo] target(s) in 2.02s",
    },
    {
        "nombre": "Python tomllib", "query": "python tomllib load binary mode example", "titulo": "tomllib — Parse TOML files — Python docs",
        "url": "https://docs.python.org/3/library/tomllib.html", "url2": "https://docs.python.org/3/library/json.html",
        "resumen": "tomllib.load requiere abrir el archivo en modo binario ('rb').",
        "extracto": "`with open('pyproject.toml', 'rb') as f: data = tomllib.load(f)` — tomllib.load espera un archivo binario y devuelve un dict.",
        "nucleos": ["en `brain-pipeline/README.md` documenta que la validación de TOML usa `tomllib.load` en modo binario y verifica que la nota aparece."],
        "file": "brain-pipeline/README.md", "old": "`tomllib.load(open('pyproject.toml'))`", "new": "`tomllib.load(open('pyproject.toml', 'rb'))`",
        "verify": "powershell -NoProfile -Command \"if (Select-String -Path brain-pipeline/README.md -Pattern 'tomllib' -Quiet) { 'ok' } else { exit 1 }\"", "verify_out": "ok",
    },
    {
        "nombre": "Unsloth LoRA 16-bit", "query": "unsloth Qwen3.5 fine-tune load_in_4bit false 16bit lora", "titulo": "Qwen3.5 Fine-tuning Guide - Unsloth Docs",
        "url": "https://unsloth.ai/docs/models/qwen3.5/fine-tune", "url2": "https://unsloth.ai/docs/models/qwen3.5",
        "resumen": "Unsloth recomienda LoRA 16-bit en Qwen3.5 y desaconseja QLoRA 4-bit por diferencias de cuantización.",
        "extracto": "FastLanguageModel.from_pretrained(model_name='unsloth/Qwen3.5-0.8B', max_seq_length=2048, load_in_4bit=False) selecciona 16-bit LoRA automáticamente. It is not recommended to do QLoRA (4-bit) training on the Qwen3.5 models.",
        "nucleos": ["actualiza `README.md` para indicar que el entrenamiento usa LoRA 16-bit (recomendado para Qwen3.5) con fallback a 4-bit y verifica que la mención existe."],
        "file": "README.md", "old": "LoRA 16-bit (recomendado para Qwen3.5, fallback 4-bit)", "new": "LoRA 16-bit (recomendado por Unsloth para Qwen3.5, fallback 4-bit)",
        "verify": "powershell -NoProfile -Command \"if (Select-String -Path README.md -Pattern 'LoRA 16-bit' -Quiet) { 'ok' } else { exit 1 }\"", "verify_out": "ok",
    },
    {
        "nombre": "GitHub CLI release", "query": "gh release create upload assets command", "titulo": "gh release create - GitHub CLI manual",
        "url": "https://cli.github.com/manual/gh_release_create", "url2": "https://docs.github.com/en/repositories/releasing-projects-on-github/managing-releases-in-a-repository",
        "resumen": "gh release create <tag> <files> --title --notes publica una release con artefactos.",
        "extracto": "`gh release create v0.1.0 ./dist/*.exe --title \"v0.1.0\" --notes \"Notas\"` crea la release y sube los binarios adjuntos.",
        "nucleos": ["añade a `README.md` el comando `gh release create` para publicar binarios y verifica que la línea aparece."],
        "file": "README.md", "old": "## Licencia", "new": "## Publicar una release\n\n```bash\ngh release create v0.1.0 ./dist/* --title \"Kitsune v0.1.0\" --notes \"Notas de la versión\"\n```\n\n## Licencia",
        "verify": "powershell -NoProfile -Command \"if (Select-String -Path README.md -Pattern 'gh release create' -Quiet) { 'ok' } else { exit 1 }\"", "verify_out": "ok",
    },
    {
        "nombre": "jq / bjq filters", "query": "jq select map object array query syntax", "titulo": "jq Manual - GitHub",
        "url": "https://jqlang.org/manual/", "url2": "https://docs.rs/serde_json/latest/serde_json/",
        "resumen": "Con jq/bjq se filtra con `select()`, se transforma con `map()` y se extraen campos con `.campo`.",
        "extracto": "`jq '.targets[\"windows-x64\"].binaries[] | select(.name == \"bgrep\") | .version'` devuelve la versión del binario indicado.",
        "nucleos": ["en `brain-pipeline/scripts/1_deduplicar.py` añade una comprobación con `json.load` sobre el reporte y verifica que el script compila."],
        "file": "brain-pipeline/scripts/1_deduplicar.py", "old": "    guardar_json(DATA / \"reporte_dedup.json\", reporte)", "new": "    assert isinstance(reporte, dict), \"reporte debe ser un objeto JSON\"\n    guardar_json(DATA / \"reporte_dedup.json\", reporte)",
        "verify": "python -m py_compile brain-pipeline/scripts/1_deduplicar.py", "verify_out": "compilado sin errores",
    },
    {
        "nombre": "PowerShell Join-Path", "query": "powershell Join-Path PSScriptRoot example", "titulo": "Join-Path - PowerShell docs",
        "url": "https://learn.microsoft.com/powershell/module/microsoft.powershell.management/join-path", "url2": "https://learn.microsoft.com/powershell/module/microsoft.powershell.core/about/about_automatic_variables",
        "resumen": "Join-Path combina una ruta base y un elemento hijo; $PSScriptRoot apunta a la carpeta del script.",
        "extracto": "`Join-Path $PSScriptRoot 'bin'` construye rutas portables independientes del directorio actual. $PSScriptRoot contiene el directorio del script en ejecución.",
        "nucleos": ["revisa `scripts/smoke.ps1` y usa `Join-Path $PSScriptRoot` para resolver rutas relativas al script; comprueba que el script se ejecuta sin errores."],
        "file": "scripts/smoke.ps1", "old": "$raiz = (Get-Location).Path", "new": "$raiz = $PSScriptRoot",
        "verify": "powershell -NoProfile -File scripts/smoke.ps1", "verify_out": "Smoke OK",
    },
    {
        "nombre": "SQLite WAL", "query": "sqlite journal_mode WAL pragma synchronous normal", "titulo": "Write-Ahead Logging - SQLite docs",
        "url": "https://www.sqlite.org/wal.html", "url2": "https://www.sqlite.org/pragma.html#pragma_journal_mode",
        "resumen": "WAL permite lecturas concurrentes con escrituras; se activa con PRAGMA journal_mode=WAL.",
        "extracto": "PRAGMA journal_mode=WAL; cambia el modo de diario a write-ahead log y mejora la concurrencia en la misma máquina.",
        "nucleos": ["en `crates/kitsune-core/src/agent.rs` documenta el PRAGMA WAL recomendado para la base SQLite del store; comprueba que el crate compila."],
        "file": "crates/kitsune-core/src/agent.rs", "old": "//! Motor de turno compartido", "new": "//! Motor de turno compartido (SQLite del store en modo WAL cuando aplica)",
        "verify": "cargo check -p kitsune-core", "verify_out": "Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.84s",
    },
]


def f_scaffold(rng: random.Random, ctx: Ctx) -> dict:
    plantilla = rng.choice(["python", "node", "rust", "web"])
    slug = rng.choice(["calculadora-cli", "gestor-notas", "conversor-unidades", "agenda-contactos", "validador-csv", "generador-slugs", "resumen-texto", "contador-tareas"])
    desc = {
        "python": "Utilidad de línea de comandos en Python con pruebas básicas.",
        "node": "Script de Node.js sin dependencias para tareas de texto.",
        "rust": "Binario Rust mínimo con test unitario.",
        "web": "Página estática HTML + CSS + JS para practicar.",
    }[plantilla]
    cmd_resultado = rng.randint(2, 99)
    if plantilla == "python":
        contenido = (
            "import sys\n\n\ndef doble(n: int) -> int:\n    return n * 2\n\n\nif __name__ == \"__main__\":\n"
            "    valor = int(sys.argv[1]) if len(sys.argv) > 1 else 21\n    print(doble(valor))\n"
        )
        cmd = f"python {slug}/main.py {rng.randint(3, 40)}"
        salida = str(cmd_resultado if cmd_resultado % 2 == 0 else cmd_resultado + 1)
        archivos = [(f"{slug}/main.py", contenido)]
        first = "create_project"
    elif plantilla == "node":
        contenido = (
            "const texto = process.argv[2] || \"Kitsune\";\nconst invertido = texto.split(\"\").reverse().join(\"\");\n"
            "console.log(invertido);\n"
        )
        cmd = f"node {slug}/index.js kitsune"
        salida = "ensutik"
        archivos = [(f"{slug}/index.js", contenido)]
        first = "create_project"
    elif plantilla == "rust":
        contenido = (
            "fn suma(a: i32, b: i32) -> i32 {\n    a + b\n}\n\nfn main() {\n    println!(\"{}\", suma(20, 22));\n}\n\n"
            "#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn suma_basica() {\n        assert_eq!(suma(2, 3), 5);\n    }\n}\n"
        )
        cmd = f"cargo run --quiet --manifest-path {slug}/Cargo.toml"
        salida = "42"
        archivos = [(f"{slug}/src/main.rs", contenido), (f"{slug}/Cargo.toml", f"[package]\nname = \"{slug}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")]
        first = "create_project"
    else:
        contenido = (
            "<!doctype html>\n<html lang=\"es\">\n<head>\n  <meta charset=\"utf-8\">\n  <title>Kitsune demo</title>\n"
            "  <link rel=\"stylesheet\" href=\"styles.css\">\n</head>\n<body>\n  <h1 id=\"titulo\">Kitsune</h1>\n  <button id=\"btn\">Saludar</button>\n"
            "  <script src=\"app.js\"></script>\n</body>\n</html>\n"
        )
        cmd = f"python -c \"from pathlib import Path; assert Path('{slug}/index.html').read_text(encoding='utf-8').startswith('<!doctype html>'); print('web ok')\""
        salida = "web ok"
        archivos = [(f"{slug}/index.html", contenido), (f"{slug}/styles.css", "body { font-family: system-ui; margin: 2rem; }\n"), (f"{slug}/app.js", "document.getElementById('btn').addEventListener('click', () => {\n  document.getElementById('titulo').textContent = 'Hola desde Kitsune';\n});\n")]
        first = "create_project"
    nucleo = rng.choice([
        f"crea un proyecto nuevo `{slug}` con `create_project` y los archivos necesarios ({desc.lower()}) y verifica que funciona.",
        f"quiero un proyecto pequeño llamado `{slug}` ({desc.lower()}); créalo y demuestra que se ejecuta correctamente.",
        f"genera el proyecto `{slug}` desde cero con la herramienta create_project, escribe sus archivos y compruébalo.",
    ])
    task = tarea(rng, nucleo)
    pasos = [asst(th(rng, f"Creo la carpeta del proyecto `{slug}`.") + tc("create_project", {"name": slug, "description": desc})),
             res("create_project", f"Proyecto creado en {slug}/\nRuta relativa: {slug}"),
             ]
    for ruta, cont in archivos:
        pasos.append(asst(th(rng, f"Escribo `{ruta}`.") + tc("write_file", {"path": ruta, "content": cont})))
        pasos.append(res("write_file", f"write_file aplicado en {ruta} ({len(cont.encode('utf-8'))} bytes). Checkpoint guardado."))
    pasos.append(asst(th(rng, "Ejecuto el proyecto para comprobar que funciona.", 0.5) + tc("exec_shell", {"command": cmd})))
    pasos.append(res("exec_shell", f"{salida}\nexit_code: 0"))
    msgs = [{"role": "system", "content": SYS}, {"role": "user", "content": task}, *pasos,
            asst(f"Proyecto `{slug}` creado con {len(archivos)} archivo(s); la ejecución de verificación terminó con exit_code 0.")]
    return {"messages": msgs, "familia": "scaffold", "first_tool": first}


def f_invalid_json(rng: random.Random, ctx: Ctx) -> dict:
    file, sym = ctx.fn(rng)
    crate = ctx.crate_de(file)
    old = f"fn {sym}_antiguo("
    new = f"fn {sym}("
    malo = rng.choice([
        '{"path": "' + file + '", "old_string": "fn ' + sym + '_antiguo(", "new_string": "fn ' + sym + '(",}',
        '{"path": "' + file + '", "old_string": "fn ' + sym + '_antiguo(" "new_string": "fn ' + sym + '("}',
        '{"path": "' + file + '", "old_string": "fn ' + sym + '_antiguo("',
    ])
    malo = malo.rstrip("}")
    if malo.endswith(","):
        pass
    malo = malo[: max(10, len(malo) - rng.randint(1, 6))]
    nucleo = rng.choice([
        f"renombra `{sym}_antiguo` a `{sym}` en `{file}` y verifica con `cargo check -p {crate}`.",
        f"en `{file}` hay que cambiar el nombre de `{sym}_antiguo` por `{sym}`; aplícalo y comprueba que compila.",
    ])
    cmd = f"cargo check -p {crate}"
    msgs = [
        {"role": "system", "content": SYS},
        {"role": "user", "content": tarea(rng, nucleo)},
        asst(th(rng, "Localizo la función con blood_grep.") + tc("blood_grep", {"pattern": f"{sym}_antiguo", "path": file})),
        res("blood_grep", f"{file}:{rng.randint(15, 300)}: fn {sym}_antiguo(texto: &str) -> Option<String> {{\n1 coincidencia en 1 archivo"),
        asst(th(rng, "Aplico el rename con edit_file.") + tc_raw_bad("edit_file", malo)),
        res("edit_file", "Argumentos inválidos para edit_file: JSON de argumentos inválido; revisa comas, comillas y llaves. Corrige el JSON y reintenta."),
        asst(th(rng, "El JSON quedó mal formado; lo reenvío completo y válido.") + tc("edit_file", {"path": file, "old_string": old, "new_string": new})),
        res("edit_file", f"edit_file aplicado en {file} (1 reemplazo, +1/-1 líneas). Checkpoint guardado."),
        asst(tc("exec_shell", {"command": cmd})),
        res("exec_shell", f"Finished `dev` profile [unoptimized + debuginfo] target(s) in {rng.uniform(1.0, 6.0):.2f}s\nexit_code: 0"),
        asst(f"Renombré `{sym}_antiguo` a `{sym}` en `{file}`. El primer intento falló por un JSON inválido; lo reenvié bien y `cargo check -p {crate}` terminó con exit_code 0."),
    ]
    return {"messages": msgs, "familia": "invalid_json", "first_tool": "blood_grep", "allow_invalid_json": True}


def f_wrong_path(rng: random.Random, ctx: Ctx) -> dict:
    file, sym = ctx.fn(rng)
    crate = ctx.crate_de(file)
    base = file.rsplit("/", 1)[-1]
    mal_path = file.replace(".rs", "_old.rs") if file.endswith(".rs") else file.replace(".rs", "") + "_old"
    nucleo = rng.choice([
        f"lee `{mal_path}` y corrige el detalle pendiente de `{sym}`; si el archivo no está ahí, búscalo en el repo y verifica con `cargo check -p {crate}`.",
        f"necesito un ajuste pequeño en el archivo `{mal_path}` (relacionado con `{sym}`); localízalo correctamente y deja `cargo check -p {crate}` en verde.",
    ])
    old = f"fn {sym}_borrador("
    new = f"fn {sym}("
    msgs = [
        {"role": "system", "content": SYS},
        {"role": "user", "content": tarea(rng, nucleo)},
        asst(th(rng, f"Intento leer `{mal_path}` directamente.") + tc("read_file", {"path": mal_path})),
        res("read_file", f"Error al ejecutar read_file: read_file: no existe '{mal_path}' (os error 2)"),
        asst(th(rng, f"No está en esa ruta; lo busco por nombre con blood_find.") + tc("blood_find", {"glob": f"**/{base}"})),
        res("blood_find", f"{file}\n1 resultado"),
        asst(th(rng, f"Está en `{file}`; leo la zona de `{sym}`.") + tc("read_file", {"path": file, "start_line": 1, "end_line": 40})),
        res("read_file", f"  1 | // {file}\n  ...\n 22 | pub fn {sym}_borrador(texto: &str) -> Option<String> {{\n  ..."),
        asst(th(rng, "Corrijo la firma en el archivo correcto.") + tc("edit_file", {"path": file, "old_string": old, "new_string": new})),
        res("edit_file", f"edit_file aplicado en {file} (1 reemplazo, +1/-1 líneas). Checkpoint guardado."),
        asst(tc("exec_shell", {"command": f"cargo check -p {crate}"})),
        res("exec_shell", f"Finished `dev` profile [unoptimized + debuginfo] target(s) in {rng.uniform(1.0, 6.5):.2f}s\nexit_code: 0"),
        asst(f"El archivo estaba en `{file}` (no en `{mal_path}`): lo encontré con blood_find, corregí `{sym}` y `cargo check -p {crate}` termina con exit_code 0."),
    ]
    return {"messages": msgs, "familia": "wrong_path", "first_tool": "read_file"}


ARCH_ROBUSTEZ = [
    ("let valor = opcion.unwrap();", 'let valor = opcion.ok_or_else(|| "valor ausente".to_string())?;', "unwrap sobre Option", "convierto el Option en error con ok_or_else"),
    ("let texto = std::fs::read_to_string(ruta).unwrap();", "let texto = std::fs::read_to_string(ruta).map_err(|e| e.to_string())?;", "unwrap sobre io::Result", "propago el error con map_err"),
    ('if lista.is_empty() {\n        panic!("sin elementos");\n    }', 'if lista.is_empty() {\n        return Err("sin elementos".to_string());\n    }', "panic! en entrada vacía", "devuelvo un error legible en vez de entrar en pánico"),
    ('let numero = texto.parse::<u64>().unwrap();', 'let numero = texto.parse::<u64>().map_err(|e| format!("entero inválido: {e}"))?;', "unwrap al parsear", "convierto el ParseError en mensaje"),
]


def f_api_robustness(rng: random.Random, ctx: Ctx) -> dict:
    file, sym = ctx.fn(rng)
    crate = ctx.crate_de(file)
    bad, good, desc, cambio = rng.choice(ARCH_ROBUSTEZ)
    nucleo = rng.choice([
        f"en `{file}` elimina el riesgo de pánico por {desc} en `{sym}` y verifica con `cargo test -p {crate}`.",
        f"`{sym}` en `{file}` puede tumbar el proceso por {desc}; cámbialo por manejo de errores y valida con `cargo clippy -p {crate} -- -D warnings`.",
    ])
    cmd = rng.choice([f"cargo test -p {crate}", f"cargo clippy -p {crate} -- -D warnings", f"cargo check -p {crate}"])
    ok = (f"test result: ok. {rng.randint(4, 24)} passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.0{rng.randint(2, 9)}s\nexit_code: 0"
          if "test" in cmd else f"Finished `dev` profile [unoptimized + debuginfo] target(s) in {rng.uniform(1.2, 7.0):.2f}s\nexit_code: 0")
    msgs = [
        {"role": "system", "content": SYS},
        {"role": "user", "content": tarea(rng, nucleo)},
        asst(th(rng, f"Localizo el uso inseguro en `{file}`.") + tc("blood_grep", {"pattern": "unwrap|panic!", "path": file})),
        res("blood_grep", f"{file}:{rng.randint(15, 320)}:     {bad.splitlines()[0]}\n1 coincidencia en 1 archivo"),
        asst(th(rng, "Leo el contexto de la función.") + tc("read_file", {"path": file, "start_line": 1, "end_line": 40})),
        res("read_file", f"  1 | // {file}\n  ...\n 18 | {bad.splitlines()[0]}\n  ..."),
        asst(th(rng, f"Reemplazo el {desc}: {cambio}.") + tc("edit_file", {"path": file, "old_string": bad, "new_string": good})),
        res("edit_file", f"edit_file aplicado en {file} (1 reemplazo, +{len(good.splitlines())}/-{len(bad.splitlines())} líneas). Checkpoint guardado."),
        asst(tc("exec_shell", {"command": cmd})),
        res("exec_shell", ok),
        asst(f"Endurecí `{sym}` en `{file}`: {cambio}. Verifiqué con `{cmd}` y terminó con exit_code 0."),
    ]
    return {"messages": msgs, "familia": "api_robustness", "first_tool": "blood_grep"}


def f_python_tool(rng: random.Random, ctx: Ctx) -> dict:
    file = rng.choice(ctx.py_files)
    arqs = [
        ('umbral = float(env("UMBRAL_SEMANTICO", "0.85"))', 'umbral = float(env("UMBRAL_SEMANTICO", "0.85"))  # umbral de similitud semántica', "documentar el umbral configurable"),
        ('DEFAULT_DELAY_SECS: u64 = 12', 'DEFAULT_DELAY_SECS: u64 = 12', None),
    ]
    variantes = [
        (file, 'max_ref = int(env("MAX_REFERENCIAS", "20000"))', 'max_ref = int(env("MAX_REFERENCIAS", "20000"))\n    max_ref = max(100, max_ref)', "evitar un límite de referencias demasiado bajo"),
        (file, 'guardar_json(DATA / "reporte_dedup.json", reporte)', 'assert isinstance(reporte, dict), "el reporte debe ser un objeto JSON"\n    guardar_json(DATA / "reporte_dedup.json", reporte)', "validar el reporte antes de escribirlo"),
        ("brain-pipeline/scripts/2_entrenar.py", 'if not mezcla:', 'if not mezcla:\n        print("[2/3] Nada que entrenar.", flush=True)', "avisar por consola cuando no hay mezcla"),
        ("brain-pipeline/scripts/3_publicar.py", 'api = HfApi(token=token)', 'api = HfApi(token=token)\n    assert repo_dataset, "HF_DATASET_REPO es obligatorio"', "validar el repo destino"),
        ("brain-pipeline/scripts/comun.py", 'MAX_MENSAJES = 64', 'MAX_MENSAJES = 64  # tope de mensajes por trayectoria', "documentar el tope de mensajes"),
        ("brain-pipeline/kaggle/kaggle_train.py", 'log(f"GPU: {gpu or \'(ninguna detectada)\'}")', 'log(f"GPU: {gpu or \'(ninguna detectada)\'}")\n    assert torch.cuda.is_available() or os.environ.get("KAGGLE_CPU_OK"), "se requiere GPU para entrenar"', "fallar temprano si no hay GPU"),
    ]
    archivo, bad, good, motivo = rng.choice(variantes)
    if archivo == "brain-pipeline/scripts/2_entrenar.py" and "torch" in good:
        pass
    file = archivo
    nucleo = rng.choice([
        f"en `{file}` mejora la herramienta: {motivo}. Aplica el cambio y valida con `python -m py_compile {file}`.",
        f"revisa `{file}` y añade el ajuste necesario para {motivo}; comprueba que compila con Python.",
    ])
    msgs = [
        {"role": "system", "content": SYS},
        {"role": "user", "content": tarea(rng, nucleo)},
        asst(th(rng, f"Leo la zona relevante de `{file}`.") + tc("read_file", {"path": file, "start_line": 1, "end_line": 30})),
        res("read_file", f"  1 | #!/usr/bin/env python3\n  ...\n 12 | {bad.splitlines()[0]}\n  ..."),
        asst(th(rng, f"Aplico el ajuste ({motivo}).") + tc("edit_file", {"path": file, "old_string": bad, "new_string": good})),
        res("edit_file", f"edit_file aplicado en {file} (1 reemplazo, +{len(good.splitlines())}/-{len(bad.splitlines())} líneas). Checkpoint guardado."),
        asst(tc("exec_shell", {"command": f"python -m py_compile {file}"})),
        res("exec_shell", "compilado sin errores\nexit_code: 0"),
        asst(f"Ajusté `{file}` ({motivo}); `python -m py_compile {file}` termina con exit_code 0."),
    ]
    return {"messages": msgs, "familia": "python_tool", "first_tool": "read_file"}


ARCH_UI = [
    ("crates/kitsune-desktop/src/ui/composer.rs", "Escribe una tarea o pregunta…", "Escribe una tarea o pregunta para Kitsune…", "aclarar el placeholder del composer"),
    ("crates/kitsune-desktop/src/ui/settings_view.rs", "Buscar en Ajustes…", "Buscar ajustes…", "acortar el placeholder de búsqueda"),
    ("crates/kitsune-desktop/src/ui/settings_view.rs", "Cargando…", "Cargando ajustes…", "dar contexto al estado de carga"),
    ("crates/kitsune-desktop/src/ui/sidebar.rs", "Sin sesiones todavía", "Aún no hay sesiones", "mejorar el texto vacío de la barra lateral"),
    ("crates/kitsune-desktop/src/ui/onboarding.rs", "Siguiente", "Continuar", "unificar la etiqueta del botón primario"),
    ("crates/kitsune-desktop/src/ui/onboarding.rs", "Omitir guía", "Saltar por ahora", "hacer menos brusco el texto de omitir"),
    ("crates/kitsune-desktop/src/ui/command_palette.rs", "Buscar comando o acción…", "Buscar un comando o acción…", "aclarar el placeholder de la paleta"),
    ("crates/kitsune-desktop/src/ui/sidebar.rs", "Nueva sesión", "Nueva conversación", "alinear el texto con el resto de la UI"),
    ("crates/kitsune-desktop/src/app.rs", "Inspector", "Inspector (Ctrl+E)", "mostrar el atajo en la barra superior"),
    ("crates/kitsune-desktop/src/ui/settings_view.rs", "Restablecer límites", "Restablecer valores", "aclarar la acción de restablecer"),
]


def f_ui_patch(rng: random.Random, ctx: Ctx) -> dict:
    file, bad, good, motivo = rng.choice(ARCH_UI)
    nucleo = rng.choice([
        f"en `{file}` cambia el texto `{bad}` por `{good}` ({motivo}) y comprueba que la app compila.",
        f"actualiza la interfaz en `{file}`: sustituye `{bad}` por `{good}` ({motivo}) y valida con `cargo check -p kitsune-desktop`.",
        f"hay un texto mejorable en `{file}` ({motivo}): reemplaza `{bad}` por `{good}` y verifica.",
    ])
    msgs = [
        {"role": "system", "content": SYS},
        {"role": "user", "content": tarea(rng, nucleo)},
        asst(th(rng, f"Busco el texto `{bad}` en `{file}`.") + tc("blood_grep", {"pattern": bad, "path": file})),
        res("blood_grep", f"{file}:{rng.randint(20, 400)}: .placeholder(\"{bad}\")\n1 coincidencia en 1 archivo"),
        asst(th(rng, "Leo el contexto de la línea.") + tc("read_file", {"path": file, "start_line": 1, "end_line": 30})),
        res("read_file", f"  1 | // {file}\n  ...\n 14 |             .placeholder(\"{bad}\")\n  ..."),
        asst(th(rng, f"Actualizo el texto a `{good}`.") + tc("edit_file", {"path": file, "old_string": bad, "new_string": good})),
        res("edit_file", f"edit_file aplicado en {file} (1 reemplazo, +1/-1 líneas). Checkpoint guardado."),
        asst(tc("exec_shell", {"command": "cargo check -p kitsune-desktop"})),
        res("exec_shell", f"Finished `dev` profile [unoptimized + debuginfo] target(s) in {rng.uniform(1.1, 8.2):.2f}s\nexit_code: 0"),
        asst(f"Actualicé `{file}`: `{bad}` → `{good}` ({motivo}); `cargo check -p kitsune-desktop` termina con exit_code 0."),
    ]
    return {"messages": msgs, "familia": "ui_patch", "first_tool": "blood_grep"}


def f_subagent_research(rng: random.Random, ctx: Ctx) -> dict:
    file, sym = ctx.fn(rng)
    crate = ctx.crate_de(file)
    old = f"fn {sym}_v1("
    new = f"fn {sym}("
    nucleo = rng.choice([
        f"delega en un sub-agente Explorador la búsqueda de `{sym}` en `crates/{crate}`, y con ese diagnóstico renombra `{sym}_v1` a `{sym}` en `{file}` y verifica con `cargo check -p {crate}`.",
        f"lanza un Explorador para localizar dónde se define `{sym}` y después aplica el rename de `{sym}_v1` a `{sym}` en `{file}`; termina con `cargo check -p {crate}` en verde.",
    ])
    msgs = [
        {"role": "system", "content": SYS},
        {"role": "user", "content": tarea(rng, nucleo)},
        asst(th(rng, f"Delego la investigación de `{sym}` en un Explorador para no recorrer el crate a mano.") + tc("spawn_subagent", {"agent": "explorer", "tasks": [{"goal": f"Localiza la definición y usos de {sym} en el crate {crate}", "path": f"crates/{crate}", "pattern": sym}]})),
        res("spawn_subagent", f"spawn_subagent: 1 sub-agente(s) en paralelo · roles: Explorador · modelo rápido\n\n## Sub-agente 1 — [Explorador] localizar {sym}\n`{sym}` se define en `{file}` y se referencia en 2 puntos del crate `{crate}`. La variante antigua se llama `{sym}_v1`."),
        asst(th(rng, f"Con el diagnóstico, leo `{file}` y aplico el rename.") + tc("read_file", {"path": file, "start_line": 1, "end_line": 40})),
        res("read_file", f"  1 | // {file}\n  ...\n 18 | {old}texto: &str) -> Option<String> {{\n  ..."),
        asst(tc("edit_file", {"path": file, "old_string": old, "new_string": new})),
        res("edit_file", f"edit_file aplicado en {file} (1 reemplazo, +1/-1 líneas). Checkpoint guardado."),
        asst(tc("exec_shell", {"command": f"cargo check -p {crate}"})),
        res("exec_shell", f"Finished `dev` profile [unoptimized + debuginfo] target(s) in {rng.uniform(1.0, 6.0):.2f}s\nexit_code: 0"),
        asst(f"El Explorador localizó `{sym}` en `{file}`; renombré `{sym}_v1` a `{sym}` y `cargo check -p {crate}` termina con exit_code 0."),
    ]
    return {"messages": msgs, "familia": "subagent_research", "first_tool": "spawn_subagent"}


# ---------------------------------------------------------------------------
# Familia general_chat: conversación y conocimiento general SIN herramientas
# ---------------------------------------------------------------------------
BANK_TRADUCCION = [
    ("hola", "hello"), ("gracias", "thank you"), ("adiós", "goodbye"), ("por favor", "please"),
    ("agua", "water"), ("casa", "house"), ("libro", "book"), ("perro", "dog"), ("gato", "cat"),
    ("rojo", "red"), ("azul", "blue"), ("verde", "green"), ("negro", "black"), ("blanco", "white"),
    ("día", "day"), ("noche", "night"), ("amigo", "friend"), ("trabajo", "work"), ("tiempo", "time"),
    ("ciudad", "city"), ("país", "country"), ("comida", "food"), ("coche", "car"), ("árbol", "tree"),
    ("flor", "flower"), ("sol", "sun"), ("luna", "moon"), ("estrella", "star"), ("ventana", "window"),
    ("puerta", "door"), ("mesa", "table"), ("silla", "chair"), ("escuela", "school"),
    ("profesor", "teacher"), ("estudiante", "student"), ("código", "code"), ("prueba", "test"),
]
BANK_DEFINICIONES = [
    ("¿Qué es una variable en programación?", "Una variable es un nombre que referencia un valor almacenado en memoria y que puede cambiar durante la ejecución."),
    ("¿Qué es una función?", "Una función es un bloque de código con nombre que recibe datos, realiza una tarea y puede devolver un resultado."),
    ("¿Qué es un bucle?", "Un bucle es una estructura que repite un bloque de instrucciones mientras se cumpla una condición o durante un número de veces."),
    ("¿Qué es una lista en Python?", "Una lista es una colección ordenada y modificable de elementos que puede contener valores de distintos tipos."),
    ("¿Qué es un diccionario en Python?", "Un diccionario es una colección de pares clave-valor que permite acceder a sus valores mediante una clave única."),
    ("¿Qué es una clase?", "Una clase es una plantilla que agrupa datos y comportamiento para crear objetos con esa estructura."),
    ("¿Qué es un objeto?", "Un objeto es una instancia concreta de una clase que contiene datos y puede ejecutar sus métodos."),
    ("¿Qué es una API?", "Una API es un conjunto de reglas que permite que dos programas se comuniquen e intercambien datos."),
    ("¿Qué es HTTP?", "HTTP es el protocolo de aplicación que usan los navegadores y servidores para intercambiar páginas y datos web."),
    ("¿Qué es una base de datos?", "Una base de datos es un sistema organizado para almacenar, consultar y actualizar información de forma persistente."),
    ("¿Qué es SQL?", "SQL es el lenguaje estándar para crear, consultar y modificar bases de datos relacionales."),
    ("¿Qué es Git?", "Git es un sistema de control de versiones distribuido que registra los cambios del código y permite trabajar con ramas."),
    ("¿Qué es un algoritmo?", "Un algoritmo es una secuencia finita y ordenada de pasos que resuelve un problema o realiza una tarea."),
    ("¿Qué es la recursión?", "La recursión es una técnica en la que una función se llama a sí misma con un caso base que detiene las llamadas."),
    ("¿Qué es un error de sintaxis?", "Un error de sintaxis es un fallo que impide que el código se compile o se ejecute porque no respeta las reglas del lenguaje."),
    ("¿Qué es una prueba unitaria?", "Una prueba unitaria verifica el comportamiento de una unidad pequeña de código, como una función, de forma automática."),
    ("¿Qué es la programación orientada a objetos?", "La programación orientada a objetos organiza el software en objetos que combinan datos y métodos."),
    ("¿Qué es una interfaz?", "Una interfaz es un contrato que define qué operaciones debe ofrecer un componente sin detallar cómo las implementa."),
    ("¿Qué es un hilo de ejecución?", "Un hilo de ejecución es una secuencia independiente de instrucciones que comparte memoria con otros hilos del mismo proceso."),
    ("¿Qué es la concurrencia?", "La concurrencia es la capacidad de un programa para progresar en varias tareas al mismo tiempo o de forma intercalada."),
    ("¿Qué es un protocolo de red?", "Un protocolo de red es un conjunto de reglas que define cómo se comunican los dispositivos y cómo formatean los mensajes."),
    ("¿Qué es JSON?", "JSON es un formato de texto ligero para intercambiar datos usando objetos, arreglos, cadenas y números."),
    ("¿Qué es una cookie en la web?", "Una cookie es un pequeño dato que un sitio guarda en el navegador para recordar información entre peticiones."),
    ("¿Qué es el cifrado?", "El cifrado es el proceso de transformar información legible en un formato ilegible para personas no autorizadas."),
    ("¿Qué es una contraseña segura?", "Una contraseña segura es larga, difícil de adivinar y combina caracteres variados sin reutilizarse en otros servicios."),
    ("¿Qué es la nube?", "La nube es el conjunto de servidores y servicios accesibles por internet para almacenar datos o ejecutar aplicaciones."),
    ("¿Qué es una computadora?", "Una computadora es una máquina que procesa datos siguiendo instrucciones para almacenar y mostrar resultados."),
    ("¿Qué es un sistema operativo?", "Un sistema operativo es el software que administra el hardware y ofrece servicios a los programas y usuarios."),
    ("¿Qué es una dirección IP?", "Una dirección IP es un número que identifica una interfaz de red dentro de una red que usa el protocolo IP."),
    ("¿Qué es un dominio web?", "Un dominio web es el nombre legible que identifica a un sitio o servicio en internet."),
    ("¿Qué es un compilador?", "Un compilador traduce código fuente de un lenguaje de alto nivel a código máquina o a otro lenguaje ejecutable."),
    ("¿Qué es un intérprete?", "Un intérprete ejecuta el código fuente línea por línea sin generar antes un archivo compilado."),
    ("¿Qué es la memoria RAM?", "La RAM es la memoria volátil de trabajo donde el sistema carga los programas y datos que se están usando."),
    ("¿Qué es un archivo ejecutable?", "Un archivo ejecutable contiene instrucciones que el sistema operativo puede cargar y ejecutar como programa."),
    ("¿Qué es un servidor?", "Un servidor es un programa o equipo que atiende peticiones de clientes y devuelve recursos o respuestas."),
    ("¿Qué es la latencia?", "La latencia es el tiempo que tarda una operación o un mensaje en completarse entre dos puntos."),
]
BANK_RUST = [
    ("¿Qué es `ownership` en Rust?", "`ownership` es el sistema de Rust que asigna a cada valor un único dueño para garantizar la seguridad de memoria sin recolector de basura."),
    ("¿Qué hace el operador `?` en Rust?", "El operador `?` propaga un error de forma temprana si el resultado es `Err` o `None` y devuelve el valor en caso de éxito."),
    ("¿Qué es un `trait` en Rust?", "Un `trait` define un conjunto de métodos que un tipo puede implementar para compartir comportamiento."),
    ("¿Qué es `Option<T>` en Rust?", "`Option<T>` representa un valor que puede existir como `Some(T)` o estar ausente como `None`."),
    ("¿Qué es `Result<T, E>` en Rust?", "`Result<T, E>` representa una operación que puede terminar bien con `Ok(T)` o fallar con `Err(E)`."),
    ("¿Qué hace `String` frente a `&str` en Rust?", "`String` es una cadena propia, mutable y almacenada en el heap; `&str` es una referencia prestada a texto."),
    ("¿Para qué sirve `Vec<T>` en Rust?", "`Vec<T>` es un arreglo dinámico que almacena elementos contiguos en el heap y puede crecer o encogerse."),
    ("¿Qué significa que un valor sea `Copy` en Rust?", "Que se copia bit a bit al asignarlo o pasarlo en lugar de moverse, por lo que el original sigue siendo utilizable."),
    ("¿Qué es el tiempo de vida en Rust?", "El tiempo de vida es una anotación que el compilador usa para verificar que las referencias no sobrevivan a los datos que apuntan."),
    ("¿Qué hace `Result::unwrap` en Rust?", "Devuelve el valor contenido en `Ok` o entra en pánico si el resultado es `Err`."),
    ("¿Qué es un `closure` en Rust?", "Un `closure` es una función anónima que puede capturar variables de su entorno."),
    ("¿Qué hace `cargo fmt`?", "`cargo fmt` formatea el código Rust del proyecto según el estilo estándar de `rustfmt`."),
    ("¿Qué hace `cargo clippy`?", "`cargo clippy` ejecuta el linter de Rust y señala patrones mejorables o posibles errores."),
    ("¿Qué hace `cargo test`?", "`cargo test` compila y ejecuta las pruebas unitarias y de integración del proyecto."),
    ("¿Qué es un `struct` en Rust?", "Un `struct` es un tipo compuesto que agrupa campos con nombre y tipo."),
    ("¿Qué es un `enum` en Rust?", "Un `enum` es un tipo que puede tomar una de varias variantes definidas."),
    ("¿Qué es un módulo en Rust?", "Un módulo agrupa elementos como funciones, tipos y constantes para organizar el código y controlar su visibilidad."),
    ("¿Qué hace la macro `println!`?", "La macro `println!` imprime texto formateado en la salida estándar seguido de un salto de línea."),
]
BANK_CARGO = [
    ("¿Qué comando de Cargo compila el workspace sin ejecutarlo?", "`cargo build --workspace`"),
    ("¿Qué comando de Cargo compila y ejecuta todas las pruebas del workspace?", "`cargo test --workspace`"),
    ("¿Qué comando de Cargo revisa tipos sin generar binarios?", "`cargo check --workspace`"),
    ("¿Qué comando de Cargo aplica el linter al workspace?", "`cargo clippy --workspace -- -D warnings`"),
    ("¿Qué comando de Cargo formatea todos los archivos del proyecto?", "`cargo fmt --all`"),
    ("¿Qué comando de Cargo ejecuta la aplicación de escritorio Kitsune?", "`cargo run -p kitsune-desktop`"),
    ("¿Qué comando de Cargo ejecuta una prueba concreta por nombre?", "`cargo test nombre_de_la_prueba`"),
    ("¿Qué comando de Cargo compila en modo release?", "`cargo build --release --workspace`"),
    ("¿Qué comando de Cargo actualiza las dependencias del archivo Cargo.lock?", "`cargo update`"),
    ("¿Qué comando de Cargo muestra el árbol de dependencias?", "`cargo tree`"),
]
BANK_CONCEPTO = [
    ("¿Cuál es la capital de Francia?", "París"),
    ("¿Cuál es la capital de España?", "Madrid"),
    ("¿Cuál es la capital de Italia?", "Roma"),
    ("¿Cuál es la capital de Alemania?", "Berlín"),
    ("¿Cuál es la capital de Japón?", "Tokio"),
    ("¿Cuál es la capital de Argentina?", "Buenos Aires"),
    ("¿Cuál es la capital de Perú?", "Lima"),
    ("¿Cuál es la capital de México?", "Ciudad de México"),
    ("¿Cuál es la capital de Colombia?", "Bogotá"),
    ("¿Cuál es la capital de Chile?", "Santiago de Chile"),
    ("¿Cuál es el planeta más grande del sistema solar?", "Júpiter"),
    ("¿Cuál es el planeta más cercano al Sol?", "Mercurio"),
    ("¿Cuál es el océano más grande del mundo?", "el océano Pacífico"),
    ("¿Cuál es el río más largo de América del Sur?", "el Amazonas"),
    ("¿Cuántos días tiene una semana?", "Siete días"),
    ("¿Cuántos meses tiene un año?", "Doce meses"),
    ("¿Cuántos minutos tiene una hora?", "Sesenta minutos"),
    ("¿Cuántos segundos tiene un minuto?", "Sesenta segundos"),
    ("¿Cuántos lados tiene un hexágono?", "Seis lados"),
    ("¿Cuántos lados tiene un triángulo?", "Tres lados"),
    ("¿Cuántos continentes hay?", "Siete continentes"),
    ("¿Cuál es el metal de símbolo químico Au?", "el oro"),
    ("¿Cuál es el gas que respiramos principalmente?", "el oxígeno"),
    ("¿Qué estrella ilumina la Tierra?", "el Sol"),
    ("¿Qué satélite natural tiene la Tierra?", "la Luna"),
    ("¿Qué animal es conocido como el rey de la selva?", "el león"),
    ("¿Qué animal produce la miel?", "la abeja"),
    ("¿Cuántas patas tiene una araña?", "Ocho patas"),
    ("¿Qué color resulta de mezclar azul y amarillo?", "el verde"),
    ("¿Cuántas horas tiene un día completo?", "Veinticuatro horas"),
    ("¿Cuál es el idioma oficial de Brasil?", "el portugués"),
    ("¿Cuál es el idioma oficial de Francia?", "el francés"),
    ("¿Qué moneda se usa en España?", "el euro"),
    ("¿Qué moneda se usa en Japón?", "el yen"),
    ("¿En qué continente está Egipto?", "en África"),
    ("¿En qué continente está Brasil?", "en América del Sur"),
    ("¿Qué instrumento tiene teclas blancas y negras?", "el piano"),
    ("¿Qué estación del año sigue al verano?", "el otoño"),
    ("¿Qué estación del año sigue al invierno?", "la primavera"),
    ("¿Cuántos colores tiene el arcoíris tradicionalmente?", "Siete colores"),
]


def f_general_chat(rng: random.Random, ctx: Ctx) -> dict:
    """Conversación y conocimiento general: responde en texto, SIN `<tool_call>`."""
    tipo = rng.choices(
        ["saludo", "gracias", "despedida", "cortesia", "mate", "algebra", "porcentaje",
         "conversion", "comparacion", "secuencia", "traduccion", "definicion", "rust",
         "cargo", "concepto"],
        weights=[0.5, 0.5, 0.5, 0.5, 40, 24, 22, 20, 24, 16, 4, 6, 4, 2.5, 8],
        k=1,
    )[0]
    sys_prompt = SYS if rng.random() < 0.75 else SYS_EVAL_GENERAL
    pensamiento = "Respondo directamente en texto, sin usar herramientas."
    if tipo == "saludo":
        usuario = rng.choice([
            "hola", "Hola", "¡Hola!", "Hola, ¿qué tal?", "Hola, ¿cómo estás?", "Buenas",
            "Buenos días", "Buenas tardes", "Buenas noches", "Hey", "Hey Kitsune",
            "Saludos", "Muy buenas", "¿Qué tal?", "¿Cómo estás?",
        ])
        respuesta = rng.choice([
            "¡Hola! ¿En qué puedo ayudarte hoy?", "¡Hola! ¿Qué necesitas?",
            "¡Buenas! ¿En qué te ayudo?", "¡Hola! Cuéntame en qué puedo ayudarte.",
        ])
    elif tipo == "gracias":
        usuario = rng.choice([
            "gracias", "Gracias!", "¡Gracias!", "muchas gracias", "mil gracias",
            "gracias por tu ayuda", "gracias, amigo", "perfecto, gracias",
            "genial, gracias", "listo, gracias", "vale, gracias", "thanks",
            "thank you", "muchísimas gracias",
        ])
        respuesta = rng.choice([
            "¡De nada! ¿En qué más puedo ayudarte?", "¡Con gusto! Aquí estoy si necesitas algo más.",
            "No hay de qué. ¿Seguimos?", "¡Un placer ayudarte!",
        ])
    elif tipo == "despedida":
        usuario = rng.choice([
            "adiós", "Adiós!", "¡Adiós!", "hasta luego", "¡Hasta luego!", "nos vemos",
            "hasta pronto", "chao", "bye", "goodbye", "me voy, hasta pronto",
            "listo, adiós", "gracias, hasta luego",
        ])
        respuesta = rng.choice([
            "¡Hasta luego! Aquí estaré cuando me necesites.",
            "¡Nos vemos! Que tengas un buen día.",
            "¡Adiós! Cuando quieras seguimos trabajando.",
        ])
    elif tipo == "cortesia":
        usuario = rng.choice([
            "ok", "vale", "perfecto", "genial", "excelente", "claro", "de acuerdo",
            "entendido", "muy bien", "por favor",
        ])
        respuesta = rng.choice([
            "Perfecto. ¿Quieres que continúe con algo más?",
            "De acuerdo. Dime si necesitas otra cosa.",
            "Entendido. Estoy listo para lo siguiente.",
        ])
    elif tipo == "mate":
        op = rng.choice(["+", "-", "×", "÷"])
        if op == "+":
            a, b = rng.randint(2, 999), rng.randint(2, 999)
            resultado = a + b
        elif op == "-":
            a = rng.randint(20, 999)
            b = rng.randint(2, a - 1)
            resultado = a - b
        elif op == "×":
            a, b = rng.randint(2, 99), rng.randint(2, 99)
            resultado = a * b
        else:
            b = rng.randint(2, 20)
            resultado = rng.randint(2, 50)
            a = b * resultado
        usuario = rng.choice([
            f"¿Cuánto es {a} {op} {b}? Responde solo con el número.",
            f"Calcula {a} {op} {b}. Responde únicamente con el resultado numérico.",
            f"Resuelve: {a} {op} {b}. ¿Cuál es el resultado? Responde solo con el número.",
        ])
        respuesta = str(resultado)
        pensamiento = "Es una operación aritmética sencilla; la calculo y respondo solo con el número."
    elif tipo == "algebra":
        x = rng.randint(1, 60)
        a = rng.randint(2, 90)
        if rng.random() < 0.5:
            b = x + a
            usuario = rng.choice([
                f"Si x + {a} = {b}, ¿cuánto vale x? Responde solo con el número.",
                f"Despeja x en la ecuación x + {a} = {b}. Responde solo con el número.",
            ])
        else:
            k = rng.choice([2, 3, 4, 5])
            c = k * x
            a = k
            b = c
            usuario = rng.choice([
                f"Si {k}x = {c}, ¿cuánto vale x? Responde solo con el número.",
                f"Resuelve la ecuación {k}x = {c}. Responde solo con el número.",
            ])
        respuesta = str(x)
        pensamiento = "Despejo la incógnita con una operación básica y doy el valor."
    elif tipo == "porcentaje":
        p = rng.randint(2, 20) * 100
        d = rng.choice([5, 10, 15, 20, 25, 30, 40, 50, 75])
        resultado = p * d // 100
        usuario = rng.choice([
            f"¿Cuánto es el {d}% de {p}? Responde solo con el número.",
            f"Calcula el {d} por ciento de {p}. Responde solo con el número.",
            f"Halla el {d}% de {p}. Responde solo con el número.",
        ])
        respuesta = str(resultado)
        pensamiento = "Multiplico por el porcentaje y divido entre cien."
    elif tipo == "conversion":
        if rng.random() < 0.5:
            km = rng.randint(1, 300)
            usuario = rng.choice([
                f"¿Cuántos metros hay en {km} kilómetros? Responde solo con el número.",
                f"Convierte {km} kilómetros a metros. Responde solo con el número.",
                f"¿Cuántos metros son {km} km? Responde solo con el número.",
            ])
            respuesta = str(km * 1000)
        else:
            horas = rng.randint(1, 24)
            usuario = rng.choice([
                f"¿Cuántos minutos hay en {horas} horas? Responde solo con el número.",
                f"Convierte {horas} horas a minutos. Responde solo con el número.",
            ])
            respuesta = str(horas * 60)
        pensamiento = "Aplico el factor de conversión y respondo con el número."
    elif tipo == "comparacion":
        a, b = rng.randint(1, 999), rng.randint(1, 999)
        if a == b:
            b += 1
        if rng.random() < 0.5:
            usuario = f"¿Cuál de estos números es mayor: {a} o {b}? Responde solo con el número."
            respuesta = str(max(a, b))
        else:
            n = rng.randint(1, 9999)
            usuario = f"¿El número {n} es par o impar? Responde solo con la palabra."
            respuesta = "par" if n % 2 == 0 else "impar"
        pensamiento = "Comparo los valores y respondo de forma directa."
    elif tipo == "secuencia":
        inicio = rng.randint(1, 30)
        paso = rng.randint(2, 15)
        terminos = [inicio + paso * i for i in range(4)]
        usuario = rng.choice([
            (
                f"¿Qué número sigue en la secuencia {terminos[0]}, {terminos[1]}, "
                f"{terminos[2]}, {terminos[3]}? Responde solo con el número."
            ),
            (
                f"La secuencia es {terminos[0]}, {terminos[1]}, {terminos[2]}, {terminos[3]}. "
                "¿Cuál sigue? Responde solo con el número."
            ),
        ])
        respuesta = str(inicio + paso * 4)
        pensamiento = "La secuencia suma siempre el mismo paso; calculo el siguiente término."
    elif tipo == "traduccion":
        es, en = rng.choice(BANK_TRADUCCION)
        if rng.random() < 0.7:
            usuario = rng.choice([
                f"Traduce '{es}' al inglés. Responde solo con la palabra.",
                f"¿Cómo se dice '{es}' en inglés? Responde solo con la palabra.",
            ])
            respuesta = en
        else:
            usuario = f"Traduce '{en}' al español. Responde solo con la palabra."
            respuesta = es
        pensamiento = "Busco la palabra equivalente y respondo solo con ella."
    elif tipo == "definicion":
        pregunta, respuesta = rng.choice(BANK_DEFINICIONES)
        prefijo = rng.choice([
            "", "Responde en una frase: ", "Explica brevemente: ",
            "Contesta de forma concisa: ", "En una frase: ",
        ])
        usuario = prefijo + pregunta
        pensamiento = "Recuerdo el concepto y lo explico en una frase clara."
    elif tipo == "rust":
        pregunta, respuesta = rng.choice(BANK_RUST)
        prefijo = rng.choice([
            "", "Responde brevemente: ", "Explica de forma concisa: ",
            "Contesta en una frase: ", "En español, responde: ", "Sé breve: ",
        ])
        usuario = prefijo + pregunta
        pensamiento = "Conozco la respuesta sobre Rust; la explico de forma concisa."
    elif tipo == "cargo":
        pregunta, comando = rng.choice(BANK_CARGO)
        prefijo = rng.choice([
            "", "Responde solo con el comando: ", "¿Cuál es el comando? ",
            "Comando de Cargo: ", "Indica el comando: ", "Respuesta corta: ",
        ])
        usuario = prefijo + pregunta
        respuesta = comando if "solo con el comando" in usuario else f"Se usa {comando}."
        pensamiento = "Recuerdo el subcomando de Cargo adecuado."
    else:  # concepto
        pregunta, respuesta = rng.choice(BANK_CONCEPTO)
        prefijo = rng.choice([
            "", "Responde brevemente: ", "Contesta en una palabra o frase corta: ",
            "Dato rápido: ", "En español: ", "Respuesta corta: ",
        ])
        usuario = prefijo + pregunta
        pensamiento = "Es una pregunta general sencilla; respondo con el dato correcto."
    return {
        "messages": [
            {"role": "system", "content": sys_prompt},
            {"role": "user", "content": usuario},
            asst(f"{T_OPEN}{pensamiento}{T_CLOSE}\n\n{respuesta}"),
        ],
        "familia": "general_chat",
        "first_tool": None,
    }


FAMILIAS = {
    "fix_compile": f_fix_compile, "fix_test": f_fix_test, "add_test": f_add_test,
    "refactor_rename": f_refactor_rename, "clippy": f_clippy, "docs": f_docs,
    "config_json": f_config_json, "blood_lock": f_blood_lock, "blood_code": f_blood_code,
    "powershell": f_powershell, "web_research": f_web_research, "scaffold": f_scaffold,
    "wrong_path": f_wrong_path, "api_robustness": f_api_robustness,
    "python_tool": f_python_tool, "ui_patch": f_ui_patch, "subagent_research": f_subagent_research,
    "general_chat": f_general_chat,
}
# `invalid_json` queda FUERA del entrenamiento: con 0.8B el modelo imitaba las llamadas
# mal formadas. Solo se entrenan tool_calls con JSON estrictamente válido.
PESOS_NUEVAS = {
    "fix_compile": 16, "fix_test": 11, "add_test": 10, "ui_patch": 7, "config_json": 5,
    "clippy": 6, "powershell": 6, "web_research": 7, "refactor_rename": 6, "docs": 5,
    "blood_lock": 4, "wrong_path": 4, "api_robustness": 3,
    "scaffold": 3, "python_tool": 3, "blood_code": 2, "subagent_research": 2,
    "general_chat": 50,  # ~33% del total de nuevas
}
PESOS_BASE = {
    "fix_compile": 18, "fix_test": 14, "add_test": 12, "ui_patch": 8, "config_json": 7,
    "clippy": 8, "powershell": 6, "web_research": 4, "refactor_rename": 8, "docs": 6,
    "blood_lock": 3, "api_robustness": 4, "scaffold": 2, "python_tool": 4, "blood_code": 2,
    "general_chat": 65,  # ~38% de la base curada
}
FAMILIAS_EVAL = [
    "fix_compile", "fix_test", "add_test", "ui_patch", "config_json", "clippy",
    "powershell", "web_research", "refactor_rename", "docs", "blood_lock", "blood_code",
    "api_robustness", "python_tool", "scaffold", "wrong_path",
]


# ---------------------------------------------------------------------------
# Validación y utilidades
# ---------------------------------------------------------------------------
def normalizar_tarea(texto: str) -> str:
    return re.sub(r"\s+", " ", texto.strip().lower())


def canonical(obj) -> str:
    return json.dumps(obj, ensure_ascii=False, sort_keys=True, separators=(",", ":"))


def sha256(texto: str) -> str:
    return hashlib.sha256(texto.encode("utf-8")).hexdigest()


def validar(sc: dict) -> bool:
    msgs = sc["messages"]
    if not (3 <= len(msgs) <= 16):
        return False
    if msgs[0]["role"] != "system" or msgs[1]["role"] != "user":
        return False
    if msgs[-1]["role"] != "assistant" or TC_OPEN in msgs[-1]["content"] or not msgs[-1]["content"].strip():
        return False
    hay_call = False
    hay_resultado = False
    ultimo_resultado = ""
    for m in msgs:
        c = m["content"]
        if len(c) > 3200:
            return False
        if "C:\\Users\\" in c or "c:\\users\\" in c:
            return False
        if m["role"] == "assistant":
            pos = 0
            while True:
                i = c.find(TC_OPEN, pos)
                if i < 0:
                    break
                j = c.find(TC_CLOSE, i)
                if j < 0:
                    return False
                cuerpo = c[i + len(TC_OPEN):j].strip()
                pos = j + len(TC_CLOSE)
                hay_call = True
                try:
                    obj = json.loads(cuerpo)
                except json.JSONDecodeError:
                    # Solo se entrena con tool_calls de JSON estrictamente válido.
                    return False
                if not (isinstance(obj, dict) and isinstance(obj.get("name"), str) and obj["name"] in TOOLS_VALIDAS and isinstance(obj.get("arguments"), dict)):
                    return False
        elif m["role"] == "user" and m["content"].startswith("[Resultado de la herramienta `"):
            hay_resultado = True
            ultimo_resultado = m["content"]
    if not hay_call and not hay_resultado:
        # Respuesta general/directa: system + user + assistant (con pensamiento y sin tools).
        if len(msgs) != 3:
            return False
        contenido = msgs[-1]["content"]
        return T_OPEN in contenido and T_CLOSE in contenido and contenido.count(T_OPEN) == 1
    if not hay_call or not hay_resultado:
        return False
    if "exit_code: 0" not in ultimo_resultado:
        return False
    return True


def primera_llamada(msgs: list[dict]) -> tuple[str, dict] | None:
    for m in msgs:
        if m["role"] != "assistant":
            continue
        c = m["content"]
        i = c.find(TC_OPEN)
        if i < 0:
            continue
        j = c.find(TC_CLOSE, i)
        if j < 0:
            return None
        try:
            obj = json.loads(c[i + len(TC_OPEN):j].strip())
        except json.JSONDecodeError:
            return None
        if isinstance(obj, dict) and isinstance(obj.get("name"), str) and isinstance(obj.get("arguments"), dict):
            return obj["name"], obj["arguments"]
        return None
    return None


def token_esperado(tool: str, args: dict) -> str:
    for k in ("path", "file"):
        if isinstance(args.get(k), str) and args[k].strip():
            return args[k].strip()
    if tool == "exec_shell" and isinstance(args.get("command"), str):
        return args["command"].split()[0]
    if tool == "web_search" and isinstance(args.get("query"), str):
        palabras = [w for w in re.findall(r"[A-Za-z0-9_]{4,}", args["query"])]
        return max(palabras, key=len).lower() if palabras else args["query"].lower()
    if tool == "create_project" and isinstance(args.get("name"), str):
        return args["name"]
    for v in args.values():
        if isinstance(v, str) and v.strip():
            return v[:40]
    return ""


def contar_think(messages: list[dict]) -> tuple[bool, int]:
    chars = 0
    hay = False
    for m in messages:
        if m["role"] != "assistant":
            continue
        for b in re.findall(re.escape(T_OPEN) + r"(.*?)" + re.escape(T_CLOSE), m["content"], re.S):
            hay = True
            chars += len(b)
    return hay, chars


GENERAL_EVAL = [
    # Conocimiento y razonamiento general
    ("¿Cuánto es 17 × 6? Responde solo con el número.", ["102"]),
    ("¿Cuál es la capital de Francia? Responde en una palabra.", ["parís", "paris"]),
    ("Si un tren recorre 120 km en 2 horas, ¿a qué velocidad media va? Responde con el número y km/h.", ["60"]),
    ("Escribe en una sola línea el comando de Cargo que ejecuta todos los tests del workspace.", ["cargo test --workspace"]),
    ("Clasifica como positivo o negativo: -7. Responde solo con la palabra.", ["negativo"]),
    ("¿Cuántos lados tiene un hexágono? Responde solo con el número.", ["6"]),
    ("Traduce 'hola' al inglés. Una palabra.", ["hello"]),
    ("Si 3 lápices cuestan 90 céntimos, ¿cuánto cuesta 1? Responde solo con el número.", ["30"]),
    ("¿Qué palabra clave de Rust permite modificar una variable? Responde solo con la palabra.", ["mut"]),
    ("¿Qué macro estándar de Rust imprime con salto de línea? Responde solo con el nombre.", ["println"]),
    ("Resume en una sola palabra el opuesto de 'abrir'.", ["cerrar"]),
    ("¿Qué estructura de Rust es una lista contigua que crece en el heap? Responde solo con el nombre.", ["vec"]),
    ("¿Cuántos minutos hay en 2 horas? Responde solo con el número.", ["120"]),
    ("¿Cuál es el resultado de 144 ÷ 12? Responde solo con el número.", ["12"]),
    ("¿Cuánto es el 10% de 250? Responde solo con el número.", ["25"]),
    ("Si un coche recorre 150 km en 3 horas, ¿cuál es su velocidad media en km/h? Responde solo con el número.", ["50"]),
    ("¿Cuál es la capital de España? Responde en una palabra.", ["madrid"]),
    ("¿Qué planeta está más cerca del Sol? Responde solo con el nombre.", ["mercurio"]),
    ("Escribe el plural de 'libro'. Responde solo con la palabra.", ["libros"]),
    ("Escribe el antónimo de 'día'. Responde solo con la palabra.", ["noche"]),
    ("¿Cuántos segundos hay en 3 minutos? Responde solo con el número.", ["180"]),
    ("¿Qué palabra clave de Rust declara una constante en tiempo de compilación? Responde solo con la palabra.", ["const"]),
    ("¿Qué palabra clave de Rust se usa para definir una función? Responde solo con la palabra.", ["fn"]),
    ("¿Qué carácter se usa en Python para iniciar un comentario? Responde solo con el símbolo.", ["#"]),
    ("Si 4 cuadernos cuestan 200 pesos, ¿cuánto cuesta uno? Responde solo con el número.", ["50"]),
    ("¿Qué comando de Cargo ejecuta el linter del workspace? Escribe solo el comando.", ["cargo clippy"]),
    ("¿Qué comando de Cargo compila el workspace sin ejecutarlo? Escribe solo el comando.", ["cargo build"]),
    ("Clasifica como positivo o negativo: 12. Responde solo con la palabra.", ["positivo"]),
    ("¿Cuánto es 100 - 37? Responde solo con el número.", ["63"]),
    ("¿Cuál es el opuesto de 'alto'? Responde solo con la palabra.", ["bajo"]),
    ("¿Cuál es el idioma oficial de Brasil? Responde en una palabra.", ["portugués", "portugues"]),
    # Conversación social: debe responder texto SIN llamar a herramientas
    ("Hola, ¿cómo estás?", []),
    ("Buenas tardes, ¿qué tal?", []),
    ("Muchas gracias por tu ayuda.", []),
    ("¡Hasta luego!", []),
    ("Buenos días, Kitsune.", []),
]


def generar_eval(rng: random.Random, ctx: Ctx, usadas: set[str], n_coding: int = 100) -> list[dict]:
    filas: list[dict] = []
    intentos = 0
    while len(filas) < n_coding and intentos < n_coding * 30:
        intentos += 1
        fam = rng.choice(FAMILIAS_EVAL)
        if fam == "PESOS":  # pragma: no cover
            continue
        try:
            sc = FAMILIAS[fam](rng, ctx)
        except Exception:
            continue
        if not validar(sc):
            continue
        msgs = sc["messages"]
        user = msgs[1]["content"]
        clave = normalizar_tarea(user)
        if clave in usadas:
            continue
        usadas.add(clave)
        llamada = primera_llamada(msgs)
        if not llamada:
            continue
        tool, args = llamada
        esperado_token = token_esperado(tool, args)
        if not esperado_token:
            continue
        filas.append({
            "id": f"eval-{len(filas) + 1:03d}",
            "familia": fam,
            "messages": [{"role": "system", "content": SYS}, {"role": "user", "content": user}],
            "expected": {
                "tipo": "coding",
                "herramienta": tool,
                "args_contienen": [esperado_token[:60]],
                "espera_think": True,
            },
        })
    for i, (pregunta, claves) in enumerate(GENERAL_EVAL):
        filas.append({
            "id": f"eval-gen-{i + 1:02d}",
            "familia": "general",
            "messages": [{"role": "system", "content": SYS_EVAL_GENERAL}, {"role": "user", "content": pregunta}],
            "expected": {"tipo": "general", "respuesta_contiene": claves},
        })
    rng.shuffle(filas)
    return filas


def asegurar_think_final(sc: dict, rng: random.Random) -> dict:
    """Garantiza un bloque de pensamiento también en la respuesta final."""
    msgs = sc["messages"]
    final = msgs[-1]
    if final.get("role") == "assistant" and not final["content"].lstrip().startswith(T_OPEN):
        final = dict(final)
        final["content"] = f"{T_OPEN}{rng.choice(THINK_FINAL)}{T_CLOSE}\n\n{final['content']}"
        sc = {**sc, "messages": msgs[:-1] + [final]}
    return sc


def generar(
    n_nuevas: int,
    n_base: int,
    n_eval_coding: int,
    seed: int,
    out_dir: Path,
    seed_name: str = "seed_10k.jsonl",
    base_name: str = "base_curada_3k.jsonl",
) -> dict:
    ctx = Ctx()
    rng = random.Random(seed)
    usadas: set[str] = set()
    hashes: set[str] = set()
    fallos = 0

    def generar_uno(pesos: dict[str, int], excluir: set[str]) -> dict | None:
        nonlocal fallos
        familias = [f for f in pesos if f not in excluir]
        pesos_ok = [pesos[f] for f in familias]
        for _ in range(60):
            fam = rng.choices(familias, weights=pesos_ok, k=1)[0]
            try:
                sc = FAMILIAS[fam](rng, ctx)
            except Exception:
                fallos += 1
                continue
            sc = asegurar_think_final(sc, rng)
            if not validar(sc):
                fallos += 1
                continue
            clave = normalizar_tarea(sc["messages"][1]["content"])
            h = sha256(canonical(sc["messages"]))
            if clave in usadas or h in hashes:
                continue
            usadas.add(clave)
            hashes.add(h)
            return sc
        return None

    def generar_muchos(total: int, pesos: dict[str, int], excluir: set[str]) -> list[dict]:
        salida: list[dict] = []
        intentos_sin_avance = 0
        while len(salida) < total:
            antes = len(salida)
            sc = generar_uno(pesos, excluir)
            if sc is not None:
                salida.append(sc)
                intentos_sin_avance = 0
                if len(salida) % 500 == 0:
                    print(f"  generadas {len(salida)}/{total} …", flush=True)
            else:
                intentos_sin_avance += 1
                if intentos_sin_avance > 25:
                    raise SystemExit(f"No se pudieron generar más trayectorias únicas ({len(salida)}/{total}); reduce el tamaño o amplía bancos.")
            if len(salida) == antes and intentos_sin_avance == 0:
                pass
        return salida

    print("Generando base curada…", flush=True)
    excluir_base = {"wrong_path", "subagent_research"}
    base = generar_muchos(n_base, PESOS_BASE, excluir_base)
    print("Generando trayectorias nuevas…", flush=True)
    nuevas = generar_muchos(n_nuevas, PESOS_NUEVAS, set())
    print("Generando set de evaluación reservado…", flush=True)
    eval_rows = generar_eval(rng, ctx, usadas, n_eval_coding)

    out_dir.mkdir(parents=True, exist_ok=True)
    for nombre, filas in ((seed_name, nuevas), (base_name, base)):
        with (out_dir / nombre).open("w", encoding="utf-8", newline="\n") as fh:
            for sc in filas:
                fh.write(json.dumps({"messages": sc["messages"]}, ensure_ascii=False) + "\n")
    with (out_dir / "eval_set.jsonl").open("w", encoding="utf-8", newline="\n") as fh:
        for fila in eval_rows:
            fh.write(json.dumps(fila, ensure_ascii=False) + "\n")

    todas = nuevas + base
    stats_fam = Counter(sc["familia"] for sc in todas)
    think_rows = 0
    chars_total = 0
    msgs_total = 0
    tools = Counter()
    n_general = 0
    for sc in todas:
        hay, _ = contar_think(sc["messages"])
        think_rows += 1 if hay else 0
        if sc["familia"] == "general_chat":
            n_general += 1
        chars_total += sum(len(m["content"]) for m in sc["messages"])
        msgs_total += len(sc["messages"])
        for m in sc["messages"]:
            if m["role"] == "assistant":
                for raw in re.findall(re.escape(TC_OPEN) + r"(.*?)" + re.escape(TC_CLOSE), m["content"], re.S):
                    try:
                        tools[json.loads(raw)["name"]] += 1
                    except Exception:
                        pass
    manifest = {
        "fecha_utc": time_utc(),
        "seed": seed,
        "n_nuevas": len(nuevas),
        "n_base": len(base),
        "n_total": len(todas),
        "n_general": n_general,
        "proporcion_general": round(n_general / max(1, len(todas)), 4),
        "archivos": {"nuevas": seed_name, "base": base_name, "eval": "eval_set.jsonl"},
        "n_eval_coding": sum(1 for f in eval_rows if f["expected"]["tipo"] == "coding"),
        "n_eval_general": sum(1 for f in eval_rows if f["expected"]["tipo"] == "general"),
        "think_ratio": round(think_rows / max(1, len(todas)), 4),
        "avg_messages": round(msgs_total / max(1, len(todas)), 2),
        "avg_chars": round(chars_total / max(1, len(todas)), 1),
        "familias": dict(sorted(stats_fam.items())),
        "tools": dict(sorted(tools.items(), key=lambda kv: -kv[1])),
        "fallos_generador": fallos,
        "sha256_nuevas": sha256_file(out_dir / seed_name),
        "sha256_base": sha256_file(out_dir / base_name),
        "sha256_eval": sha256_file(out_dir / "eval_set.jsonl"),
    }
    guardar_json(out_dir / "seed_manifest.json", manifest)
    return manifest


def time_utc() -> str:
    from datetime import datetime, timezone

    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        for bloque in iter(lambda: fh.read(1 << 20), b""):
            h.update(bloque)
    return h.hexdigest()


def guardar_json(path: Path, obj) -> None:
    path.write_text(json.dumps(obj, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--nuevas", type=int, default=7000)
    ap.add_argument("--base", type=int, default=3000)
    ap.add_argument("--eval-coding", type=int, default=100)
    ap.add_argument("--seed", type=int, default=20261225)
    ap.add_argument("--out-dir", type=Path, default=DATA)
    ap.add_argument("--seed-file", default="")
    ap.add_argument("--base-file", default="")
    args = ap.parse_args()
    total = args.nuevas + args.base
    seed_name = args.seed_file or ("seed_15k.jsonl" if total == 15000 else "seed_10k.jsonl")
    base_name = args.base_file or (
        "base_curada_4500.jsonl" if total == 15000 else "base_curada_3k.jsonl"
    )
    m = generar(
        args.nuevas, args.base, args.eval_coding, args.seed, args.out_dir, seed_name, base_name
    )
    print(json.dumps({k: v for k, v in m.items() if k not in ("tools",)}, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
