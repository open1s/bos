use super::*;

use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

const MAIN_THREAD_DIAGNOSTICS: u8 = 16;
const MAIN_THREAD_DOCUMENTS: u8 = 18;
const MAIN_THREAD_TEXT_EDITORS: u8 = 20;
const MAIN_THREAD_LANGUAGES: u8 = 27;
const MAIN_THREAD_WORKSPACE: u8 = 51;
const MAIN_THREAD_FILE_SYSTEM: u8 = 52;

const MAX_TEXT_FILE_BYTES: u64 = 16 * 1024 * 1024;

pub(super) struct WorkspaceState {
    documents: HashMap<String, OpenDocument>,
    editors: HashMap<u32, OpenEditor>,
    active_editor: Option<u32>,
    next_editor_id: u32,
    next_untitled: u32,
    content_providers: HashMap<u32, String>,
    user_settings: Map<String, Value>,
    workspace_settings: Map<String, Value>,
}

struct OpenDocument {
    uri: Value,
    key: String,
    lines: Vec<String>,
    eol: String,
    version: i64,
    language_id: String,
    is_dirty: bool,
    disk_path: Option<PathBuf>,
}

struct OpenEditor {
    id: u32,
    doc_key: String,
    options: Value,
    selection: Value,
}

impl WorkspaceState {
    pub(super) fn load(workspace: Option<&Path>, data_root: &Path) -> Self {
        let user_settings = read_settings_file(&data_root.join("vscode-settings.json"));
        let workspace_settings = workspace
            .map(|path| read_settings_file(&path.join(".vscode/settings.json")))
            .unwrap_or_default();
        WorkspaceState {
            documents: HashMap::new(),
            editors: HashMap::new(),
            active_editor: None,
            next_editor_id: 1,
            next_untitled: 1,
            content_providers: HashMap::new(),
            user_settings,
            workspace_settings,
        }
    }

    /// The version of an open document, if it is open.
    pub(super) fn document_version(&self, key: &str) -> Option<i64> {
        self.documents.get(key).map(|doc| doc.version)
    }

    /// The text of an open document, joined with its own line ending.
    pub(super) fn document_text(&self, key: &str) -> Option<String> {
        self.documents
            .get(key)
            .map(|doc| join_lines(&doc.lines, &doc.eol))
    }

    /// Drop one editor, returning whether it existed.
    pub(super) fn close_editor(&mut self, id: u32) -> bool {
        if self.editors.remove(&id).is_none() {
            return false;
        }
        if self.active_editor == Some(id) {
            self.active_editor = None;
        }
        true
    }

    /// Drop every editor in the single implicit editor group.
    pub(super) fn close_all_editors(&mut self) -> Vec<u32> {
        let mut ids: Vec<u32> = self.editors.keys().copied().collect();
        ids.sort_unstable();
        self.editors.clear();
        self.active_editor = None;
        ids
    }

    pub(super) fn configuration(&self, defaults: &Value) -> Value {
        let empty_model = json!({ "contents": {}, "keys": [], "overrides": [] });
        let mut default_keys = Vec::new();
        collect_leaf_keys(defaults, &mut String::new(), &mut default_keys);
        default_keys.sort();
        json!({
            "defaults": { "contents": defaults, "keys": default_keys, "overrides": [] },
            "policy": empty_model,
            "application": empty_model,
            "userLocal": settings_model(&self.user_settings),
            "userRemote": empty_model,
            "workspace": settings_model(&self.workspace_settings),
            "folders": [],
            "layout": empty_model,
            "configurationScopes": []
        })
    }
}

fn collect_leaf_keys(value: &Value, prefix: &mut String, keys: &mut Vec<String>) {
    match value.as_object() {
        Some(map) if !map.is_empty() => {
            let base = prefix.len();
            for (key, child) in map {
                if !prefix.is_empty() {
                    prefix.push('.');
                }
                prefix.push_str(key);
                collect_leaf_keys(child, prefix, keys);
                prefix.truncate(base);
            }
        }
        _ => {
            if !prefix.is_empty() {
                keys.push(prefix.clone());
            }
        }
    }
}

fn settings_model(settings: &Map<String, Value>) -> Value {
    let mut contents = Map::new();
    for (key, value) in settings {
        insert_setting(&mut contents, key, value.clone());
    }
    let mut keys: Vec<String> = settings.keys().cloned().collect();
    keys.sort();
    json!({ "contents": contents, "keys": keys, "overrides": [] })
}

fn insert_setting(root: &mut Map<String, Value>, key: &str, value: Value) {
    let mut parts = key.split('.').peekable();
    let mut current = root;
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            current.insert(part.to_string(), value);
            return;
        }
        let entry = current
            .entry(part.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        current = entry.as_object_mut().expect("inserted an object");
    }
}

fn read_settings_file(path: &Path) -> Map<String, Value> {
    let Ok(text) = fs::read_to_string(path) else {
        return Map::new();
    };
    let cleaned = strip_jsonc(&text);
    match serde_json::from_str::<Value>(&cleaned) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

fn strip_jsonc(text: &str) -> String {
    let mut without_comments = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(ch) = chars.next() {
        if in_string {
            without_comments.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => {
                in_string = true;
                without_comments.push(ch);
            }
            '/' if chars.peek() == Some(&'/') => {
                chars.next();
                for next in chars.by_ref() {
                    if next == '\n' {
                        without_comments.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '*' && chars.peek() == Some(&'/') {
                        chars.next();
                        break;
                    }
                }
            }
            _ => without_comments.push(ch),
        }
    }
    let chars: Vec<char> = without_comments.chars().collect();
    let mut out = String::with_capacity(without_comments.len());
    let mut in_string = false;
    let mut escaped = false;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            index += 1;
            continue;
        }
        if ch == ',' {
            let mut lookahead = index + 1;
            while lookahead < chars.len() && chars[lookahead].is_whitespace() {
                lookahead += 1;
            }
            if matches!(chars.get(lookahead), Some('}') | Some(']')) {
                index += 1;
                continue;
            }
        }
        out.push(ch);
        index += 1;
    }
    out
}

pub(super) fn arg_json(args: &[Arg], index: usize) -> Value {
    match args.get(index) {
        Some(Arg::Json(value)) => value.clone(),
        Some(Arg::JsonWithBuffers { json, .. }) => json.clone(),
        Some(Arg::Buffer(bytes)) => {
            Value::Array(bytes.iter().map(|byte| Value::from(*byte)).collect())
        }
        _ => Value::Null,
    }
}

pub(super) fn arg_string(args: &[Arg], index: usize) -> Option<String> {
    match args.get(index) {
        Some(Arg::Json(Value::String(text))) => Some(text.clone()),
        _ => None,
    }
}

pub(super) fn arg_number(args: &[Arg], index: usize) -> Option<f64> {
    match args.get(index) {
        Some(Arg::Json(Value::Number(number))) => number.as_f64(),
        _ => None,
    }
}

pub(super) fn rpc_error(message: impl Into<String>) -> Value {
    json!({ "code": -32603, "message": message.into() })
}

pub(super) fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

pub(super) fn supported_language_ids() -> Vec<&'static str> {
    vec![
        "plaintext",
        "bat",
        "c",
        "clojure",
        "coffeescript",
        "cpp",
        "csharp",
        "css",
        "dart",
        "diff",
        "dockerfile",
        "elixir",
        "erlang",
        "go",
        "graphql",
        "groovy",
        "html",
        "ignore",
        "ini",
        "java",
        "javascript",
        "javascriptreact",
        "json",
        "jsonc",
        "julia",
        "kotlin",
        "latex",
        "less",
        "lua",
        "makefile",
        "markdown",
        "objective-c",
        "objective-cpp",
        "perl",
        "php",
        "powershell",
        "properties",
        "python",
        "r",
        "razor",
        "ruby",
        "rust",
        "scss",
        "shellscript",
        "sql",
        "swift",
        "toml",
        "typescript",
        "typescriptreact",
        "vb",
        "vue",
        "xml",
        "yaml",
        "zig",
    ]
}

