//! WebAssembly Text (WAT/WAST) parser plugin - full-parse mode.
//!
//! The parser owns a small S-expression reader so WAT/WAST support does not
//! depend on a Python tree-sitter package being installed. It emits the same
//! external semantic vocabulary used by the previous interpret-CST mapper:
//! module, func/start, import/export, type/memory/table/global/elem/data,
//! signature, instruction, identifier, and literal leaves.

use intentumdiff_plugin_sdk::tree::{SemanticNode, SemanticNodeBuilder};

wit_bindgen::generate!({
    path: "wit/plugin.wit",
    world: "parser-plugin",
});

use crate::exports::intentdiff::plugin::parser::ExamplePair;
use crate::exports::intentdiff::plugin::parser::Guest;
use crate::exports::intentdiff::plugin::parser::LanguageInfoRecord;
use crate::exports::intentdiff::plugin::parser::ParserMode;

const PLUGIN_METADATA: &str = include_str!("../plugin_metadata.info");

fn language_info_for(ids: Vec<String>) -> Vec<LanguageInfoRecord> {
    let metadata = intentumdiff_plugin_sdk::metadata::parse_plugin_metadata(PLUGIN_METADATA);
    ids.into_iter()
        .map(|language_id| {
            let info = metadata.language_or_default(&language_id);
            LanguageInfoRecord {
                language_id: info.language_id,
                language_name: info.language_name,
                language_short_name: info.language_short_name,
                monaco_language: info.monaco_language,
                default_filename: info.default_filename,
                language_file_extensions: info.language_file_extensions,
                author: metadata.author().to_string(),
                plugin_version: metadata.plugin_version().to_string(),
                last_updated: metadata.last_updated().to_string(),
            }
        })
        .collect()
}

struct WatParser;

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokenKind {
    Open,
    Close,
    Atom,
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokenKind,
    text: String,
    start_line: u32,
    start_col: u32,
    end_line: u32,
    end_col: u32,
}

#[derive(Debug, Clone)]
enum Element {
    Atom(Token),
    Form(Form),
}

#[derive(Debug, Clone)]
struct Form {
    items: Vec<Element>,
    start_line: u32,
    start_col: u32,
    end_line: u32,
    end_col: u32,
}

fn bump_position(ch: char, line: &mut u32, col: &mut u32) {
    if ch == '\n' {
        *line += 1;
        *col = 0;
    } else {
        // Columns are UTF-8 byte offsets within the row (SDK contract), not
        // char counts: `"é"` advances two columns (#5). CR in CRLF is an
        // ordinary byte at the end of its row.
        *col += ch.len_utf8() as u32;
    }
}

