//! Preset path scopes: validating them at load time and matching them in Rego.

use super::set::PolicySource;

/// The largest number of brace/bracket nesting levels a scope glob may use.
const MAX_GLOB_NESTING: usize = 8;

/// Validate one preset path-scope entry.
pub fn validate_scope_entry(entry: &str) -> Result<(), String> {
    let value = entry.trim();
    if value.is_empty() {
        return Err("a path scope entry may not be empty".to_string());
    }
    if value.contains('\0') {
        return Err("a path scope entry may not contain a NUL byte".to_string());
    }
    if value.starts_with('~') {
        return Err(
            "a '~' path is not expanded in a preset scope; write it relative to the workspace root or absolute"
                .to_string(),
        );
    }
    if value.split('/').any(|component| component == "..") {
        return Err("a path scope entry may not contain a '..' component".to_string());
    }
    validate_glob(value)?;
    Ok(())
}

/// Validate the glob syntax of one scope entry.
fn validate_glob(pattern: &str) -> Result<(), String> {
    let mut brackets: Vec<usize> = Vec::new();
    let mut braces: Vec<usize> = Vec::new();
    for (index, ch) in pattern.char_indices() {
        match ch {
            '[' => {
                if brackets.len() >= MAX_GLOB_NESTING {
                    return Err(format!(
                        "the glob nests character classes more than {MAX_GLOB_NESTING} deep"
                    ));
                }
                brackets.push(index);
            }
            ']' => {
                if brackets.pop().is_none() {
                    return Err(
                        "the glob closes a character class that was never opened".to_string()
                    );
                }
                if let Some(open) = brackets.last() {
                    // A class must not be empty: `[]` is refused by the matcher.
                    if *open + 1 == index {
                        return Err("the glob carries an empty character class".to_string());
                    }
                }
            }
            '{' => {
                if braces.len() >= MAX_GLOB_NESTING {
                    return Err(format!(
                        "the glob nests alternations more than {MAX_GLOB_NESTING} deep"
                    ));
                }
                braces.push(index);
            }
            '}' => {
                if braces.pop().is_none() {
                    return Err("the glob closes an alternation that was never opened".to_string());
                }
                if let Some(open) = braces.last()
                    && *open + 1 == index
                {
                    return Err("the glob carries an empty alternation".to_string());
                }
            }
            _ => {}
        }
    }
    if !brackets.is_empty() {
        return Err("the glob leaves a character class unclosed".to_string());
    }
    if !braces.is_empty() {
        return Err("the glob leaves an alternation unclosed".to_string());
    }
    // globset refuses a recursive wildcard that is not a whole component:
    // `a**b` is an error, `src/**/*.rs` is not.
    for component in pattern.split('/') {
        if component.contains("**") && component != "**" {
            return Err(
                "a '**' recursive wildcard must be a whole path component (for example 'src/**/*.rs')"
                    .to_string(),
            );
        }
    }
    Ok(())
}

/// Whether one entry is a glob rather than a literal path.
pub fn is_glob(entry: &str) -> bool {
    entry.chars().any(|ch| matches!(ch, '*' | '?' | '[' | '{'))
}

/// The preset path-scope module: enforced only when the preset declares a
/// read, write or deny scope. It may only narrow the baseline.
pub const PRESET_SCOPE_REGO: &str = r#"package policy.preset_scope

# rule: preset-deny-path
verdict := {"allow": false, "rule": "preset-deny-path", "reason": "the path is on the preset's deny list"} if {
    input.target.kind == "path"
    denied_path(input.target.path)
# rule: preset-read-scope
} else := {"allow": false, "rule": "preset-read-scope", "reason": "the path is outside the preset's read scope"} if {
    input.action == "read"
    input.target.kind == "path"
    data.preset_scope.read_restricted
    not read_allowed(input.target.path)
# rule: preset-write-scope
} else := {"allow": false, "rule": "preset-write-scope", "reason": "the path is outside the preset's write scope"} if {
    input.action == "write"
    data.preset_scope.write_restricted
    not write_allowed(input.target.path)
} else := {"allow": true}

denied_path(path) if {
    some root in data.preset_scope.deny_roots
    path_under(path, root)
}

denied_path(path) if {
    some pattern in data.preset_scope.deny_globs
    glob.match(pattern, ["/"], path)
}

read_allowed(path) if {
    some root in data.preset_scope.read_roots
    path_under(path, root)
}

read_allowed(path) if {
    some pattern in data.preset_scope.read_globs
    glob.match(pattern, ["/"], path)
}

write_allowed(path) if {
    some root in data.preset_scope.write_roots
    path_under(path, root)
}

write_allowed(path) if {
    some pattern in data.preset_scope.write_globs
    glob.match(pattern, ["/"], path)
}

path_under(path, root) if {
    root == "/"
    startswith(path, "/")
}

path_under(path, root) if {
    root != "/"
    root != ""
    startswith(concat("", [path, "/"]), concat("", [root, "/"]))
}
"#;

/// The preset scope module as a source.
pub fn preset_scope_source() -> PolicySource {
    PolicySource::builtin("builtin:preset-scope", PRESET_SCOPE_REGO)
}