pub(super) fn language_for_path(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    let lower_name = name.to_lowercase();
    if lower_name == "dockerfile" {
        return "dockerfile".into();
    }
    if lower_name == "makefile" || lower_name == "gnumakefile" {
        return "makefile".into();
    }
    if lower_name == ".gitignore" || lower_name == ".ignore" || lower_name == ".dockerignore" {
        return "ignore".into();
    }
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_lowercase();
    let language = match extension.as_str() {
        "rs" => "rust",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "typescriptreact",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "javascriptreact",
        "json" => "json",
        "jsonc" | "json5" => "jsonc",
        "md" | "markdown" | "mdx" => "markdown",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "html" | "htm" => "html",
        "css" => "css",
        "scss" => "scss",
        "less" => "less",
        "py" | "pyi" => "python",
        "go" => "go",
        "java" => "java",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hh" | "hpp" | "hxx" => "cpp",
        "cs" => "csharp",
        "sh" | "bash" | "zsh" | "fish" => "shellscript",
        "ps1" | "psm1" => "powershell",
        "diff" | "patch" => "diff",
        "xml" | "svg" | "xsl" => "xml",
        "sql" => "sql",
        "rb" => "ruby",
        "php" => "php",
        "swift" => "swift",
        "kt" | "kts" => "kotlin",
        "lua" => "lua",
        "pl" | "pm" => "perl",
        "r" => "r",
        "tex" => "latex",
        "vue" => "vue",
        "graphql" | "gql" => "graphql",
        "zig" => "zig",
        "ini" | "cfg" | "conf" | "properties" => "ini",
        "bat" | "cmd" => "bat",
        "dockerignore" | "gitignore" => "ignore",
        _ => return "plaintext".into(),
    };
    language.into()
}

pub(super) fn uri_components(uri: &Value) -> Value {
    let scheme = uri
        .get("scheme")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_lowercase();
    let authority = uri
        .get("authority")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let path = uri
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let query = uri
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let fragment = uri
        .get("fragment")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    json!({
        "$mid": 1,
        "scheme": scheme,
        "authority": authority,
        "path": path,
        "query": query,
        "fragment": fragment
    })
}

pub(super) fn uri_key(uri: &Value) -> String {
    let components = uri_components(uri);
    format!(
        "{}://{}{}?{}#{}",
        components["scheme"].as_str().unwrap_or_default(),
        components["authority"].as_str().unwrap_or_default(),
        components["path"].as_str().unwrap_or_default(),
        components["query"].as_str().unwrap_or_default(),
        components["fragment"].as_str().unwrap_or_default()
    )
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or_default();
            if let Ok(value) = u8::from_str_radix(hex, 16) {
                out.push(value);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(super) fn path_from_uri(uri: &Value) -> Option<PathBuf> {
    let scheme = uri.get("scheme").and_then(Value::as_str)?;
    if !scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let authority = uri.get("authority").and_then(Value::as_str).unwrap_or("");
    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        return None;
    }
    let path = uri.get("path").and_then(Value::as_str)?;
    let decoded = percent_decode(path);
    #[cfg(windows)]
    {
        let trimmed = decoded.trim_start_matches('/');
        if trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':' {
            return Some(PathBuf::from(trimmed));
        }
    }
    Some(PathBuf::from(decoded))
}

/// The path a URI names, relative to the open workspace when it lies inside
/// it. Virtual schemes (`visualjj-diff`, …) keep the path they carry, which is
/// the file the comparison is about.
pub(super) fn display_path(uri: &Value, workspace: Option<&Path>) -> String {
    let canonical = canonical_uri(uri);
    let decoded = percent_decode(canonical["path"].as_str().unwrap_or_default());
    let path = PathBuf::from(&decoded);
    if let Some(root) = workspace
        && let Ok(relative) = path.strip_prefix(root)
        && !relative.as_os_str().is_empty()
    {
        return relative.to_string_lossy().replace('\\', "/");
    }
    decoded.trim_start_matches('/').to_string()
}

pub(super) fn canonical_uri(uri: &Value) -> Value {
    let mut components = uri_components(uri);
    if components["scheme"].as_str() == Some("file")
        && let Some(path) = path_from_uri(&components)
    {
        let resolved = fs::canonicalize(&path).unwrap_or(path);
        let path_text = resolved.to_string_lossy().replace('\\', "/");
        let path_text = if path_text.starts_with('/') || cfg!(windows) {
            path_text
        } else {
            format!("/{path_text}")
        };
        components["path"] = json!(path_text);
        components["authority"] = json!("");
    }
    components
}

pub(super) fn uri_for_path(path: &Path) -> Value {
    let path_text = path.to_string_lossy().replace('\\', "/");
    let path_text = if path_text.starts_with('/') || cfg!(windows) {
        path_text
    } else {
        format!("/{path_text}")
    };
    json!({
        "$mid": 1,
        "scheme": "file",
        "authority": "",
        "path": path_text,
        "query": "",
        "fragment": ""
    })
}

fn detect_eol(text: &str) -> String {
    let crlf = text.matches("\r\n").count();
    let lf = text.matches('\n').count().saturating_sub(crlf);
    if crlf > lf {
        "\r\n".into()
    } else {
        "\n".into()
    }
}

fn split_lines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                lines.push(std::mem::take(&mut current));
            }
            '\n' => lines.push(std::mem::take(&mut current)),
            _ => current.push(ch),
        }
    }
    lines.push(current);
    lines
}