fn tokenize(source: &str) -> Vec<Token> {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    let mut line = 0;
    let mut col = 0;

    while i < chars.len() {
        let ch = chars[i];
        if ch.is_whitespace() {
            bump_position(ch, &mut line, &mut col);
            i += 1;
            continue;
        }
        if ch == ';' && chars.get(i + 1) == Some(&';') {
            while i < chars.len() && chars[i] != '\n' {
                bump_position(chars[i], &mut line, &mut col);
                i += 1;
            }
            continue;
        }
        if ch == '(' && chars.get(i + 1) == Some(&';') {
            bump_position(chars[i], &mut line, &mut col);
            i += 1;
            bump_position(chars[i], &mut line, &mut col);
            i += 1;
            while i + 1 < chars.len() {
                if chars[i] == ';' && chars[i + 1] == ')' {
                    bump_position(chars[i], &mut line, &mut col);
                    i += 1;
                    bump_position(chars[i], &mut line, &mut col);
                    i += 1;
                    break;
                }
                bump_position(chars[i], &mut line, &mut col);
                i += 1;
            }
            continue;
        }
        if ch == '(' || ch == ')' {
            let start_line = line;
            let start_col = col;
            bump_position(ch, &mut line, &mut col);
            tokens.push(Token {
                kind: if ch == '(' {
                    TokenKind::Open
                } else {
                    TokenKind::Close
                },
                text: ch.to_string(),
                start_line,
                start_col,
                end_line: line,
                end_col: col,
            });
            i += 1;
            continue;
        }
        if ch == '"' {
            let start_line = line;
            let start_col = col;
            let mut text = String::new();
            // Consume the OPENING quote before scanning: the old loop broke on the very
            // first character (the opening quote itself), tokenizing every string as a
            // lone '"' and leaving its contents as a separate atom (#46 — export names
            // labeled '"' made string edits hash style-only).
            text.push(chars[i]);
            bump_position(chars[i], &mut line, &mut col);
            i += 1;
            let mut escaped = false;
            while i < chars.len() {
                let current = chars[i];
                text.push(current);
                bump_position(current, &mut line, &mut col);
                i += 1;
                if escaped {
                    escaped = false;
                } else if current == '\\' {
                    escaped = true;
                } else if current == '"' {
                    break;
                }
            }
            tokens.push(Token {
                kind: TokenKind::Atom,
                text,
                start_line,
                start_col,
                end_line: line,
                end_col: col,
            });
            continue;
        }

        let start_line = line;
        let start_col = col;
        let mut text = String::new();
        while i < chars.len() && !chars[i].is_whitespace() && chars[i] != '(' && chars[i] != ')' {
            text.push(chars[i]);
            bump_position(chars[i], &mut line, &mut col);
            i += 1;
        }
        tokens.push(Token {
            kind: TokenKind::Atom,
            text,
            start_line,
            start_col,
            end_line: line,
            end_col: col,
        });
    }
    tokens
}

fn parse_form(tokens: &[Token], cursor: &mut usize) -> Option<Form> {
    let open = tokens.get(*cursor)?;
    if open.kind != TokenKind::Open {
        return None;
    }
    *cursor += 1;
    let mut items = Vec::new();
    let mut end_line = open.end_line;
    let mut end_col = open.end_col;

    while let Some(token) = tokens.get(*cursor) {
        match token.kind {
            TokenKind::Open => {
                if let Some(form) = parse_form(tokens, cursor) {
                    end_line = form.end_line;
                    end_col = form.end_col;
                    items.push(Element::Form(form));
                }
            }
            TokenKind::Close => {
                end_line = token.end_line;
                end_col = token.end_col;
                *cursor += 1;
                break;
            }
            TokenKind::Atom => {
                end_line = token.end_line;
                end_col = token.end_col;
                items.push(Element::Atom(token.clone()));
                *cursor += 1;
            }
        }
    }

    Some(Form {
        items,
        start_line: open.start_line,
        start_col: open.start_col,
        end_line,
        end_col,
    })
}

fn parse_forms(tokens: &[Token]) -> Vec<Form> {
    let mut cursor = 0;
    let mut forms = Vec::new();
    while cursor < tokens.len() {
        if tokens[cursor].kind == TokenKind::Open {
            if let Some(form) = parse_form(tokens, &mut cursor) {
                forms.push(form);
            }
        } else {
            cursor += 1;
        }
    }
    forms
}

fn head(form: &Form) -> Option<&str> {
    form.items.iter().find_map(|item| match item {
        Element::Atom(token) => Some(token.text.as_str()),
        Element::Form(_) => None,
    })
}

fn atoms_after_head(form: &Form) -> Vec<&Token> {
    let mut seen_head = false;
    let mut atoms = Vec::new();
    for item in &form.items {
        if let Element::Atom(token) = item {
            if !seen_head {
                seen_head = true;
            } else {
                atoms.push(token);
            }
        }
    }
    atoms
}

