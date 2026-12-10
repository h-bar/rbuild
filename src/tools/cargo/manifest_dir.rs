//! Scan Rust source files for compile-time `env!("CARGO_MANIFEST_DIR")` uses.
use std::collections::HashSet;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use walkdir::WalkDir;

use crate::protocol::ExcludedPath;

/// Scan synced `.rs` files in `root` for compile-time `env!("CARGO_MANIFEST_DIR")`
/// or `option_env!("CARGO_MANIFEST_DIR")` uses that could bake the remote workspace
/// path into the compiled binary.
pub(crate) fn find_compile_time_manifest_dir_uses(
    root: &Path,
    excluded: &[ExcludedPath],
    include_tests: bool,
) -> Vec<String> {
    let excluded_dirs: HashSet<PathBuf> = excluded
        .iter()
        .filter(|entry| entry.directory)
        .map(|entry| PathBuf::from(std::ffi::OsStr::from_bytes(&entry.path)))
        .collect();
    let excluded_files: HashSet<PathBuf> = excluded
        .iter()
        .filter(|entry| !entry.directory)
        .map(|entry| PathBuf::from(std::ffi::OsStr::from_bytes(&entry.path)))
        .collect();

    let mut matches = Vec::new();
    let mut walk = WalkDir::new(root)
        .min_depth(1)
        .follow_links(false)
        .into_iter();
    while let Some(entry) = walk.next() {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(relative) = entry.path().strip_prefix(root) else {
            continue;
        };
        let file_name = entry.file_name().to_str();
        if entry.file_type().is_dir() {
            if excluded_dirs.contains(relative)
                || matches!(file_name, Some(".git" | "target" | "node_modules"))
                || (!include_tests && file_name == Some("tests"))
            {
                walk.skip_current_dir();
            }
            continue;
        }
        if !entry.file_type().is_file() || excluded_files.contains(relative) {
            continue;
        }
        if entry.path().extension().and_then(|ext| ext.to_str()) != Some("rs")
            || file_name == Some("build.rs")
        {
            continue;
        }
        let Ok(contents) = fs::read_to_string(entry.path()) else {
            continue;
        };
        if has_compile_time_manifest_dir_use(&contents)
            && let Some(text) = relative.to_str()
        {
            matches.push(text.to_owned());
        }
    }
    matches.sort();
    matches
}