fn join_lines(lines: &[String], eol: &str) -> String {
    lines.join(eol)
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn line_byte_index(line: &str, utf16_col: usize) -> Option<usize> {
    let mut units = 0;
    for (index, ch) in line.char_indices() {
        if units == utf16_col {
            return Some(index);
        }
        units += ch.len_utf16();
        if units > utf16_col {
            return None;
        }
    }
    if units == utf16_col {
        Some(line.len())
    } else {
        None
    }
}

fn range_internal(start_line: usize, start_col: usize, end_line: usize, end_col: usize) -> Value {
    json!({
        "startLineNumber": start_line + 1,
        "startColumn": start_col + 1,
        "endLineNumber": end_line + 1,
        "endColumn": end_col + 1
    })
}

fn position_from_range(
    range: &Value,
    key: &str,
    fallback_line: usize,
    fallback_col: usize,
) -> (usize, usize) {
    let line_key = format!("{key}LineNumber");
    let col_key = format!("{key}Column");
    let line = range
        .get(&line_key)
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(fallback_line);
    let col = range
        .get(&col_key)
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(fallback_col);
    (line.saturating_sub(1), col.saturating_sub(1))
}

fn document_offset(doc: &OpenDocument, line: usize, col: usize) -> usize {
    let eol_len = if doc.eol == "CRLF" { 2 } else { 1 };
    let mut offset = 0;
    for line_text in doc.lines.iter().take(line) {
        offset += utf16_len(line_text) + eol_len;
    }
    offset + col
}

fn apply_range_edit(doc: &mut OpenDocument, range: &Value, text: &str) -> Result<Value, String> {
    let (start_line, start_col) = position_from_range(range, "start", 1, 1);
    let (end_line, end_col) = position_from_range(range, "end", 1, 1);
    if start_line >= doc.lines.len() || end_line >= doc.lines.len() {
        return Err(format!(
            "range ({start_line},{start_col})-({end_line},{end_col}) is outside document"
        ));
    }
    if start_line > end_line || (start_line == end_line && start_col > end_col) {
        return Err("range start must not be after range end".into());
    }
    let start_byte = line_byte_index(&doc.lines[start_line], start_col)
        .ok_or_else(|| "start column splits a surrogate pair".to_string())?;
    let end_byte = line_byte_index(&doc.lines[end_line], end_col)
        .ok_or_else(|| "end column splits a surrogate pair".to_string())?;
    let range_offset = document_offset(doc, start_line, start_col);
    let range_length = document_offset(doc, end_line, end_col).saturating_sub(range_offset);
    let suffix = doc.lines[end_line][end_byte..].to_string();
    let prefix = doc.lines[start_line][..start_byte].to_string();
    let mut inserted = split_lines(text);
    inserted[0] = format!("{prefix}{}", inserted[0]);
    let last = inserted.len() - 1;
    inserted[last].push_str(&suffix);
    doc.lines.splice(start_line..=end_line, inserted);
    Ok(json!({
        "range": range_internal(start_line, start_col, end_line, end_col),
        "rangeOffset": range_offset,
        "rangeLength": range_length,
        "text": text
    }))
}

fn full_replace_change(doc: &OpenDocument, text: &str) -> Value {
    let last_line = doc.lines.len().saturating_sub(1);
    let last_col = utf16_len(doc.lines.last().map(String::as_str).unwrap_or_default());
    let range_offset = 0;
    let range_length = document_offset(doc, last_line, last_col);
    json!({
        "range": range_internal(0, 0, last_line, last_col),
        "rangeOffset": range_offset,
        "rangeLength": range_length,
        "text": text
    })
}

fn editor_delta_added(editor: &OpenEditor, doc: &OpenDocument) -> Value {
    let last_line = doc.lines.len().saturating_sub(1);
    let last_col = utf16_len(doc.lines.last().map(String::as_str).unwrap_or_default());
    let full_range = range_internal(0, 0, last_line, last_col);
    json!({
        "id": editor.id,
        "documentUri": doc.uri.clone(),
        "selections": [editor.selection],
        "options": {
            "tabSize": editor.options["tabSize"].as_u64().unwrap_or(4),
            "indentSize": editor.options["indentSize"].as_u64().unwrap_or(4),
            "originalIndentSize": editor.options["originalIndentSize"].as_u64().unwrap_or(4),
            "insertSpaces": editor.options["insertSpaces"].as_bool().unwrap_or(true),
            "cursorStyle": 1,
            "lineNumbers": 1
        },
        "visibleRanges": [full_range],
        "editorPosition": 0
    })
}

impl Session {
    pub(super) fn configuration_data(&self) -> Value {
        self.workspace_state.configuration(&self.defaults)
    }

    pub(super) fn handle_workspace_rpc(
        &mut self,
        rpc_id: u8,
        method: &str,
        args: &[Arg],
    ) -> Option<Result<Reply, Value>> {
        let outcome = match rpc_id {
            MAIN_THREAD_DOCUMENTS => self.handle_documents(method, args),
            19 => self.handle_content_providers(method, args),
            MAIN_THREAD_TEXT_EDITORS => self.handle_text_editors(method, args),
            MAIN_THREAD_LANGUAGES => self.handle_languages(method, args),
            MAIN_THREAD_DIAGNOSTICS => self.handle_diagnostics(method),
            PROXY_MAIN_THREAD_CONFIGURATION => self.handle_configuration(method, args),
            MAIN_THREAD_WORKSPACE => self.handle_workspace(method, args),
            MAIN_THREAD_FILE_SYSTEM => self.handle_file_system(method, args),
            _ => return None,
        };
        Some(outcome)
    }

    pub(super) fn documents_delta(&mut self, delta: Value) {
        self.notify(
            "ExtHostDocumentsAndEditors",
            "$acceptDocumentsAndEditorsDelta",
            vec![delta],
        );
    }

    fn notify_model_changed(
        &mut self,
        uri: Value,
        version: i64,
        eol: String,
        changes: Vec<Value>,
        dirty: bool,
    ) {
        self.notify(
            "ExtHostDocuments",
            "$acceptModelChanged",
            vec![
                uri,
                json!({
                    "versionId": version,
                    "eol": eol,
                    "changes": changes,
                    "isUndoing": false,
                    "isRedoing": false
                }),
                json!(dirty),
            ],
        );
    }

    fn open_document_from_disk(&mut self, path: &Path, uri: Value) -> Result<String, String> {
        let metadata = fs::metadata(path)
            .map_err(|error| format!("unable to open {}: {error}", path.display()))?;
        if metadata.len() > MAX_TEXT_FILE_BYTES {
            return Err(format!(
                "{} is too large to open as a text document",
                path.display()
            ));
        }
        let bytes = fs::read(path)
            .map_err(|error| format!("unable to read {}: {error}", path.display()))?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text).to_string();
        let eol = detect_eol(&text);
        let lines = split_lines(&text);
        let language_id = language_for_path(path);
        let key = uri_key(&uri);
        self.workspace_state.documents.insert(
            key.clone(),
            OpenDocument {
                uri: uri.clone(),
                key: key.clone(),
                lines,
                eol,
                version: 1,
                language_id,
                is_dirty: false,
                disk_path: Some(path.to_path_buf()),
            },
        );
        Ok(key)
    }

    pub(super) fn open_document(&mut self, uri: &Value) -> Result<String, Value> {
        let canonical = canonical_uri(uri);
        let key = uri_key(&canonical);
        if self.workspace_state.documents.contains_key(&key) {
            return Ok(key);
        }
        let scheme = canonical["scheme"].as_str().unwrap_or_default().to_string();
        if scheme == "file" {
            let path = path_from_uri(&canonical)
                .ok_or_else(|| rpc_error("file URI has no usable path"))?;
            let opened_key = self
                .open_document_from_disk(&path, canonical.clone())
                .map_err(rpc_error)?;
            let document_data = {
                let doc = self
                    .workspace_state
                    .documents
                    .get(&opened_key)
                    .ok_or_else(|| rpc_error("document vanished after opening"))?;
                json!({
                    "uri": doc.uri.clone(),
                    "lines": doc.lines.clone(),
                    "EOL": doc.eol.clone(),
                    "languageId": doc.language_id.clone(),
                    "versionId": doc.version,
                    "isDirty": doc.is_dirty,
                    "isUntitled": false,
                    "encoding": "utf8"
                })
            };
            self.documents_delta(json!({
                "addedDocuments": [document_data],
                "removedDocuments": [],
                "addedEditors": [],
                "removedEditors": [],
                "newActiveEditor": Value::Null
            }));
            return Ok(opened_key);
        }
        let content = if scheme == "untitled" {
            String::new()
        } else {
            self.provide_virtual_document(&scheme, &canonical)?
        };
        let eol = detect_eol(&content);
        let lines = split_lines(&content);
        let language_id = if scheme == "untitled" {
            "plaintext".to_string()
        } else {
            language_for_path(Path::new(canonical["path"].as_str().unwrap_or_default()))
        };
        self.workspace_state.documents.insert(
            key.clone(),
            OpenDocument {
                uri: canonical.clone(),
                key: key.clone(),
                lines: lines.clone(),
                eol: eol.clone(),
                version: 1,
                language_id: language_id.clone(),
                is_dirty: false,
                disk_path: None,
            },
        );
        self.documents_delta(json!({
            "addedDocuments": [{
                "uri": canonical.clone(),
                "lines": lines,
                "EOL": eol,
                "languageId": language_id,
                "versionId": 1,
                "isDirty": false,
                "isUntitled": scheme == "untitled",
                "encoding": "utf8"
            }],
            "removedDocuments": [],
            "addedEditors": [],
            "removedEditors": [],
            "newActiveEditor": Value::Null
        }));
        Ok(key)
    }

    fn provide_virtual_document(&mut self, scheme: &str, uri: &Value) -> Result<String, Value> {
        let handle = self
            .workspace_state
            .content_providers
            .iter()
            .find(|(_, registered)| registered.as_str() == scheme)
            .map(|(handle, _)| *handle)
            .ok_or_else(|| {
                rpc_error(format!(
                    "no text document content provider registered for scheme '{scheme}'"
                ))
            })?;
        let reply = self
            .call(
                "ExtHostDocumentContentProviders",
                "$provideTextDocumentContent",
                vec![Arg::Json(json!(handle)), Arg::Json(uri.clone())],
                Duration::from_secs(10),
            )
            .map_err(rpc_error)?;
        match reply {
            Reply::Json(Value::String(text)) => Ok(text),
            _ => Ok(String::new()),
        }
    }

    pub(super) fn apply_edits_to_document(
        &mut self,
        key: &str,
        version_id: i64,
        edits: Vec<Value>,
        options: &Value,
    ) -> Result<bool, Value> {
        let mut entries: Vec<(usize, usize, usize, Value)> = Vec::new();
        for (index, edit) in edits.iter().enumerate() {
            let range = edit.get("range").cloned().unwrap_or(Value::Null);
            let (start_line, start_col) = position_from_range(&range, "start", 1, 1);
            entries.push((start_line, start_col, index, edit.clone()));
        }
        entries.sort_by_key(|entry| std::cmp::Reverse((entry.0, entry.1)));
        let mut changes = Vec::new();
        {
            let Some(doc) = self.workspace_state.documents.get_mut(key) else {
                return Ok(false);
            };
            if doc.version != version_id {
                return Ok(false);
            }
            for (_, _, _, edit) in &entries {
                let range = edit.get("range").cloned().unwrap_or(Value::Null);
                let text = edit.get("text").and_then(Value::as_str).unwrap_or_default();
                match apply_range_edit(doc, &range, text) {
                    Ok(change) => changes.push(change),
                    Err(error) => {
                        push_log(
                            &self.log,
                            format!("applyEdits failed for {}: {error}", doc.key),
                        );
                        return Ok(false);
                    }
                }
            }
            doc.version += 1;
            doc.is_dirty = true;
            match options.get("setEndOfLine") {
                Some(Value::Number(value)) => {
                    doc.eol = if value.as_i64() == Some(1) {
                        "\r\n".into()
                    } else {
                        "\n".into()
                    };
                }
                Some(Value::String(value)) if !value.is_empty() => {
                    doc.eol = if value == "\r\n" {
                        "\r\n".into()
                    } else {
                        "\n".into()
                    };
                }
                _ => {}
            }
        }
        let (uri, version, eol, dirty) = {
            let doc = self.workspace_state.documents.get(key).expect("doc exists");
            (doc.uri.clone(), doc.version, doc.eol.clone(), doc.is_dirty)
        };
        self.notify_model_changed(uri, version, eol, changes, dirty);
        Ok(true)
    }

    fn handle_documents(&mut self, method: &str, args: &[Arg]) -> Result<Reply, Value> {
        match method {
            "$tryOpenDocument" => {
                let uri = arg_json(args, 0);
                let key = self.open_document(&uri)?;
                let document_uri = self
                    .workspace_state
                    .documents
                    .get(&key)
                    .map(|doc| doc.uri.clone())
                    .unwrap_or_else(|| canonical_uri(&uri));
                Ok(Reply::Json(document_uri))
            }
            "$tryCreateDocument" => {
                let options = arg_json(args, 0);
                let number = self.workspace_state.next_untitled;
                self.workspace_state.next_untitled += 1;
                let uri = json!({
                    "$mid": 1,
                    "scheme": "untitled",
                    "authority": "",
                    "path": format!("Untitled-{number}"),
                    "query": "",
                    "fragment": ""
                });
                let content = options
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let language_id = options
                    .get("language")
                    .and_then(Value::as_str)
                    .unwrap_or("plaintext")
                    .to_string();
                let eol = detect_eol(&content);
                let lines = split_lines(&content);
                let key = uri_key(&uri);
                self.workspace_state.documents.insert(
                    key.clone(),
                    OpenDocument {
                        uri: uri.clone(),
                        key,
                        lines: lines.clone(),
                        eol: eol.clone(),
                        version: 1,
                        language_id: language_id.clone(),
                        is_dirty: false,
                        disk_path: None,
                    },
                );
                self.documents_delta(json!({
                    "addedDocuments": [{
                        "uri": uri.clone(),
                        "lines": lines,
                        "EOL": eol,
                        "languageId": language_id,
                        "versionId": 1,
                        "isDirty": false,
                        "isUntitled": true,
                        "encoding": "utf8"
                    }],
                    "removedDocuments": [],
                    "addedEditors": [],
                    "removedEditors": [],
                    "newActiveEditor": Value::Null
                }));
                Ok(Reply::Json(uri))
            }
            "$trySaveDocument" => {
                let uri = canonical_uri(&arg_json(args, 0));
                let key = uri_key(&uri);
                let saved = {
                    let Some(doc) = self.workspace_state.documents.get_mut(&key) else {
                        return Err(rpc_error("cannot save an unknown document"));
                    };
                    if let Some(path) = &doc.disk_path {
                        let text = join_lines(&doc.lines, &doc.eol);
                        fs::write(path, text.as_bytes()).map_err(|error| {
                            rpc_error(format!("unable to save {}: {error}", path.display()))
                        })?;
                        doc.is_dirty = false;
                        Some(doc.uri.clone())
                    } else {
                        None
                    }
                };
                if let Some(uri) = saved {
                    self.notify("ExtHostDocuments", "$acceptModelSaved", vec![uri]);
                    Ok(Reply::Json(json!(true)))
                } else {
                    Ok(Reply::Json(json!(false)))
                }
            }
            "$trySave" => {
                let uri = canonical_uri(&arg_json(args, 0));
                let key = uri_key(&uri);
                match self.workspace_state.documents.get(&key) {
                    Some(doc) if doc.disk_path.is_some() => Ok(Reply::Json(json!(true))),
                    _ => Ok(Reply::Json(json!(false))),
                }
            }
            "$trySaveAs" => Ok(Reply::Json(json!(false))),
            "$trySetAcceptDirtyState" => Ok(Reply::Empty),
            _ => self.unanswered(MAIN_THREAD_DOCUMENTS, method),
        }
    }

    fn handle_content_providers(&mut self, method: &str, args: &[Arg]) -> Result<Reply, Value> {
        match method {
            "$registerTextContentProvider" => {
                let handle = arg_number(args, 0).unwrap_or(0.0) as u32;
                let scheme = arg_string(args, 1).unwrap_or_default();
                self.workspace_state
                    .content_providers
                    .insert(handle, scheme);
                Ok(Reply::Empty)
            }
            "$unregisterTextContentProvider" => {
                let handle = arg_number(args, 0).unwrap_or(0.0) as u32;
                self.workspace_state.content_providers.remove(&handle);
                Ok(Reply::Empty)
            }
            "$onVirtualDocumentChange" => {
                let uri = arg_json(args, 0);
                let value = arg_json(args, 1)
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_default();
                let normalized = value.replace("\r\n", "\n").replace('\r', "\n");
                let key = uri_key(&uri_components(&uri));
                let mut payload = None;
                if let Some(doc) = self.workspace_state.documents.get_mut(&key) {
                    let change = full_replace_change(doc, &normalized);
                    let eol = detect_eol(&value);
                    doc.lines = normalized.split('\n').map(str::to_owned).collect();
                    doc.eol = eol.clone();
                    doc.version += 1;
                    payload = Some((doc.uri.clone(), doc.version, eol, doc.is_dirty, change));
                }
                if let Some((uri, version, eol, dirty, change)) = payload {
                    self.notify_model_changed(uri, version, eol, vec![change], dirty);
                }
                Ok(Reply::Empty)
            }
            _ => self.unanswered(19, method),
        }
    }

    fn handle_text_editors(&mut self, method: &str, args: &[Arg]) -> Result<Reply, Value> {
        match method {
            "$tryApplyEdits" => {
                let id = arg_number(args, 0).unwrap_or(0.0) as u32;
                let Some(key) = self
                    .workspace_state
                    .editors
                    .get(&id)
                    .map(|editor| editor.doc_key.clone())
                else {
                    return Ok(Reply::Json(json!(false)));
                };
                let version_id = arg_number(args, 1).unwrap_or(0.0) as i64;
                let edits = arg_json(args, 2);
                let edits: Vec<Value> = edits.as_array().cloned().unwrap_or_default();
                let options = arg_json(args, 3);
                let applied = self.apply_edits_to_document(&key, version_id, edits, &options)?;
                Ok(Reply::Json(json!(applied)))
            }
            "$getDiffInformation" => Ok(Reply::Json(Value::Null)),
            "$tryShowTextDocument" => {
                let uri = arg_json(args, 0);
                let options = arg_json(args, 1);
                let key = self.open_document(&uri)?;
                self.queue_editor_open(&uri);
                let number = self.workspace_state.next_editor_id;
                self.workspace_state.next_editor_id += 1;
                let selection = if let Some(range) = options.get("selection") {
                    let (start_line, start_col) = position_from_range(range, "start", 1, 1);
                    let (end_line, end_col) = position_from_range(range, "end", 1, 1);
                    json!({
                        "selectionStartLineNumber": start_line + 1,
                        "selectionStartColumn": start_col + 1,
                        "positionLineNumber": end_line + 1,
                        "positionColumn": end_col + 1
                    })
                } else {
                    json!({
                        "selectionStartLineNumber": 1,
                        "selectionStartColumn": 1,
                        "positionLineNumber": 1,
                        "positionColumn": 1
                    })
                };
                let editor = OpenEditor {
                    id: number,
                    doc_key: key.clone(),
                    options: options.clone(),
                    selection: selection.clone(),
                };
                let added = {
                    let doc = self
                        .workspace_state
                        .documents
                        .get(&key)
                        .ok_or_else(|| rpc_error("document missing for editor"))?;
                    editor_delta_added(&editor, doc)
                };
                self.workspace_state.active_editor = Some(number);
                self.workspace_state.editors.insert(number, editor);
                let delta = json!({
                    "addedEditors": [added],
                    "removedEditors": [],
                    "newActiveEditor": number
                });
                self.documents_delta(delta);
                Ok(Reply::Json(json!(number)))
            }
            "$tryShowEditor" => {
                let id = arg_number(args, 0).unwrap_or(0.0) as u32;
                if self.workspace_state.editors.contains_key(&id) {
                    self.workspace_state.active_editor = Some(id);
                    self.documents_delta(json!({
                        "newActiveEditor": id
                    }));
                }
                Ok(Reply::Empty)
            }
            "$tryHideEditor" => {
                let id = arg_number(args, 0).unwrap_or(0.0) as u32;
                if self.workspace_state.editors.remove(&id).is_some() {
                    if self.workspace_state.active_editor == Some(id) {
                        self.workspace_state.active_editor = None;
                    }
                    self.documents_delta(json!({
                        "removedEditors": [id],
                        "newActiveEditor": Value::Null
                    }));
                }
                Ok(Reply::Empty)
            }
            "$trySetSelections" => {
                let id = arg_number(args, 0).unwrap_or(0.0) as u32;
                let selections = arg_json(args, 1);
                let first = selections
                    .as_array()
                    .and_then(|items| items.first())
                    .cloned();
                if let Some(editor) = self.workspace_state.editors.get_mut(&id)
                    && let Some(first) = first
                {
                    editor.selection = first;
                }
                Ok(Reply::Empty)
            }
            "$trySetOptions" => {
                let id = arg_number(args, 0).unwrap_or(0.0) as u32;
                let options = arg_json(args, 1);
                if let Some(editor) = self.workspace_state.editors.get_mut(&id) {
                    editor.options = options;
                }
                Ok(Reply::Empty)
            }
            "$tryRevealRange" => Ok(Reply::Empty),
            "$trySetDecorations" => Ok(Reply::Empty),
            "$trySetDecorationsFast" => Ok(Reply::Empty),
            "$tryInsertSnippet" => Ok(Reply::Empty),
            _ => self.unanswered(MAIN_THREAD_TEXT_EDITORS, method),
        }
    }

    fn handle_languages(&mut self, method: &str, args: &[Arg]) -> Result<Reply, Value> {
        match method {
            "$getLanguages" => Ok(Reply::Json(json!(supported_language_ids()))),
            "$changeLanguage" => {
                let uri = canonical_uri(&arg_json(args, 0));
                let language_id = arg_string(args, 1)
                    .or_else(|| arg_json(args, 1).as_str().map(str::to_owned))
                    .unwrap_or_else(|| "plaintext".into());
                let key = uri_key(&uri);
                if let Some(doc) = self.workspace_state.documents.get_mut(&key) {
                    doc.language_id = language_id.clone();
                    let doc_uri = doc.uri.clone();
                    self.notify(
                        "ExtHostDocuments",
                        "$acceptModelLanguageChanged",
                        vec![doc_uri, json!(language_id)],
                    );
                }
                Ok(Reply::Empty)
            }
            "$setLanguageStatus" => {
                let item = arg_json(args, 1);
                push_log(
                    &self.log,
                    format!(
                        "language status '{}' set to {:?}; no status bar exists to show it",
                        item["id"].as_str().unwrap_or_default(),
                        item["label"].as_str().unwrap_or_default()
                    ),
                );
                Ok(Reply::Empty)
            }
            "$tokensAtPosition" | "$computeFullSyntaxHighlighting" => Ok(Reply::Json(Value::Null)),
            _ => self.unanswered(MAIN_THREAD_LANGUAGES, method),
        }
    }

    /// Diagnostics have no UI here, so publishing them is only recorded.
    fn handle_diagnostics(&mut self, method: &str) -> Result<Reply, Value> {
        match method {
            "$changeMany" => Ok(Reply::Empty),
            "$clear" => Ok(Reply::Empty),
            _ => self.unanswered(MAIN_THREAD_DIAGNOSTICS, method),
        }
    }

    fn handle_configuration(&mut self, method: &str, args: &[Arg]) -> Result<Reply, Value> {
        match method {
            "$updateConfigurationOption" => {
                let target = arg_number(args, 0).unwrap_or(2.0) as i64;
                let key = arg_string(args, 1).unwrap_or_default();
                let value = arg_json(args, 2);
                self.update_configuration_value(target, &key, value)?;
                Ok(Reply::Empty)
            }
            "$removeConfigurationOption" => {
                let target = arg_number(args, 0).unwrap_or(2.0) as i64;
                let key = arg_string(args, 1).unwrap_or_default();
                self.update_configuration_value(target, &key, Value::Null)?;
                Ok(Reply::Empty)
            }
            _ => self.unanswered(PROXY_MAIN_THREAD_CONFIGURATION, method),
        }
    }

    fn update_configuration_value(
        &mut self,
        target: i64,
        key: &str,
        value: Value,
    ) -> Result<(), Value> {
        if key.is_empty() {
            return Ok(());
        }
        let use_workspace = matches!(target, 5 | 6) && self.workspace.is_some();
        if use_workspace {
            if value.is_null() {
                self.workspace_state.workspace_settings.remove(key);
            } else {
                self.workspace_state
                    .workspace_settings
                    .insert(key.to_string(), value);
            }
            push_log(
                &self.log,
                format!("workspace setting '{key}' updated in memory"),
            );
        } else {
            if value.is_null() {
                self.workspace_state.user_settings.remove(key);
            } else {
                self.workspace_state
                    .user_settings
                    .insert(key.to_string(), value);
            }
            let path = self.data_root.join("vscode-settings.json");
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let text = serde_json::to_string_pretty(&Value::Object(
                self.workspace_state.user_settings.clone(),
            ))
            .unwrap_or_else(|_| "{}".into());
            if let Err(error) = fs::write(&path, text) {
                push_log(
                    &self.log,
                    format!("unable to persist settings to {}: {error}", path.display()),
                );
            }
        }
        let data = self.configuration_data();
        self.notify(
            "ExtHostConfiguration",
            "$acceptConfigurationChanged",
            vec![data, json!({ "keys": [key], "overrides": [] })],
        );
        Ok(())
    }

    fn handle_workspace(&mut self, method: &str, args: &[Arg]) -> Result<Reply, Value> {
        match method {
            "$startFileSearch" => {
                let folder = arg_json(args, 0);
                let options = arg_json(args, 1);
                let root = path_from_uri(&folder)
                    .or_else(|| self.workspace.clone())
                    .ok_or_else(|| rpc_error("no workspace folder is open"))?;
                let uris = search_files(&root, &options)?;
                Ok(Reply::Json(json!(uris)))
            }
            "$saveAll" => self.save_all_documents(),
            "$save" => {
                let uri = canonical_uri(&arg_json(args, 0));
                let options = arg_json(args, 1);
                if options["saveAs"].as_bool() == Some(true) {
                    return Ok(Reply::Json(Value::Null));
                }
                let key = uri_key(&uri);
                self.save_document(&key)?;
                Ok(Reply::Json(uri))
            }
            "$getWorkspaceFolderLocations" => {
                let folders: Vec<Value> = self
                    .workspace
                    .as_ref()
                    .map(|path| {
                        vec![json!({
                            "folder": file_uri(path),
                            "locations": []
                        })]
                    })
                    .unwrap_or_default();
                Ok(Reply::Json(json!(folders)))
            }
            "$checkExists" => {
                let folders = arg_json(args, 0);
                let includes = arg_json(args, 1);
                let mut patterns: Vec<String> = includes
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                patterns.retain(|pattern| !pattern.is_empty());
                for folder in folders.as_array().into_iter().flatten() {
                    let Some(root) = path_from_uri(&canonical_uri(folder)) else {
                        continue;
                    };
                    if let Some(pattern) = workspace_contains_file(&root, &patterns) {
                        return Ok(Reply::Json(json!(format!("workspaceContains:{pattern}"))));
                    }
                }
                Ok(Reply::Json(Value::Null))
            }
            "$isResourceTrusted" => Ok(Reply::Json(json!(true))),
            "$requestResourceTrust" | "$requestWorkspaceTrust" => Ok(Reply::Json(json!(true))),
            "$loadCertificates" => Ok(Reply::Json(json!([]))),
            "$lookupAuthorization" | "$lookupKerberosAuthorization" | "$resolveProxy" => {
                Ok(Reply::Json(Value::Null))
            }
            "$resolveEncoding" | "$resolveDecoding" => {
                let options = arg_json(args, 1);
                let encoding = options["preferredEncoding"]
                    .as_str()
                    .unwrap_or("utf8")
                    .to_string();
                Ok(Reply::Json(
                    json!({ "encoding": encoding, "addBOM": false }),
                ))
            }
            "$validateDetectedEncoding" => Ok(Reply::Json(arg_json(args, 1))),
            "$updateWorkspaceFolders" => {
                push_log(
                    &self.log,
                    format!(
                        "{} asked to change workspace folders; this runtime serves a fixed root",
                        arg_string(args, 0).unwrap_or_default()
                    ),
                );
                Err(rpc_error(
                    "this runtime serves a fixed workspace root: changing folders is not supported",
                ))
            }
            "$startTextSearch" => self.start_text_search(args),
            _ => self.unanswered(MAIN_THREAD_WORKSPACE, method),
        }
    }

    /// Write every dirty document that backs a real file.
    pub(super) fn save_all_documents(&mut self) -> Result<Reply, Value> {
        let keys: Vec<String> = self
            .workspace_state
            .documents
            .iter()
            .filter(|(_, doc)| doc.is_dirty && doc.disk_path.is_some())
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            let saved = {
                let Some(doc) = self.workspace_state.documents.get_mut(&key) else {
                    continue;
                };
                let Some(path) = &doc.disk_path else {
                    continue;
                };
                let text = join_lines(&doc.lines, &doc.eol);
                if fs::write(path, text.as_bytes()).is_err() {
                    continue;
                }
                doc.is_dirty = false;
                doc.uri.clone()
            };
            self.notify("ExtHostDocuments", "$acceptModelSaved", vec![saved]);
        }
        Ok(Reply::Json(json!(true)))
    }

    /// Answer `workspace.findTextInFiles` from the local filesystem.
    ///
    /// The extension host delegates text search to the workbench unless a
    /// search provider is registered, so this runtime is the search engine.
    /// Results are streamed back through `ExtHostSearch.$handleTextSearchResult`
    /// one file at a time, matching the shape VS Code's preview expects.
    fn start_text_search(&mut self, args: &[Arg]) -> Result<Reply, Value> {
        let query = arg_json(args, 0);
        let folder = canonical_uri(&arg_json(args, 1));
        let options = arg_json(args, 2);
        let request_id = arg_json(args, 3);
        let Some(root) = path_from_uri(&folder)
            .filter(|path| path.is_dir())
            .or_else(|| self.workspace.clone())
        else {
            return Err(rpc_error("no workspace folder is open"));
        };
        let pattern = query["pattern"].as_str().unwrap_or_default();
        if pattern.is_empty() {
            return Ok(Reply::Json(json!({ "limitHit": false })));
        }
        let matcher = TextMatcher::new(pattern, &query)?;
        let max_results = options["maxResults"]
            .as_u64()
            .map_or(DEFAULT_TEXT_SEARCH_LIMIT, |limit| limit as usize);
        let chars_per_line = options["previewOptions"]["charsPerLine"]
            .as_u64()
            .map_or(DEFAULT_PREVIEW_CHARS, |budget| budget as usize);
        let mut remaining = max_results.max(1);
        for uri in search_files(&root, &options)? {
            if remaining == 0 {
                break;
            }
            let Some(path) = path_from_uri(&uri) else {
                continue;
            };
            let Ok(metadata) = fs::metadata(&path) else {
                continue;
            };
            if metadata.len() > MAX_TEXT_FILE_BYTES {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(text) = String::from_utf8(bytes) else {
                continue;
            };
            let results = matcher.matches(&text, chars_per_line, remaining);
            if results.is_empty() {
                continue;
            }
            remaining -= results.len().min(remaining);
            self.notify(
                "ExtHostSearch",
                "$handleTextSearchResult",
                vec![
                    json!({ "resource": uri, "results": results }),
                    request_id.clone(),
                ],
            );
        }
        Ok(Reply::Json(json!({ "limitHit": remaining == 0 })))
    }

    /// Flush one open document to its file, reporting whether it was written.
    pub(super) fn save_document(&mut self, key: &str) -> Result<bool, Value> {
        let saved = {
            let Some(doc) = self.workspace_state.documents.get_mut(key) else {
                return Ok(false);
            };
            let Some(path) = doc.disk_path.clone() else {
                return Ok(false);
            };
            let text = join_lines(&doc.lines, &doc.eol);
            fs::write(&path, text.as_bytes()).map_err(|error| {
                rpc_error(format!("unable to save {}: {error}", path.display()))
            })?;
            doc.is_dirty = false;
            doc.uri.clone()
        };
        self.notify("ExtHostDocuments", "$acceptModelSaved", vec![saved]);
        Ok(true)
    }

    fn handle_file_system(&mut self, method: &str, args: &[Arg]) -> Result<Reply, Value> {
        match method {
            "$stat" => {
                let uri = arg_json(args, 0);
                let path =
                    path_from_uri(&uri).ok_or_else(|| rpc_error("stat only supports file URIs"))?;
                let metadata = fs::metadata(&path).map_err(|error| {
                    rpc_error(format!("unable to stat {}: {error}", path.display()))
                })?;
                let modified = metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map(|duration| duration.as_millis() as u64)
                    .unwrap_or_else(now_millis);
                let created = metadata
                    .created()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map(|duration| duration.as_millis() as u64)
                    .unwrap_or(modified);
                let kind = if metadata.is_dir() {
                    2
                } else if metadata.is_file() {
                    1
                } else {
                    0
                };
                Ok(Reply::Json(json!({
                    "type": kind,
                    "ctime": created,
                    "mtime": modified,
                    "size": metadata.len()
                })))
            }
            "$readdir" => {
                let uri = arg_json(args, 0);
                let path = path_from_uri(&uri)
                    .ok_or_else(|| rpc_error("readdir only supports file URIs"))?;
                let entries = fs::read_dir(&path).map_err(|error| {
                    rpc_error(format!(
                        "unable to read directory {}: {error}",
                        path.display()
                    ))
                })?;
                let mut items: Vec<(String, u64)> = Vec::new();
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let metadata = match entry.metadata() {
                        Ok(metadata) => metadata,
                        Err(_) => continue,
                    };
                    let kind = if metadata.is_dir() {
                        2
                    } else if metadata.is_file() {
                        1
                    } else {
                        64
                    };
                    items.push((name, kind));
                }
                items.sort_by(|a, b| a.0.cmp(&b.0));
                let result: Vec<Value> = items
                    .into_iter()
                    .map(|(name, kind)| json!([name, kind]))
                    .collect();
                Ok(Reply::Json(Value::Array(result)))
            }
            "$readFile" => {
                let uri = arg_json(args, 0);
                let path = path_from_uri(&uri)
                    .ok_or_else(|| rpc_error("readFile only supports file URIs"))?;
                let metadata = fs::metadata(&path).map_err(|error| {
                    rpc_error(format!("unable to read {}: {error}", path.display()))
                })?;
                if metadata.is_dir() {
                    return Err(rpc_error(format!("{} is a directory", path.display())));
                }
                if metadata.len() > MAX_TEXT_FILE_BYTES {
                    return Err(rpc_error(format!(
                        "{} is larger than the supported read limit",
                        path.display()
                    )));
                }
                let bytes = fs::read(&path).map_err(|error| {
                    rpc_error(format!("unable to read {}: {error}", path.display()))
                })?;
                Ok(Reply::Buffer(bytes))
            }
            "$writeFile" => {
                let uri = arg_json(args, 0);
                let path = path_from_uri(&uri)
                    .ok_or_else(|| rpc_error("writeFile only supports file URIs"))?;
                let bytes = match args.get(1) {
                    Some(Arg::Buffer(bytes)) => bytes.clone(),
                    Some(Arg::Json(Value::Array(items))) => items
                        .iter()
                        .filter_map(Value::as_u64)
                        .map(|value| value as u8)
                        .collect(),
                    Some(Arg::Json(Value::String(text))) => text.as_bytes().to_vec(),
                    _ => Vec::new(),
                };
                fs::write(&path, bytes).map_err(|error| {
                    rpc_error(format!("unable to write {}: {error}", path.display()))
                })?;
                Ok(Reply::Empty)
            }
            "$delete" => {
                let uri = arg_json(args, 0);
                let options = arg_json(args, 1);
                let path = path_from_uri(&uri)
                    .ok_or_else(|| rpc_error("delete only supports file URIs"))?;
                let metadata = fs::metadata(&path).map_err(|error| {
                    rpc_error(format!("unable to delete {}: {error}", path.display()))
                })?;
                let recursive = options["recursive"].as_bool().unwrap_or(false);
                let result = if metadata.is_dir() {
                    if recursive {
                        fs::remove_dir_all(&path)
                    } else {
                        fs::remove_dir(&path)
                    }
                } else {
                    fs::remove_file(&path)
                };
                result.map_err(|error| {
                    rpc_error(format!("unable to delete {}: {error}", path.display()))
                })?;
                Ok(Reply::Empty)
            }
            "$rename" => {
                let source_uri = arg_json(args, 0);
                let target_uri = arg_json(args, 1);
                let options = arg_json(args, 2);
                let source = path_from_uri(&source_uri)
                    .ok_or_else(|| rpc_error("rename only supports file URIs"))?;
                let target = path_from_uri(&target_uri)
                    .ok_or_else(|| rpc_error("rename only supports file URIs"))?;
                let overwrite = options["overwrite"].as_bool().unwrap_or(false);
                if target.exists() && !overwrite {
                    return Err(rpc_error(format!(
                        "destination {} already exists",
                        target.display()
                    )));
                }
                fs::rename(&source, &target).map_err(|error| {
                    rpc_error(format!(
                        "unable to rename {} to {}: {error}",
                        source.display(),
                        target.display()
                    ))
                })?;
                Ok(Reply::Empty)
            }
            "$copy" => {
                let source_uri = arg_json(args, 0);
                let target_uri = arg_json(args, 1);
                let options = arg_json(args, 2);
                let source = path_from_uri(&source_uri)
                    .ok_or_else(|| rpc_error("copy only supports file URIs"))?;
                let target = path_from_uri(&target_uri)
                    .ok_or_else(|| rpc_error("copy only supports file URIs"))?;
                let overwrite = options["overwrite"].as_bool().unwrap_or(false);
                if target.exists() && !overwrite {
                    return Err(rpc_error(format!(
                        "destination {} already exists",
                        target.display()
                    )));
                }
                copy_path(&source, &target).map_err(rpc_error)?;
                Ok(Reply::Empty)
            }
            "$mkdir" => {
                let uri = arg_json(args, 0);
                let path = path_from_uri(&uri)
                    .ok_or_else(|| rpc_error("mkdir only supports file URIs"))?;
                fs::create_dir_all(&path).map_err(|error| {
                    rpc_error(format!("unable to create {}: {error}", path.display()))
                })?;
                Ok(Reply::Empty)
            }
            "$ensureActivation" | "$registerFileSystemProvider" => Ok(Reply::Empty),
            _ => self.unanswered(MAIN_THREAD_FILE_SYSTEM, method),
        }
    }
}

