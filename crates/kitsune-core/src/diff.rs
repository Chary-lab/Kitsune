//! Diff de líneas en Rust puro (H4): motor LCS con salida unificada.
//!
//! Lo usan la GUI (panel Diff), la herramienta `diff` como fallback cuando
//! `bdiff` no está disponible y la CLI `kitsune diff`.

use serde::{Deserialize, Serialize};

/// Operación de una línea en el diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DiffOp {
    Equal { text: String },
    Delete { text: String },
    Insert { text: String },
}

impl DiffOp {
    pub fn text(&self) -> &str {
        match self {
            DiffOp::Equal { text } | DiffOp::Delete { text } | DiffOp::Insert { text } => text,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            DiffOp::Equal { .. } => "equal",
            DiffOp::Delete { .. } => "delete",
            DiffOp::Insert { .. } => "insert",
        }
    }
}

/// Línea ya formateada para pintar en la GUI o en consola.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: String,
    pub text: String,
}

const MAX_LCS_CELLS: usize = 4_000_000;

/// Calcula las operaciones de edición entre dos textos por líneas (LCS).
pub fn diff_ops(old: &str, new: &str) -> Vec<DiffOp> {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    if a == b {
        return a
            .iter()
            .map(|line| DiffOp::Equal {
                text: (*line).to_string(),
            })
            .collect();
    }
    let n = a.len();
    let m = b.len();
    if n.saturating_mul(m) > MAX_LCS_CELLS {
        // Archivos enormes: prefijo y sufijo comunes y bloque central reemplazado.
        let mut prefix = 0;
        while prefix < n && prefix < m && a[prefix] == b[prefix] {
            prefix += 1;
        }
        let mut suffix = 0;
        while suffix < n - prefix && suffix < m - prefix && a[n - 1 - suffix] == b[m - 1 - suffix] {
            suffix += 1;
        }
        let mut ops: Vec<DiffOp> = a[..prefix]
            .iter()
            .map(|line| DiffOp::Equal {
                text: (*line).to_string(),
            })
            .collect();
        ops.extend(a[prefix..n - suffix].iter().map(|line| DiffOp::Delete {
            text: (*line).to_string(),
        }));
        ops.extend(b[prefix..m - suffix].iter().map(|line| DiffOp::Insert {
            text: (*line).to_string(),
        }));
        ops.extend(a[n - suffix..].iter().map(|line| DiffOp::Equal {
            text: (*line).to_string(),
        }));
        return ops;
    }

    // Programación dinámica LCS con tabla (n+1) x (m+1).
    let width = m + 1;
    let mut table = vec![0u32; (n + 1) * width];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[i * width + j] = if a[i] == b[j] {
                table[(i + 1) * width + j + 1] + 1
            } else {
                table[(i + 1) * width + j].max(table[i * width + j + 1])
            };
        }
    }
    let mut ops = Vec::with_capacity(n + m);
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if a[i] == b[j] {
            ops.push(DiffOp::Equal {
                text: a[i].to_string(),
            });
            i += 1;
            j += 1;
        } else if table[(i + 1) * width + j] >= table[i * width + j + 1] {
            ops.push(DiffOp::Delete {
                text: a[i].to_string(),
            });
            i += 1;
        } else {
            ops.push(DiffOp::Insert {
                text: b[j].to_string(),
            });
            j += 1;
        }
    }
    while i < n {
        ops.push(DiffOp::Delete {
            text: a[i].to_string(),
        });
        i += 1;
    }
    while j < m {
        ops.push(DiffOp::Insert {
            text: b[j].to_string(),
        });
        j += 1;
    }
    ops
}