fn has_compile_time_manifest_dir_use(source: &str) -> bool {
    if !source.contains("CARGO_MANIFEST_DIR") {
        return false;
    }
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut pending_cfg_test = false;
    let mut cfg_test_depth: usize = 0;
    let mut include_delims: Vec<u8> = Vec::new();

    while i < len {
        // Line comment `// ...`
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment `/* ... */`
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i + 1 < len && depth > 0 {
                if bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth > 0 {
                break;
            }
            continue;
        }
        // Raw string literal: r"...", r#"..."#, br#"..."#, cr#"..."#
        if let Some(end) = skip_raw_string(bytes, i) {
            i = end;
            continue;
        }
        // Regular string literal `"..."`
        if bytes[i] == b'"' {
            i = skip_quoted_string(bytes, i);
            continue;
        }
        // Character literal `'a'`, `'\''`, `'{'` (without eating lifetimes like `'a`)
        if bytes[i] == b'\'' {
            if let Some(end) = skip_char_literal(source, i) {
                i = end;
                continue;
            }
            i += 1;
            continue;
        }
        // Attribute `#[cfg(test)]`
        if cfg_test_depth == 0
            && i + 1 < len
            && bytes[i] == b'#'
            && bytes[i + 1] == b'['
            && let Some(end) = match_cfg_test_attr(bytes, i)
        {
            pending_cfg_test = true;
            i = end;
            continue;
        }
        // Track `#[cfg(test)]` block delimiters and `include*!(...)` macro delimiters
        match bytes[i] {
            b'{' => {
                if cfg_test_depth > 0 {
                    cfg_test_depth += 1;
                } else if pending_cfg_test {
                    pending_cfg_test = false;
                    cfg_test_depth = 1;
                }
                if !include_delims.is_empty() {
                    include_delims.push(b'}');
                }
                i += 1;
                continue;
            }
            b'}' => {
                cfg_test_depth = cfg_test_depth.saturating_sub(1);
                if include_delims.last() == Some(&b'}') {
                    include_delims.pop();
                }
                i += 1;
                continue;
            }
            b'(' => {
                if !include_delims.is_empty() {
                    include_delims.push(b')');
                }
                i += 1;
                continue;
            }
            b')' => {
                if include_delims.last() == Some(&b')') {
                    include_delims.pop();
                }
                i += 1;
                continue;
            }
            b'[' => {
                if !include_delims.is_empty() {
                    include_delims.push(b']');
                }
                i += 1;
                continue;
            }
            b']' => {
                if include_delims.last() == Some(&b']') {
                    include_delims.pop();
                }
                i += 1;
                continue;
            }
            b';' => {
                if cfg_test_depth == 0 {
                    pending_cfg_test = false;
                }
                i += 1;
                continue;
            }
            _ => {}
        }
        // Identifiers and macro invocations
        if is_ident_start(bytes[i]) {
            let start = i;
            i += 1;
            while i < len && is_ident_continue(bytes[i]) {
                i += 1;
            }
            if cfg_test_depth > 0 {
                continue;
            }
            let ident = &source[start..i];
            if matches!(ident, "include_str" | "include_bytes" | "include") {
                let mut cursor = skip_ws(bytes, i);
                if cursor < len && bytes[cursor] == b'!' {
                    cursor = skip_ws(bytes, cursor + 1);
                    if let Some(close) = cursor.checked_sub(0).and_then(|pos| {
                        bytes.get(pos).and_then(|&b| match b {
                            b'(' => Some(b')'),
                            b'[' => Some(b']'),
                            b'{' => Some(b'}'),
                            _ => None,
                        })
                    }) {
                        include_delims.push(close);
                        i = cursor + 1;
                        continue;
                    }
                }
            } else if include_delims.is_empty()
                && matches!(ident, "env" | "option_env")
                && matches_manifest_dir_macro(bytes, i)
            {
                return true;
            }
            continue;
        }
        i += 1;
    }
    false
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn skip_quoted_string(bytes: &[u8], mut i: usize) -> usize {
    i += 1; // opening '"'
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
        } else if bytes[i] == b'"' {
            return i + 1;
        } else {
            i += 1;
        }
    }
    bytes.len()
}

fn skip_raw_string(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    if matches!(bytes.get(i), Some(b'b' | b'c')) && bytes.get(i + 1) == Some(&b'r') {
        i += 2;
    } else if bytes.get(i) == Some(&b'r') {
        i += 1;
    } else {
        return None;
    }
    // Avoid matching identifiers like `return` or `bar"..."`.
    if start > 0 && is_ident_continue(bytes[start - 1]) {
        return None;
    }
    let mut hashes = 0usize;
    while bytes.get(i) == Some(&b'#') {
        hashes += 1;
        i += 1;
    }
    if bytes.get(i) != Some(&b'"') {
        return None;
    }
    i += 1;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let mut matched = 0;
            while matched < hashes && bytes.get(i + 1 + matched) == Some(&b'#') {
                matched += 1;
            }
            if matched == hashes {
                return Some(i + 1 + hashes);
            }
        }
        i += 1;
    }
    Some(bytes.len())
}

fn skip_char_literal(source: &str, start: usize) -> Option<usize> {
    let rest = &source[start + 1..];
    let mut chars = rest.chars();
    let first = chars.next()?;
    if first == '\\' {
        let mut cursor = start + 2;
        let bytes = source.as_bytes();
        while cursor < bytes.len() && cursor - start <= 12 {
            if bytes[cursor] == b'\'' {
                return Some(cursor + 1);
            }
            if bytes[cursor] == b'\n' {
                return None;
            }
            cursor += 1;
        }
        return None;
    }
    if first != '\'' && first != '\n' && chars.next() == Some('\'') {
        return Some(start + 1 + first.len_utf8() + 1);
    }
    None
}

fn match_cfg_test_attr(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = skip_ws(bytes, start + 2); // after `#[`
    if !bytes.get(i..)?.starts_with(b"cfg") {
        return None;
    }
    i += 3;
    if bytes.get(i).is_some_and(|&b| is_ident_continue(b)) {
        return None;
    }
    i = skip_ws(bytes, i);
    if bytes.get(i) != Some(&b'(') {
        return None;
    }
    i = skip_ws(bytes, i + 1);
    if !bytes.get(i..)?.starts_with(b"test") {
        return None;
    }
    i += 4;
    if bytes.get(i).is_some_and(|&b| is_ident_continue(b)) {
        return None;
    }
    i = skip_ws(bytes, i);
    if bytes.get(i) != Some(&b')') {
        return None;
    }
    i = skip_ws(bytes, i + 1);
    if bytes.get(i) != Some(&b']') {
        return None;
    }
    Some(i + 1)
}