fn copy_path(source: &Path, target: &Path) -> Result<(), String> {
    let metadata = fs::metadata(source)
        .map_err(|error| format!("unable to copy {}: {error}", source.display()))?;
    if metadata.is_dir() {
        fs::create_dir_all(target)
            .map_err(|error| format!("unable to create {}: {error}", target.display()))?;
        for entry in fs::read_dir(source)
            .map_err(|error| format!("unable to read {}: {error}", source.display()))?
        {
            let entry =
                entry.map_err(|error| format!("unable to copy {}: {error}", source.display()))?;
            copy_path(&entry.path(), &target.join(entry.file_name()))?;
        }
    } else {
        fs::copy(source, target).map_err(|error| {
            format!(
                "unable to copy {} to {}: {error}",
                source.display(),
                target.display()
            )
        })?;
    }
    Ok(())
}

const DEFAULT_TEXT_SEARCH_LIMIT: usize = 10_000;
const DEFAULT_PREVIEW_CHARS: usize = 10_000;

/// Compiles the `findTextInFiles` query once and reports UTF-16 ranges.
struct TextMatcher {
    regex: regex::Regex,
    whole_word: bool,
}

impl TextMatcher {
    fn new(pattern: &str, query: &Value) -> Result<Self, Value> {
        let literal = !query["isRegExp"].as_bool().unwrap_or(false);
        let source = if literal {
            regex::escape(pattern)
        } else {
            pattern.to_string()
        };
        let mut builder = regex::RegexBuilder::new(&source);
        builder.case_insensitive(query["isCaseSensitive"].as_bool() == Some(false));
        let regex = builder
            .build()
            .map_err(|error| rpc_error(format!("invalid search pattern '{pattern}': {error}")))?;
        Ok(Self {
            regex,
            whole_word: query["isWordMatch"].as_bool().unwrap_or(false),
        })
    }