/// Diff unificado estilo `diff -u` (sin marcas de fecha).
pub fn unified_diff(
    old: &str,
    new: &str,
    old_label: &str,
    new_label: &str,
    context: usize,
) -> String {
    let ops = diff_ops(old, new);
    if ops.iter().all(|op| matches!(op, DiffOp::Equal { .. })) {
        return String::new();
    }
    let context = context.min(50);
    // Marcar qué operaciones caen cerca de un cambio.
    let mut keep = vec![false; ops.len()];
    for (index, op) in ops.iter().enumerate() {
        if !matches!(op, DiffOp::Equal { .. }) {
            let start = index.saturating_sub(context);
            let end = (index + context + 1).min(ops.len());
            for flag in &mut keep[start..end] {
                *flag = true;
            }
        }
    }

    let a_len = old.lines().count();
    let b_len = new.lines().count();
    let a_name = if old_label.is_empty() {
        "/dev/null"
    } else {
        old_label
    };
    let b_name = if new_label.is_empty() {
        "/dev/null"
    } else {
        new_label
    };
    let mut out = format!("--- {a_name}\n+++ {b_name}\n");

    let mut index = 0usize;
    let mut a_line = 1usize; // próxima línea 1-based en el original
    let mut b_line = 1usize;
    let _ = (a_len, b_len);
    while index < ops.len() {
        if !keep[index] {
            match ops[index] {
                DiffOp::Equal { .. } => {
                    a_line += 1;
                    b_line += 1;
                }
                DiffOp::Delete { .. } => a_line += 1,
                DiffOp::Insert { .. } => b_line += 1,
            }
            index += 1;
            continue;
        }
        // Hueco contiguo: calcular longitudes de ambos lados.
        let start = index;
        let mut end = index;
        while end < ops.len() && keep[end] {
            end += 1;
        }
        let (mut a_count, mut b_count) = (0usize, 0usize);
        for op in &ops[start..end] {
            match op {
                DiffOp::Equal { .. } => {
                    a_count += 1;
                    b_count += 1;
                }
                DiffOp::Delete { .. } => a_count += 1,
                DiffOp::Insert { .. } => b_count += 1,
            }
        }
        let a_start = if a_count == 0 {
            a_line.saturating_sub(1)
        } else {
            a_line
        };
        let b_start = if b_count == 0 {
            b_line.saturating_sub(1)
        } else {
            b_line
        };
        out.push_str(&format!(
            "@@ -{a_start},{a_count} +{b_start},{b_count} @@\n"
        ));
        for op in &ops[start..end] {
            let sign = match op {
                DiffOp::Equal { .. } => ' ',
                DiffOp::Delete { .. } => '-',
                DiffOp::Insert { .. } => '+',
            };
            out.push(sign);
            out.push_str(op.text());
            out.push('\n');
            match op {
                DiffOp::Equal { .. } => {
                    a_line += 1;
                    b_line += 1;
                }
                DiffOp::Delete { .. } => a_line += 1,
                DiffOp::Insert { .. } => b_line += 1,
            }
        }
        index = end;
    }
    out
}

/// Convierte un diff unificado en líneas etiquetadas para la GUI.
pub fn diff_lines_from_unified(unified: &str) -> Vec<DiffLine> {
    unified
        .lines()
        .map(|line| {
            let kind = if line.starts_with("+++") || line.starts_with("---") {
                "header"
            } else if line.starts_with("@@") {
                "hunk"
            } else if line.starts_with('+') {
                "insert"
            } else if line.starts_with('-') {
                "delete"
            } else {
                "equal"
            };
            DiffLine {
                kind: kind.to_string(),
                text: line.to_string(),
            }
        })
        .collect()
}

/// Resumen corto de cambios: `+N -M`.
pub fn diff_summary(old: &str, new: &str) -> String {
    let ops = diff_ops(old, new);
    let added = ops
        .iter()
        .filter(|op| matches!(op, DiffOp::Insert { .. }))
        .count();
    let removed = ops
        .iter()
        .filter(|op| matches!(op, DiffOp::Delete { .. }))
        .count();
    if added == 0 && removed == 0 {
        "sin cambios".to_string()
    } else {
        format!("+{added} -{removed}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn textos_iguales_no_producen_diff() {
        assert_eq!(unified_diff("a\nb\n", "a\nb\n", "a", "b", 3), "");
        assert_eq!(diff_summary("a\nb", "a\nb"), "sin cambios");
    }

    #[test]
    fn reemplazo_en_una_linea() {
        let diff = unified_diff("a\nb\nc\n", "a\nB\nc\n", "viejo.txt", "nuevo.txt", 3);
        assert!(diff.starts_with("--- viejo.txt\n+++ nuevo.txt\n"));
        assert!(diff.contains("@@ -1,3 +1,3 @@"));
        assert!(diff.contains("\n-b\n+B\n"));
        assert_eq!(diff_summary("a\nb\nc", "a\nB\nc"), "+1 -1");
    }

    #[test]
    fn insercion_y_borrado() {
        let ops = diff_ops("uno\ndos\n", "cero\nuno\n");
        assert!(ops.contains(&DiffOp::Insert {
            text: "cero".into()
        }));
        assert!(ops.contains(&DiffOp::Delete { text: "dos".into() }));
        assert!(ops.contains(&DiffOp::Equal { text: "uno".into() }));
    }

    #[test]
    fn contexto_recorta_lineas_iguales_lejanas() {
        let old: String = (1..=20).map(|n| format!("linea {n}\n")).collect();
        let new = old.replace("linea 10", "linea diez");
        let diff = unified_diff(&old, &new, "a", "b", 1);
        assert!(diff.contains("@@ -9,3 +9,3 @@"));
        assert!(!diff.contains("linea 1\n"));
        assert!(diff.contains("\n-linea 10\n+linea diez\n"));
    }

    #[test]
    fn lineas_para_gui() {
        let lines = diff_lines_from_unified("--- a\n+++ b\n@@ -1 +1 @@\n-x\n+y\n z\n");
        assert_eq!(lines[0].kind, "header");
        assert_eq!(lines[2].kind, "hunk");
        assert_eq!(lines[3].kind, "delete");
        assert_eq!(lines[4].kind, "insert");
        assert_eq!(lines[5].kind, "equal");
    }

    #[test]
    fn archivo_vacio_a_contenido() {
        let diff = unified_diff("", "hola\n", "/dev/null", "nuevo", 3);
        assert!(diff.contains("@@ -0,0 +1,1 @@"));
        assert!(diff.contains("\n+hola\n"));
    }
}
