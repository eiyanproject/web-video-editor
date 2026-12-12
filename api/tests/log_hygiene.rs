//! Logs carry ids, counts and route templates, never file names (vault note
//! `Observability`). This scans every `tracing::` call in `src/` and fails if
//! one formats a path or a job's `source`.
//! Deployment directories (database file, analysis cache) are the only
//! allowed paths: they are the app's own, not library content.

use std::fs;

const ALLOWED: &[&str] = &["db_file.display()", "cache.display()"];
const FORBIDDEN: &[&str] = &[".display()", ".source", "path =", "p.display", "outdir"];

fn tracing_calls(src: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = src;
    while let Some(i) = rest.find("tracing::") {
        rest = &rest[i..];
        let is_macro = ["info!", "warn!", "error!", "debug!", "trace!"]
            .iter()
            .any(|m| rest["tracing::".len()..].starts_with(m));
        let end = rest.find(");").map(|e| e + 2).unwrap_or(rest.len());
        if is_macro {
            out.push(rest[..end].to_string());
        }
        rest = &rest["tracing::".len()..];
    }
    out
}

#[test]
fn tracing_calls_never_print_paths_or_sources() {
    let mut bad = Vec::new();
    for entry in fs::read_dir("src").unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let text = fs::read_to_string(&path).unwrap();
        for call in tracing_calls(&text) {
            let mut scrubbed = call.clone();
            for a in ALLOWED {
                scrubbed = scrubbed.replace(a, "");
            }
            if FORBIDDEN.iter().any(|f| scrubbed.contains(f)) {
                bad.push(format!("{}: {}", path.display(), call.replace('\n', " ")));
            }
        }
    }
    assert!(
        bad.is_empty(),
        "log lines that print a path:\n{}",
        bad.join("\n")
    );
}

#[test]
fn scanner_catches_a_path() {
    let calls = tracing_calls(r#"fn f(){ tracing::info!("x {}", p.display()); }"#);
    assert_eq!(calls.len(), 1);
    assert!(calls[0].contains(".display()"));
}