    /// Collect at most `limit` matches from one file, grouped per line.
    fn matches(&self, text: &str, chars_per_line: usize, limit: usize) -> Vec<Value> {
        let mut results = Vec::new();
        for (index, line) in text.split('\n').enumerate() {
            if results.len() >= limit {
                break;
            }
            let line = line.strip_suffix('\r').unwrap_or(line);
            let mut window: Option<(String, usize)> = None;
            let mut locations = Vec::new();
            for found in self.regex.find_iter(line) {
                if !self.is_whole_word(line, found.start(), found.end()) {
                    continue;
                }
                if window.is_none() {
                    window = Some(line_window(line, found.start(), chars_per_line));
                }
                let (preview, offset) = window.clone().expect("window was just filled");
                let start = utf16_column(line, found.start());
                let end = utf16_column(line, found.end());
                let width = preview.encode_utf16().count();
                // Columns are 1-based and the end is exclusive, so a preview
                // that starts at `offset` (also 1-based) covers up to
                // `offset + width` inclusive.
                if start <= offset || end > offset + width + 1 {
                    continue;
                }
                locations.push(json!({
                    "preview": {
                        "startLineNumber": 1,
                        "startColumn": start - offset,
                        "endLineNumber": 1,
                        "endColumn": end - offset
                    },
                    "source": {
                        "startLineNumber": index + 1,
                        "startColumn": start,
                        "endLineNumber": index + 1,
                        "endColumn": end
                    }
                }));
                if results.len() + locations.len() >= limit {
                    break;
                }
            }
            let Some((preview, _)) = window else {
                continue;
            };
            results.push(json!({
                "previewText": preview,
                "rangeLocations": locations
            }));
        }
        results
    }

