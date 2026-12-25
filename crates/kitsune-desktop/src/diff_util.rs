//! Diff de líneas (LCS) para el Inspector: vista unificada y lado a lado.

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffOp {
    Equal(String),
    Delete(String),
    Insert(String),
}

/// Calcula una secuencia de operaciones de línea entre `before` y `after`.
/// Para archivos grandes cae a un reemplazo completo (todas las líneas fuera /
/// todas dentro) para mantener el coste acotado en el hilo de UI.
pub fn diff_lines(before: &str, after: &str) -> Vec<DiffOp> {
    let a: Vec<&str> = before.lines().collect();
    let b: Vec<&str> = after.lines().collect();
    let n = a.len();
    let m = b.len();
    if n == 0 && m == 0 {
        return Vec::new();
    }
    if n.saturating_mul(m) > 250_000 {
        let mut ops = Vec::with_capacity(n + m);
        for line in &a {
            ops.push(DiffOp::Delete((*line).to_string()));
        }
        for line in &b {
            ops.push(DiffOp::Insert((*line).to_string()));
        }
        return ops;
    }
    let width = m + 1;
    let mut dp = vec![0u32; (n + 1) * width];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i * width + j] = if a[i] == b[j] {
                dp[(i + 1) * width + (j + 1)] + 1
            } else {
                dp[(i + 1) * width + j].max(dp[i * width + (j + 1)])
            };
        }
    }
    let mut ops = Vec::with_capacity(n + m);
    let mut i = 0usize;
    let mut j = 0usize;
    while i < n && j < m {
        if a[i] == b[j] {
            ops.push(DiffOp::Equal(a[i].to_string()));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * width + j] >= dp[i * width + (j + 1)] {
            ops.push(DiffOp::Delete(a[i].to_string()));
            i += 1;
        } else {
            ops.push(DiffOp::Insert(b[j].to_string()));
            j += 1;
        }
    }
    while i < n {
        ops.push(DiffOp::Delete(a[i].to_string()));
        i += 1;
    }
    while j < m {
        ops.push(DiffOp::Insert(b[j].to_string()));
        j += 1;
    }
    ops
}

/// Devuelve (líneas_añadidas, líneas_eliminadas).
pub fn diff_stats(before: &str, after: &str) -> (usize, usize) {
    let mut added = 0usize;
    let mut removed = 0usize;
    for op in diff_lines(before, after) {
        match op {
            DiffOp::Insert(_) => added += 1,
            DiffOp::Delete(_) => removed += 1,
            DiffOp::Equal(_) => {}
        }
    }
    (added, removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detecta_cambios_y_lineas_iguales() {
        let before = "uno\ndos\ntres\n";
        let after = "uno\ndos cambiado\ntres\ncuatro\n";
        let ops = diff_lines(before, after);
        let (added, removed) = diff_stats(before, after);
        assert_eq!(added, 2);
        assert_eq!(removed, 1);
        assert!(ops.contains(&DiffOp::Equal("uno".into())));
        assert!(ops.contains(&DiffOp::Equal("tres".into())));
        assert!(ops.contains(&DiffOp::Insert("cuatro".into())));
        assert!(ops.contains(&DiffOp::Delete("dos".into())));
    }

    #[test]
    fn archivo_nuevo_es_todo_insercion() {
        let ops = diff_lines("", "a\nb\n");
        assert_eq!(
            ops,
            vec![DiffOp::Insert("a".into()), DiffOp::Insert("b".into())]
        );
    }
}