fn label_for(form: &Form, node_type: &str) -> String {
    let atoms = atoms_after_head(form);
    if node_type == "func" {
        if let Some(token) = atoms.iter().find(|token| token.text.starts_with('$')) {
            return token.text.clone();
        }
        return "(func)".to_string();
    }
    if node_type == "module" {
        if let Some(token) = atoms.iter().find(|token| token.text.starts_with('$')) {
            return token.text.clone();
        }
        return "module".to_string();
    }
    if matches!(node_type, "export" | "import") {
        if let Some(token) = atoms.iter().find(|token| token.text.starts_with('"')) {
            return token.text.clone();
        }
    }
    if let Some(token) = atoms.iter().find(|token| token.text.starts_with('$')) {
        return token.text.clone();
    }
    if let Some(token) = atoms.first() {
        token.text.clone()
    } else {
        node_type.to_string()
    }
}

fn map_head(value: &str) -> Option<&'static str> {
    match value {
        "module" => Some("module"),
        "func" => Some("func"),
        "start" => Some("start"),
        "import" => Some("import"),
        "export" => Some("export"),
        "type" => Some("type"),
        "memory" => Some("memory"),
        "table" => Some("table"),
        "global" => Some("global"),
        "elem" => Some("elem"),
        "data" => Some("data"),
        "param" | "result" | "local" => Some("signature"),
        _ => None,
    }
}

fn atom_node(id: &str, token: &Token, node_type: &str) -> SemanticNode {
    SemanticNodeBuilder::new(
        id,
        node_type,
        &token.text,
        token.start_line,
        token.start_col,
        token.end_line,
        token.end_col,
        "",
    )
    .build()
}

/// Node type for a non-head atom inside a structured form. `func` keeps its
/// historical vocabulary (bare atoms are body instructions); other forms treat
/// numeric atoms (limits, offsets) as literals and the rest (value types,
/// keywords such as `funcref`/`shared`) as keyword atoms.
fn atom_node_type(form_type: &str, text: &str) -> &'static str {
    if text.starts_with('$') {
        "identifier"
    } else if text.starts_with('"') {
        "literal"
    } else if form_type == "func" {
        "instruction"
    } else if text
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit() || c == '-' || c == '+')
    {
        "literal"
    } else {
        "keyword"
    }
}

fn instruction_label(form: &Form) -> String {
    let mut parts = Vec::new();
    for item in &form.items {
        match item {
            Element::Atom(token) => parts.push(token.text.clone()),
            Element::Form(child) => parts.push(instruction_label(child)),
        }
    }
    parts.join(" ")
}

fn build_form(form: &Form, id: &str, parent_module: Option<&str>) -> SemanticNode {
    let mapped = head(form).and_then(map_head).unwrap_or("instruction");
    let label = if mapped == "instruction" {
        instruction_label(form)
    } else if mapped == "signature" {
        atoms_after_head(form)
            .iter()
            .map(|token| token.text.clone())
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        label_for(form, mapped)
    };

    let module_label = if mapped == "module" {
        Some(label.as_str())
    } else {
        parent_module
    };

    let mut children = Vec::new();
    let mut child_index = 0usize;
    let mut seen_head = false;
    for item in &form.items {
        match item {
            Element::Atom(token) => {
                if !seen_head {
                    seen_head = true;
                    continue;
                }
                // Every non-head atom of a structured form is a source fact:
                // memory/table limits, import module AND field names, global
                // value types, start targets, etc. Only `func` used to keep them,
                // so e.g. `(import "env" "first" ...)` -> `"second"` or
                // `(memory 1 2)` -> `(memory 1 3)` vanished from the tree and
                // diffed as style-only (#4). Instruction and signature forms
                // already carry every atom in their label.
                if !matches!(mapped, "instruction" | "signature") {
                    let node_type = atom_node_type(mapped, &token.text);
                    children.push(atom_node(
                        &format!("{}.{}", id, child_index),
                        token,
                        node_type,
                    ));
                    child_index += 1;
                }
            }
            Element::Form(child) => {
                let child_node =
                    build_form(child, &format!("{}.{}", id, child_index), module_label);
                children.push(child_node);
                child_index += 1;
            }
        }
    }

    let mut builder = SemanticNodeBuilder::new(
        id,
        mapped,
        label,
        form.start_line,
        form.start_col,
        form.end_line,
        form.end_col,
        "",
    )
    .children(children);
    if mapped != "module" {
        if let Some(module) = parent_module {
            builder = builder.parent_type(module.to_string());
        }
    }
    builder.build()
}