    fn is_whole_word(&self, line: &str, start: usize, end: usize) -> bool {
        if !self.whole_word {
            return true;
        }
        let before = line[..start].chars().next_back();
        let after = line[end..].chars().next();
        !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char)
    }
}

fn is_word_char(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// Count UTF-16 code units, which is the column unit the protocol uses.
fn utf16_column(line: &str, offset: usize) -> usize {
    line[..offset].encode_utf16().count() + 1
}

/// The preview text for a line, windowed around the match when it is long.
///
/// The returned offset is how many UTF-16 units precede the window, so a range
/// inside the preview can be reported relative to it.
fn line_window(line: &str, match_start: usize, chars_per_line: usize) -> (String, usize) {
    if line.chars().count() <= chars_per_line {
        return (line.to_string(), 0);
    }
    let match_char = line[..match_start].chars().count();
    let start_char = match_char.saturating_sub(chars_per_line / 3);
    let preview: String = line.chars().skip(start_char).take(chars_per_line).collect();
    let byte_offset = line
        .char_indices()
        .nth(start_char)
        .map_or(line.len(), |(offset, _)| offset);
    (preview, line[..byte_offset].encode_utf16().count())
}

fn workspace_contains_file(root: &Path, patterns: &[String]) -> Option<String> {
    use ignore::WalkBuilder;

    let compiled: Vec<(String, globset::GlobMatcher)> = patterns
        .iter()
        .filter_map(|pattern| {
            let glob = globset::GlobBuilder::new(&normalize_glob(pattern))
                .literal_separator(true)
                .build()
                .ok()?;
            Some((pattern.clone(), glob.compile_matcher()))
        })
        .collect();
    if compiled.is_empty() {
        return None;
    }
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .follow_links(false)
        .parents(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .sort_by_file_path(|a, b| a.cmp(b));
    let skip_dirs = [
        ".git",
        ".hg",
        ".svn",
        "node_modules",
        ".bsh",
        "target",
        "dist",
    ];
    builder.filter_entry(move |entry| {
        if entry.depth() == 0 {
            return true;
        }
        let name = entry.file_name().to_string_lossy();
        !(entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false)
            && skip_dirs.iter().any(|skip| *skip == name))
    });
    for entry in builder.build().flatten() {
        if entry.depth() == 0 {
            continue;
        }
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let Ok(relative) = entry.path().strip_prefix(root) else {
            continue;
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        if let Some((pattern, _)) = compiled
            .iter()
            .find(|(_, matcher)| matcher.is_match(&relative))
        {
            return Some(pattern.clone());
        }
    }
    None
}

fn search_files(root: &Path, options: &Value) -> Result<Vec<Value>, Value> {
    use ignore::WalkBuilder;

    let pattern = options
        .get("includePattern")
        .or_else(|| options.get("filePattern"))
        .and_then(|value| match value {
            Value::String(text) => Some(text.clone()),
            Value::Array(items) => items
                .iter()
                .filter_map(Value::as_str)
                .next()
                .map(str::to_owned),
            _ => None,
        })
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "**/*".into());
    let case_insensitive = options
        .get("ignoreGlobCase")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let includes = build_glob_set(&[pattern], case_insensitive)?;
    let mut excludes: Vec<String> = Vec::new();
    if let Some(list) = options.get("excludePattern").and_then(Value::as_array) {
        for item in list {
            match item {
                Value::String(text) => excludes.push(text.clone()),
                Value::Object(map) => {
                    if let Some(text) = map.get("pattern").and_then(Value::as_str) {
                        excludes.push(text.to_string());
                    }
                }
                _ => {}
            }
        }
    }
    let exclude_set = if excludes.is_empty() {
        None
    } else {
        Some(build_glob_set(&excludes, case_insensitive)?)
    };
    let use_ignore_files = options
        .get("disregardIgnoreFiles")
        .and_then(Value::as_bool)
        .map(|value| !value)
        .unwrap_or(true);
    let max_results = options
        .get("maxResults")
        .and_then(Value::as_u64)
        .map(|value| value.max(1) as usize)
        .unwrap_or(512);
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .follow_links(false)
        .parents(use_ignore_files)
        .git_ignore(use_ignore_files)
        .git_global(use_ignore_files)
        .git_exclude(use_ignore_files)
        .sort_by_file_path(|a, b| a.cmp(b));
    let skip_dirs = [".git", ".hg", ".svn", "node_modules", ".bsh"];
    builder.filter_entry(move |entry| {
        if entry.depth() == 0 {
            return true;
        }
        let name = entry.file_name().to_string_lossy();
        !(entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false)
            && skip_dirs.iter().any(|skip| *skip == name))
    });
    let mut results = Vec::new();
    for entry in builder.build().flatten() {
        if entry.depth() == 0 {
            continue;
        }
        let Some(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let Ok(relative) = entry.path().strip_prefix(root) else {
            continue;
        };
        let relative_text = relative.to_string_lossy().replace('\\', "/");
        if !matches_pattern(&includes, &relative_text) {
            continue;
        }
        if let Some(excludes) = &exclude_set
            && matches_pattern(excludes, &relative_text)
        {
            continue;
        }
        results.push(uri_for_path(entry.path()));
        if results.len() >= max_results {
            break;
        }
    }
    Ok(results)
}

fn build_glob_set(patterns: &[String], case_insensitive: bool) -> Result<globset::GlobSet, Value> {
    let mut builder = globset::GlobSetBuilder::new();
    for pattern in patterns {
        let normalized = normalize_glob(pattern);
        let glob = globset::GlobBuilder::new(&normalized)
            .literal_separator(true)
            .case_insensitive(case_insensitive)
            .build()
            .map_err(|error| rpc_error(format!("invalid glob pattern '{pattern}': {error}")))?;
        builder.add(glob);
    }
    builder
        .build()
        .map_err(|error| rpc_error(format!("invalid glob pattern: {error}")))
}

fn normalize_glob(pattern: &str) -> String {
    let mut text = pattern.trim().replace('\\', "/");
    if let Some(stripped) = text.strip_prefix("./") {
        text = stripped.to_string();
    }
    if text.is_empty() {
        return "**/*".into();
    }
    if !text.contains('/') {
        return format!("**/{text}");
    }
    text
}

fn matches_pattern(set: &globset::GlobSet, relative: &str) -> bool {
    set.is_match(relative)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(pattern: &str, extra: Value) -> Value {
        let mut value = json!({ "pattern": pattern });
        if let Value::Object(entries) = extra {
            for (key, entry) in entries {
                value[key] = entry;
            }
        }
        value
    }

    fn matches_with_budget(total: usize, pattern: &str, text: &str) -> Vec<Value> {
        let matcher = TextMatcher::new(pattern, &query(pattern, json!({}))).expect("matcher");
        matcher.matches(text, total, 100)
    }

    fn matches(pattern: &str, extra: Value, text: &str) -> Vec<Value> {
        let matcher = TextMatcher::new(pattern, &query(pattern, extra)).expect("matcher");
        matcher.matches(text, DEFAULT_PREVIEW_CHARS, 100)
    }

    #[test]
    fn a_literal_query_does_not_interpret_regex_syntax() {
        let hits = matches("a.c", json!({}), "a.c\nabc\na.c");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0]["previewText"], "a.c");
        assert_eq!(hits[1]["previewText"], "a.c");
        assert!(matches("a.c", json!({}), "abc").is_empty());
    }

    #[test]
    fn a_regex_query_uses_the_pattern() {
        let hits = matches("a\\.c|abc", json!({ "isRegExp": true }), "abc");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["rangeLocations"][0]["source"]["startColumn"], 1);
        assert_eq!(hits[0]["rangeLocations"][0]["source"]["endColumn"], 4);
    }

    #[test]
    fn an_invalid_regex_is_an_error_not_an_empty_result() {
        let error = TextMatcher::new("(", &query("(", json!({ "isRegExp": true })));
        assert!(error.is_err());
    }

    #[test]
    fn case_sensitivity_follows_the_query() {
        assert!(matches("needle", json!({ "isCaseSensitive": true }), "NEEDLE").is_empty());
        let insensitive = matches("needle", json!({ "isCaseSensitive": false }), "NEEDLE");
        assert_eq!(insensitive.len(), 1);
        assert_eq!(insensitive[0]["previewText"], "NEEDLE");
    }

    #[test]
    fn whole_word_skips_matches_inside_longer_words() {
        let extra = json!({ "isWordMatch": true });
        let hits = matches("cat", extra.clone(), "concatenate cat\ncat.");
        assert_eq!(hits.len(), 2);
        let source = &hits[0]["rangeLocations"][0]["source"];
        assert_eq!(source["startColumn"], 13);
        assert!(matches("cat", extra, "concatenate").is_empty());
    }

    #[test]
    fn ranges_are_utf16_columns_on_the_source_line() {
        let hits = matches("x", json!({}), "line\n\u{1f600} x");
        let source = &hits[0]["rangeLocations"][0]["source"];
        assert_eq!(source["startLineNumber"], 2);
        assert_eq!(source["startColumn"], 4);
        assert_eq!(source["endColumn"], 5);
    }

    #[test]
    fn the_limit_caps_results_and_stops_scanning() {
        let matcher = TextMatcher::new("x", &query("x", json!({}))).expect("matcher");
        let hits = matcher.matches("x\nx\nx\nx\n", DEFAULT_PREVIEW_CHARS, 2);
        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn a_long_line_is_windowed_around_the_match() {
        let text = format!("{}needle{}", "a".repeat(200), "b".repeat(200));
        let hits = matches_with_budget(100, "needle", &text);
        let location = &hits[0]["rangeLocations"][0];
        let preview = &location["preview"];
        assert!(preview["endColumn"].as_u64().unwrap() <= 100);
        assert_eq!(preview["startColumn"], 34);
        assert_eq!(preview["endColumn"], 40);
        assert_eq!(location["source"]["startColumn"], 201);
        assert_eq!(location["source"]["endColumn"], 207);
        assert_eq!(
            hits[0]["previewText"].as_str().unwrap().chars().count(),
            100
        );
    }

    #[test]
    fn an_empty_pattern_still_builds_a_matcher() {
        assert!(TextMatcher::new("", &query("", json!({}))).is_ok());
    }
}
