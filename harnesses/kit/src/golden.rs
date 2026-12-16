//! Golden files: an observation's expected view, kept beside the tests. `GOLDENS_WRITE=1` rewrites them; review the
//! diff. Goldens record what was observed, never what a caller should do.

use std::path::Path;

/// Compares `actual` with the golden file `dir/name`, or rewrites it when `GOLDENS_WRITE=1`.
pub fn check(dir: &Path, name: &str, actual: &str) -> Result<(), String> {
    let path = dir.join(name);
    if std::env::var_os("GOLDENS_WRITE").is_some_and(|v| v == "1") {
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
        return std::fs::write(&path, actual)
            .map_err(|e| format!("cannot write {}: {e}", path.display()));
    }
    let want = std::fs::read_to_string(&path).map_err(|e| {
        format!(
            "cannot read {} ({e}); write it with GOLDENS_WRITE=1",
            path.display()
        )
    })?;
    if want == actual {
        return Ok(());
    }
    let line = want
        .lines()
        .zip(actual.lines())
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| want.lines().count().min(actual.lines().count()));
    Err(format!(
        "{} differs from line {}:\n--- want\n{}\n--- got\n{}\nrewrite with GOLDENS_WRITE=1 and review the diff",
        path.display(),
        line + 1,
        want.lines().nth(line).unwrap_or("(end)"),
        actual.lines().nth(line).unwrap_or("(end)")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_golden_matches_or_says_where_it_differs() {
        let dir =
            std::path::Path::new("/tmp").join(format!("harness-kit-golden-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("g"), "a\nb\n").unwrap();
        assert!(check(&dir, "g", "a\nb\n").is_ok());
        let err = check(&dir, "g", "a\nc\n").unwrap_err();
        assert!(
            err.contains("from line 2") && err.contains("--- got\nc"),
            "{err}"
        );
        assert!(
            check(&dir, "none", "x")
                .unwrap_err()
                .contains("GOLDENS_WRITE=1")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