fn matches_manifest_dir_macro(bytes: &[u8], after_ident: usize) -> bool {
    let mut i = skip_ws(bytes, after_ident);
    if bytes.get(i) != Some(&b'!') {
        return false;
    }
    i = skip_ws(bytes, i + 1);
    let close = match bytes.get(i) {
        Some(b'(') => b')',
        Some(b'[') => b']',
        Some(b'{') => b'}',
        _ => return false,
    };
    i = skip_ws(bytes, i + 1);
    let needle = b"\"CARGO_MANIFEST_DIR\"";
    if !bytes.get(i..).is_some_and(|rest| rest.starts_with(needle)) {
        return false;
    }
    i = skip_ws(bytes, i + needle.len());
    matches!(bytes.get(i), Some(&b) if b == close || b == b',')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_only_runtime_compile_time_manifest_dir_macros() {
        for should_warn in [
            r#"fn main() { let p = env!("CARGO_MANIFEST_DIR"); }"#,
            r#"fn main() { let p = option_env!( "CARGO_MANIFEST_DIR" ); }"#,
            r#"fn main() { let p = std::env!("CARGO_MANIFEST_DIR", "missing"); }"#,
            r#"#[cfg(test)] mod tests; fn main() { let _ = env!("CARGO_MANIFEST_DIR"); }"#,
            r#"#[cfg(test)] mod tests { fn t() { let _ = '{'; } } fn main() { let _ = env!("CARGO_MANIFEST_DIR"); }"#,
            r#"fn f<'a>(s: &'a str) { let c = '"'; let _ = (s, c, env!("CARGO_MANIFEST_DIR")); }"#,
        ] {
            assert!(
                has_compile_time_manifest_dir_use(should_warn),
                "expected warning for: {should_warn}"
            );
        }

        for safe in [
            r#"const DATA: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/a.txt"));"#,
            r#"const BIN: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/a.bin"));"#,
            r#"include!(concat!(env!("CARGO_MANIFEST_DIR"), "/gen.rs"));"#,
            r#"fn main() { let _ = std::env::var("CARGO_MANIFEST_DIR"); }"#,
            r#"// let _ = env!("CARGO_MANIFEST_DIR");"#,
            r#"/* /* nested */ env!("CARGO_MANIFEST_DIR") */"#,
            r#"const S: &str = "env!(\"CARGO_MANIFEST_DIR\")";"#,
            r##"const R: &str = r#"env!("CARGO_MANIFEST_DIR")"#;"##,
            r#"#[cfg(test)] mod tests { fn t() { let _ = env!("CARGO_MANIFEST_DIR"); } }"#,
            r#"fn main() { let _ = my_env!("CARGO_MANIFEST_DIR"); }"#,
        ] {
            assert!(
                !has_compile_time_manifest_dir_use(safe),
                "unexpected warning for: {safe}"
            );
        }
    }

    #[test]
    fn scans_project_skipping_build_rs_tests_and_ignored_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::create_dir_all(root.join("ignored_dir")).unwrap();
        fs::write(
            root.join("build.rs"),
            r#"fn main() { let _ = env!("CARGO_MANIFEST_DIR"); }"#,
        )
        .unwrap();
        fs::write(
            root.join("tests/it.rs"),
            r#"fn t() { let _ = env!("CARGO_MANIFEST_DIR"); }"#,
        )
        .unwrap();
        fs::write(
            root.join("ignored_dir/gen.rs"),
            r#"fn g() { let _ = env!("CARGO_MANIFEST_DIR"); }"#,
        )
        .unwrap();
        fs::write(
            root.join("src/main.rs"),
            r#"fn main() { let _ = env!("CARGO_MANIFEST_DIR"); }"#,
        )
        .unwrap();
        let excluded = vec![ExcludedPath {
            path: b"ignored_dir".to_vec(),
            directory: true,
        }];
        assert_eq!(
            find_compile_time_manifest_dir_uses(root, &excluded, false),
            vec!["src/main.rs"]
        );
        assert_eq!(
            find_compile_time_manifest_dir_uses(root, &excluded, true),
            vec!["src/main.rs", "tests/it.rs"]
        );
    }
}