/// Zero-based (row, UTF-8 byte column) of the end of `source` over
/// LF-separated rows.
fn eof_position(source: &str) -> (u32, u32) {
    match source.rfind('\n') {
        Some(idx) => (
            source.matches('\n').count() as u32,
            (source.len() - idx - 1) as u32,
        ),
        None => (0, source.len() as u32),
    }
}

/// Deepest parenthesis nesting the recursive form parser and tree builder will walk. Some inputs nest one
/// level per character or line (`[[[[`, `((((`), and a few thousand levels overflow the
/// stack, which in the Wasm sandbox is a trap rather than an error. Real files nest far less.
const MAX_TREE_DEPTH: usize = 256;

/// Deepest JSON nesting the host reads back from a plugin (serde_json's default recursion
/// limit). A deeper tree is reported as an error envelope instead of output the host rejects.
const MAX_OUTPUT_JSON_DEPTH: usize = 128;

fn error_envelope(message: &str) -> String {
    serde_json::json!({ "error": message }).to_string()
}

/// Depth of the tree-sitter tree, measured without recursion.
/// Nesting depth of serialised JSON (strings skipped).
fn json_depth(text: &str) -> usize {
    let (mut depth, mut max, mut in_string, mut escaped) = (0usize, 0usize, false, false);
    for byte in text.bytes() {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
        } else {
            match byte {
                b'"' => in_string = true,
                b'[' | b'{' => {
                    depth += 1;
                    max = max.max(depth);
                }
                b']' | b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    max
}

fn bounded_output(json: String) -> String {
    let depth = json_depth(&json);
    if depth > MAX_OUTPUT_JSON_DEPTH {
        return error_envelope(&format!(
            "WAT semantic tree nests {depth} JSON levels deep (limit {MAX_OUTPUT_JSON_DEPTH})"
        ));
    }
    json
}

/// Deepest `(` nesting in the token stream, counted without recursion.
fn paren_depth(tokens: &[Token]) -> usize {
    let (mut depth, mut max) = (0usize, 0usize);
    for token in tokens {
        match token.kind {
            TokenKind::Open => {
                depth += 1;
                max = max.max(depth);
            }
            TokenKind::Close => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    max
}

fn process_impl(source: &str) -> String {
    let tokens = tokenize(source);
    let depth = paren_depth(&tokens);
    if depth > MAX_TREE_DEPTH {
        return error_envelope(&format!("WAT forms nest {depth} levels deep (limit {MAX_TREE_DEPTH})"));
    }
    let forms = parse_forms(&tokens);
    let sem = if forms.len() == 1 && head(&forms[0]) == Some("module") {
        build_form(&forms[0], "0", None)
    } else {
        let children = forms
            .iter()
            .enumerate()
            .map(|(index, form)| build_form(form, &format!("0.{}", index), None))
            .collect();
        // Zero-based wrapper spanning the whole source up to exact EOF (#5):
        // the old wrapper started at row 1 and ended at `lines().count()`,
        // which is out of bounds for single-line input like `(func)`.
        let (end_line, end_col) = eof_position(source);
        SemanticNodeBuilder::new(
            "0",
            "source_file",
            "source_file",
            0,
            0,
            end_line,
            end_col,
            "",
        )
        .children(children)
        .build()
    };
    match serde_json::to_string(&sem) {
        Ok(s) => bounded_output(s),
        Err(e) => error_envelope(&format!("Serialisation: {e}")),
    }
}

impl Guest for WatParser {
    fn get_parser_mode() -> ParserMode {
        ParserMode::FullParse
    }
    fn grammar_id() -> String {
        "wat".to_string()
    }
    fn detect_language(filename: String, _content: String) -> String {
        let lower = filename.to_lowercase();
        if lower.ends_with(".wat") {
            return "wat".to_string();
        }
        if lower.ends_with(".wast") {
            return "wast".to_string();
        }
        String::new()
    }
    fn preprocess_source(source: String) -> String {
        source
    }
    fn example(_language: String) -> ExamplePair {
        ExamplePair {
            old: "(module\n  (func $add (param i32 i32) (result i32)\n    local.get 0\n    local.get 1\n    i32.add)\n  (export \"add\" (func $add)))\n".to_string(),
            new: "(module\n  (func $add (param $a i32) (param $b i32) (result i32)\n    local.get $a\n    local.get $b\n    i32.add)\n  (func $multiply (param $a i32) (param $b i32) (result i32)\n    local.get $a\n    local.get $b\n    i32.mul)\n  (export \"add\" (func $add))\n  (export \"multiply\" (func $multiply)))\n".to_string(),
        }
    }
    fn process(input: String, _language: String, _filename: String) -> String {
        process_impl(&input)
    }
    fn trivia_node_types() -> Vec<String> {
        Vec::new()
    }
    fn language_ids() -> Vec<String> {
        vec!["wat".to_string(), "wast".to_string()]
    }
    fn language_info() -> Vec<LanguageInfoRecord> {
        language_info_for(Self::language_ids())
    }
    fn priority() -> i32 {
        0
    }
}

export!(WatParser);

#[cfg(test)]
mod tests {
    use super::*;

    fn compliance_process(source: &str) -> String {
        WatParser::process(source.to_string(), "wat".to_string(), String::new())
    }

    fn compliance_detect(filename: &str, content: &str) -> String {
        WatParser::detect_language(filename.to_string(), content.to_string())
    }

    intentumdiff_plugin_sdk::plugin_compliance_tests! {
        process: compliance_process,
        detect_fn: compliance_detect,
        detect_cases: [
            ("example.wat", "", "wat"),
            ("example.wast", "", "wast"),
            ("notes.unrecognised-extension", "", ""),
        ],
        grammar_id: "wat",
        language_ids: ["wat", "wast"],
        samples: [
            &WatParser::example("wat".to_string()).old,
            &WatParser::example("wat".to_string()).new,
        ],
        exported_grammar_id: WatParser::grammar_id,
        exported_language_ids: WatParser::language_ids,
    }
    use crate::exports::intentdiff::plugin::parser::Guest;
    use intentumdiff_plugin_sdk::testing as t;

    #[test]
    fn grammar_id_nonempty() {
        assert!(!WatParser::grammar_id().is_empty());
    }

    #[test]
    fn language_ids_contain_grammar_id() {
        let gid = WatParser::grammar_id();
        let ids = WatParser::language_ids();
        assert!(
            ids.contains(&gid),
            "language_ids {:?} must contain {:?}",
            ids,
            gid
        );
    }

    #[test]
    fn parser_mode_is_full_parse() {
        assert!(matches!(
            WatParser::get_parser_mode(),
            ParserMode::FullParse
        ));
    }

    #[test]
    fn detect_language_known_ext() {
        let r = WatParser::detect_language("test.wat".to_string(), "".to_string());
        assert_eq!(r.as_str(), "wat");
        let r = WatParser::detect_language("test.wast".to_string(), "".to_string());
        assert_eq!(r.as_str(), "wast");
    }

    #[test]
    fn detect_language_unknown_ext() {
        let r =
            WatParser::detect_language("test.xyz_notareal_ext_9z8y".to_string(), "".to_string());
        assert_eq!(r.as_str(), "");
    }

    #[test]
    fn process_impl_empty_returns_valid_json() {
        let out = process_impl("");
        t::assert_valid_json(&out, "process(empty)");
    }

    #[test]
    fn process_impl_whitespace_returns_valid_json() {
        let out = process_impl("   \n  ");
        t::assert_valid_json(&out, "process(whitespace)");
    }

    #[test]
    fn playground_example_produces_module_functions_and_exports() {
        let example = <WatParser as Guest>::example("wat".to_string());
        let out = process_impl(&example.new);
        t::assert_valid_json(&out, "wat example");
        t::assert_no_error(&out, "wat example");
        t::assert_contains_node_type(&out, "module", "wat example");
        t::assert_contains_node_type(&out, "func", "wat example");
        t::assert_contains_node_type(&out, "export", "wat example");
        assert!(
            out.contains("$multiply"),
            "expected added function: {}",
            out
        );
    }
    fn tree(source: &str) -> serde_json::Value {
        let out = process_impl(source);
        t::assert_valid_json(&out, source);
        t::assert_no_error(&out, source);
        serde_json::from_str(&out).unwrap()
    }

    /// Position-free projection (type, label, children) used to compare the
    /// semantic content of two trees.
    fn shape(node: &serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "t": node["node_type"],
            "l": node["label"],
            "c": node["children"].as_array().unwrap().iter().map(shape).collect::<Vec<_>>(),
        })
    }

    fn find<'a>(
        node: &'a serde_json::Value,
        node_type: &str,
        label: &str,
    ) -> Option<&'a serde_json::Value> {
        if node["node_type"] == node_type && node["label"] == label {
            return Some(node);
        }
        node["children"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|c| find(c, node_type, label))
    }

    fn span(node: &serde_json::Value) -> (u64, u64, u64, u64) {
        let p = &node["position"];
        (
            p["start_line"].as_u64().unwrap(),
            p["start_col"].as_u64().unwrap(),
            p["end_line"].as_u64().unwrap(),
            p["end_col"].as_u64().unwrap(),
        )
    }

    fn assert_changed(
        old: &str,
        new: &str,
        node_type: &str,
        label: &str,
        at: (u64, u64, u64, u64),
    ) {
        let (a, b) = (tree(old), tree(new));
        assert_ne!(shape(&a), shape(&b), "{old:?} -> {new:?} must differ");
        let leaf = find(&b, node_type, label)
            .unwrap_or_else(|| panic!("{node_type} {label} missing in {b}"));
        assert_eq!(span(leaf), at, "span of {label} in {new:?}");
    }

    // #4: non-func forms dropped every non-label atom.
    #[test]
    fn import_field_name_is_preserved() {
        assert_changed(
            "(module (import \"env\" \"first\" (func $f)))\n",
            "(module (import \"env\" \"second\" (func $f)))\n",
            "literal",
            "\"second\"",
            (0, 22, 0, 30),
        );
        assert_changed(
            "(module (import \"env\" \"safe\" (func)))\n",
            "(module (import \"env\" \"danger\" (func)))\n",
            "literal",
            "\"danger\"",
            (0, 22, 0, 30),
        );
        // Multi-line form and an import module rename.
        assert_changed(
            "(module\n  (import\n    \"env\"\n    \"f\"\n    (func $f)))\n",
            "(module\n  (import\n    \"host\"\n    \"f\"\n    (func $f)))\n",
            "literal",
            "\"host\"",
            (2, 4, 2, 10),
        );
    }

    #[test]
    fn memory_limits_are_preserved() {
        assert_changed(
            "(module (memory 1 2))\n",
            "(module (memory 1 3))\n",
            "literal",
            "3",
            (0, 18, 0, 19),
        );
        assert_changed(
            "(module (memory (export \"memory\") 1 2))\n",
            "(module (memory (export \"memory\") 2 2))\n",
            "literal",
            "2",
            (0, 34, 0, 35),
        );
    }

    #[test]
    fn imported_global_type_is_preserved() {
        assert_changed(
            "(module (import \"env\" \"g\" (global $g i32)))\n",
            "(module (import \"env\" \"g\" (global $g i64)))\n",
            "keyword",
            "i64",
            (0, 37, 0, 40),
        );
    }

    #[test]
    fn layout_and_comments_stay_insignificant() {
        let base = "(module (import \"env\" \"f\" (func $f)) (memory 1 2))\n";
        let variants = [
            "(module\n  (import \"env\" \"f\" (func $f))\n  (memory 1 2))",
            ";; header\n(module (import \"env\" \"f\" (func $f)) (; mid ;) (memory 1 2))\n",
            "(module (import \"env\" \"f\" (func $f)) (memory 1 2)) ;; \"q\" ( )\n",
        ];
        for v in variants {
            assert_eq!(shape(&tree(base)), shape(&tree(v)), "{v:?}");
        }
        // Delimiters inside a quoted field stay inside one atom.
        let quoted = tree("(module (import \"env\" \"a;;(b)\" (func)))");
        assert!(find(&quoted, "literal", "\"a;;(b)\"").is_some(), "{quoted}");
    }

    // #5: zero-based wrapper with exact EOF; UTF-8 byte columns.
    #[test]
    fn wrapper_span_is_zero_based_and_exact() {
        assert_eq!(span(&tree("(func)")), (0, 0, 0, 6));
        assert_eq!(span(&tree("(func)\n")), (0, 0, 1, 0));
        assert_eq!(span(&tree("")), (0, 0, 0, 0));
        let two = tree("(module)\n(assert_return (invoke \"é\"))");
        assert_eq!(two["node_type"], "source_file");
        assert_eq!(span(&two), (0, 0, 1, 29));
        let ids: Vec<_> = two["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids, ["0.0", "0.1"]);
    }

    #[test]
    fn columns_are_utf8_bytes() {
        let src = "(module (func (export \"é\") (result i32) i32.const 1))";
        assert_eq!(src.len(), 54);
        let root = tree(src);
        assert_eq!(span(&root), (0, 0, 0, 54));
        let export = find(&root, "export", "\"é\"").unwrap();
        assert_eq!(span(export), (0, 14, 0, 27));
        let konst = find(&root, "instruction", "1").unwrap();
        assert_eq!(span(konst), (0, 51, 0, 52));
        // Multibyte indentation-adjacent content on a later row.
        let multi = tree("(module\n  (data (i32.const 0) \"雪\") (memory 1))");
        let mem = find(&multi, "literal", "1").unwrap();
        assert_eq!(span(mem), (1, 37, 1, 38));
    }
}

#[cfg(test)]
mod depth_limit_tests {
    use super::*;

    fn error_of(out: &str) -> Option<String> {
        let v: serde_json::Value = serde_json::from_str(out).expect("valid JSON");
        v.get("error").and_then(|e| e.as_str()).map(str::to_string)
    }

    #[test]
    fn deeply_nested_input_is_an_error_not_a_stack_overflow() {
        for input in ["[".repeat(5_000), "(".repeat(5_000), "{".repeat(5_000), "- ".repeat(5_000), "x\n".repeat(5_000)] {
            let out = process_impl(&input);
            serde_json::from_str::<serde_json::Value>(&out).expect("valid JSON");
        }
        for (open, close) in [("[", "]"), ("(", ")"), ("{", "}")] {
            let balanced = format!("{}{}", open.repeat(5_000), close.repeat(5_000));
            let out = process_impl(&balanced);
            assert!(json_depth(&out) <= MAX_OUTPUT_JSON_DEPTH, "{open}: depth {}", json_depth(&out));
            if let Some(message) = error_of(&out) {
                assert!(!message.is_empty());
            }
        }
    }

    #[test]
    fn output_the_host_cannot_read_is_an_error_envelope() {
        let input = format!("{}{}", "[{".repeat(128), "}]".repeat(128));
        let out = process_impl(&input);
        assert!(json_depth(&out) <= MAX_OUTPUT_JSON_DEPTH, "depth {}", json_depth(&out));
    }

    #[test]
    fn json_depth_skips_strings() {
        assert_eq!(json_depth(r#"{"a":["[[[{"]}"#), 2);
        assert_eq!(json_depth(r#"{"a":"\"[["}"#), 1);
    }
}
