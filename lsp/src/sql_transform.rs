//! Shared implementation of the editor SQL conversion commands.
use regex::Regex;
use serde::Deserialize;
use tower_lsp::lsp_types::*;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Operation {
    PostgreSql,
    MsSql,
    Fields,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TransformParams {
    pub uri: Url,
    pub version: i32,
    pub ranges: Vec<Range>,
    pub operation: Operation,
    #[serde(default = "default_namespace")]
    pub namespace: String,
    #[serde(default)]
    pub dollar: bool,
}

fn default_namespace() -> String {
    "stack".into()
}

fn table_pattern() -> Regex {
    Regex::new(r"~\$?([А-яёЁ0-9A-Za-z_\-\(\) ]+)~").unwrap()
}

fn array_pattern() -> Regex {
    Regex::new(r"~(\[[^\]]*\])~").unwrap()
}

fn has_stack(text: &str, operation: Operation) -> bool {
    table_pattern().is_match(text)
        || matches!(operation, Operation::PostgreSql) && array_pattern().is_match(text)
}

fn convert(
    text: &str,
    operation: Operation,
    namespace: &str,
    dollar: bool,
    to_sql: bool,
) -> String {
    if matches!(operation, Operation::Fields) {
        return text.replace(['[', ']'], "\"");
    }
    if to_sql {
        let text = table_pattern().replace_all(text, |c: &regex::Captures| {
            format!("{namespace}.\"{}\"", &c[1])
        });
        return array_pattern().replace_all(&text, "$1").into_owned();
    }
    let prefix = regex::escape(namespace);
    let mut result = text.to_owned();
    // Keep the VS Code conversion order: bracketed, quoted, then bare names.
    for pattern in [
        format!(r"(?i){prefix}\.\[([^\]]*)\]"),
        format!(r#"{prefix}\."([^"]*)""#),
        format!(r"{prefix}\.([^\s\(]*)"),
    ] {
        result = Regex::new(&pattern)
            .unwrap()
            .replace_all(&result, |c: &regex::Captures| {
                let dollar = if dollar && matches!(operation, Operation::PostgreSql) {
                    "$"
                } else {
                    ""
                };
                format!("~{dollar}{}~", &c[1])
            })
            .into_owned();
    }
    if matches!(operation, Operation::PostgreSql) {
        result = Regex::new(r"\[[^\]]*\]")
            .unwrap()
            .replace_all(&result, "~$0~")
            .into_owned();
    }
    result
}

fn offset(text: &str, position: Position) -> Option<usize> {
    let mut current = Position::default();
    for (offset, ch) in text.char_indices() {
        if current == position {
            return Some(offset);
        }
        if ch == '\n' {
            current.line += 1;
            current.character = 0;
        } else {
            current.character += ch.len_utf16() as u32;
        }
    }
    (current == position).then_some(text.len())
}

fn end_position(text: &str) -> Position {
    let mut position = Position::default();
    for ch in text.chars() {
        if ch == '\n' {
            position.line += 1;
            position.character = 0;
        } else {
            position.character += ch.len_utf16() as u32;
        }
    }
    position
}

pub(crate) fn edit(text: &str, params: &TransformParams) -> Option<WorkspaceEdit> {
    let ranges = if params.ranges.len() == 1 && params.ranges[0].start == params.ranges[0].end {
        vec![Range::new(Position::default(), end_position(text))]
    } else {
        params.ranges.clone()
    };
    let mut selections = Vec::new();
    for range in ranges {
        let start = offset(text, range.start)?;
        let end = offset(text, range.end)?;
        selections.push((range, start, end, text.get(start..end)?));
    }
    selections.sort_by_key(|(_, start, end, _)| (*start, *end));
    if selections.windows(2).any(|s| s[0].2 > s[1].1) {
        return None;
    }
    let to_sql = selections
        .iter()
        .any(|(_, _, _, s)| has_stack(s, params.operation));
    let edits: Vec<_> = selections
        .into_iter()
        .filter_map(|(range, _, _, selected)| {
            let new_text = convert(
                selected,
                params.operation,
                &params.namespace,
                params.dollar,
                to_sql,
            );
            (new_text != selected).then_some(OneOf::Left(TextEdit { range, new_text }))
        })
        .collect();
    if edits.is_empty() {
        return None;
    }
    Some(WorkspaceEdit {
        document_changes: Some(DocumentChanges::Edits(vec![TextDocumentEdit {
            text_document: OptionalVersionedTextDocumentIdentifier {
                uri: params.uri.clone(),
                version: Some(params.version),
            },
            edits,
        }])),
        ..Default::default()
    })
}

pub(crate) fn code_actions(
    text: &str,
    version: i32,
    params: CodeActionParams,
    namespace: &str,
) -> CodeActionResponse {
    if params.context.only.as_ref().is_some_and(|kinds| {
        !kinds.iter().any(|k| {
            let k = k.as_str();
            k.is_empty() || k == "refactor" || k == "refactor.rewrite"
        })
    }) {
        return vec![];
    }
    let sql_file = params
        .text_document
        .uri
        .path()
        .to_ascii_lowercase()
        .ends_with(".sql");
    [
        ("Stack: Toggle PostgreSQL", Operation::PostgreSql, sql_file),
        (
            "Stack: Toggle PostgreSQL (with $)",
            Operation::PostgreSql,
            true,
        ),
        ("Stack: Toggle MS SQL", Operation::MsSql, false),
        (
            "Stack: Fields to PostgreSQL ([ ] → quotes)",
            Operation::Fields,
            false,
        ),
    ]
    .into_iter()
    .enumerate()
    .filter_map(|(index, (title, operation, dollar))| {
        if sql_file && index == 1 {
            return None;
        }
        let edit = edit(
            text,
            &TransformParams {
                uri: params.text_document.uri.clone(),
                version,
                ranges: vec![params.range],
                operation,
                namespace: namespace.into(),
                dollar,
            },
        )?;
        Some(CodeActionOrCommand::CodeAction(CodeAction {
            title: title.into(),
            kind: Some(CodeActionKind::REFACTOR_REWRITE),
            edit: Some(edit),
            ..Default::default()
        }))
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vscode_conversions() {
        assert_eq!(
            convert(
                "select * from ~$Таблица~ where x = any(~[1,2]~)",
                Operation::PostgreSql,
                "stack",
                false,
                true
            ),
            "select * from stack.\"Таблица\" where x = any([1,2])"
        );
        assert_eq!(
            convert(
                "stack.[Таблица] stack.\"Имя\" stack.test [1,2]",
                Operation::PostgreSql,
                "stack",
                true,
                false
            ),
            "~$Таблица~ ~$Имя~ ~$test~ ~[1,2]~"
        );
        assert_eq!(
            convert(
                "stack.[Таблица] [поле]",
                Operation::MsSql,
                "stack",
                false,
                false
            ),
            "~Таблица~ [поле]"
        );
        assert_eq!(
            convert(
                "[поле] = [другое]",
                Operation::Fields,
                "stack",
                false,
                false
            ),
            "\"поле\" = \"другое\""
        );
        assert_eq!(
            convert("a+b.\"Имя\"", Operation::PostgreSql, "a+b", false, false),
            "~Имя~"
        );
    }

    #[test]
    fn utf16_selections_and_shared_toggle_direction() {
        let text = "😀 ~Имя~ stack.test";
        let params = TransformParams {
            uri: Url::parse("file:///sample.sql").unwrap(),
            version: 7,
            ranges: vec![
                Range::new(Position::new(0, 3), Position::new(0, 8)),
                Range::new(Position::new(0, 9), Position::new(0, 19)),
            ],
            operation: Operation::PostgreSql,
            namespace: "stack".into(),
            dollar: true,
        };
        let result = edit(text, &params).unwrap();
        let Some(DocumentChanges::Edits(edits)) = result.document_changes else {
            panic!()
        };
        assert_eq!(edits[0].text_document.version, Some(7));
        assert_eq!(edits[0].edits.len(), 1);
        let OneOf::Left(edit) = &edits[0].edits[0] else {
            panic!()
        };
        assert_eq!(edit.range, params.ranges[0]);
        assert_eq!(edit.new_text, "stack.\"Имя\"");
        assert_eq!(offset(text, Position::new(0, 1)), None);
        assert_eq!(offset(text, Position::new(0, 3)), Some(5));
    }

    #[test]
    fn empty_selection_whole_document_and_invalid_ranges() {
        let mut params = TransformParams {
            uri: Url::parse("file:///sample.prg").unwrap(),
            version: 1,
            ranges: vec![Range::new(Position::new(1, 0), Position::new(1, 0))],
            operation: Operation::MsSql,
            namespace: "stack".into(),
            dollar: false,
        };
        let text = "select\r\n~Имя~\r\n";
        let result = serde_json::to_value(edit(text, &params).unwrap()).unwrap();
        assert_eq!(
            result["documentChanges"][0]["edits"][0]["newText"],
            "select\r\nstack.\"Имя\"\r\n"
        );
        assert_eq!(
            result["documentChanges"][0]["edits"][0]["range"]["end"]["line"],
            2
        );
        assert!(edit("select 1", &params).is_none());
        params.ranges = vec![Range::new(Position::new(0, 0), Position::new(0, 100))];
        assert!(edit(text, &params).is_none());
        params.ranges = vec![Range::new(Position::new(0, 0), Position::new(1, 5)); 2];
        assert!(edit(text, &params).is_none());
        params.ranges = vec![Range::new(Position::default(), Position::default()); 2];
        assert!(edit(text, &params).is_none());
    }
}
