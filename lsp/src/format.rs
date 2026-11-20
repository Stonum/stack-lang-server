use line_index::{LineCol, LineColRange};
use mlang_formatter::{IndentStyle, IndentWidth, LineWidth};
use mlang_syntax::{MFileSource, TextRange, TextSize};
use sql_syntax::SqlFileSource;
use xml_syntax::XmlFileSource;

use tower_lsp::lsp_types::{FormattingOptions, Position};
use tower_lsp::lsp_types::{Range, TextEdit};

use crate::document::{CurrentDocument, DocumentKind};

const FORMAT_LINE_WIDTH: u16 = 120;
const FORMAT_PRETTY_LINE_WIDTH: u16 = 90;

pub fn format(
    document: &CurrentDocument,
    options: FormattingOptions,
    range: Range,
) -> Option<Vec<TextEdit>> {
    let indent_style = match options.insert_spaces {
        true => IndentStyle::Space,
        false => IndentStyle::Tab,
    };
    let line_width = LineWidth::try_from(FORMAT_LINE_WIDTH).unwrap();
    let indent_width = IndentWidth::from(options.tab_size as u8);

    let line_index = document.line_index();
    let text_range = {
        let Range { start, end } = range;
        let range = LineColRange {
            start: LineCol {
                col: start.character,
                line: start.line,
            },
            end: LineCol {
                col: end.character,
                line: end.line,
            },
        };
        line_index.range(range)?
    };

    let formatted_text = match document.kind() {
        DocumentKind::Module | DocumentKind::Handler | DocumentKind::Report => {
            let syntax = document.mlang_syntax()?;
            // Zed sends a zero-width range at a bare cursor. Format the
            // current line in that case, as VS Code's Format Selection does.
            let text_range = if text_range.is_empty() {
                let line = range.start.line as usize;
                let start = *line_index.newlines.get(line)?;
                let next_line = line_index
                    .newlines
                    .get(line + 1)
                    .copied()
                    .unwrap_or_else(|| syntax.text_range_with_trivia().end());
                let text = syntax
                    .text_with_trivia()
                    .slice(TextRange::new(start, next_line))
                    .to_string();
                let line = text.trim_end_matches(['\r', '\n']);
                let end = start + TextSize::of(line);
                if text_range.start() > end {
                    return None;
                }
                if line.trim().is_empty() {
                    text_range
                } else {
                    TextRange::new(start, end)
                }
            } else {
                text_range
            };
            let file_source = document
                .kind()
                .mlang_file_source()
                .unwrap_or_else(MFileSource::module);

            let format_options = mlang_formatter::MFormatOptions::new(file_source)
                .with_indent_style(indent_style)
                .with_line_width(line_width)
                .with_pretty_line_width(LineWidth::try_from(FORMAT_PRETTY_LINE_WIDTH).unwrap())
                .with_indent_width(indent_width)
                .with_bracket_spacing(false.into())
                .with_selected_range(text_range);

            mlang_formatter::format_range(format_options, &syntax, text_range).ok()?
        }
        DocumentKind::Sql => {
            // The document's own source (Postgres + mlang): the formatter also
            // parses SQL itself, e.g. the query inside an `EXECUTE` string.
            let file_source = document
                .kind()
                .sql_file_source()
                .unwrap_or_else(SqlFileSource::script);

            let format_options = sql_formatter::SqlFormatOptions::new(file_source)
                .with_indent_style(indent_style)
                .with_line_width(line_width)
                .with_indent_width(indent_width);

            sql_formatter::format_range(format_options, &document.sql_syntax()?, text_range).ok()?
        }
        DocumentKind::Resource | DocumentKind::Dictionary | DocumentKind::Xml => {
            let file_source = document
                .xml_file_source()
                .unwrap_or_else(XmlFileSource::plain);

            // Indentation comes from the editor (`FormattingOptions`), same
            // as the other languages. `XmlFormatOptions::new` still seeds a
            // per-flavour default (`.xdic` = 4, `.rx*` = 3) for non-LSP
            // callers; the client is expected to default the editor's tab
            // size to those via language-scoped settings.
            let format_options = xml_formatter::XmlFormatOptions::new(file_source)
                .with_indent_style(indent_style)
                .with_line_width(line_width)
                .with_indent_width(indent_width)
                // From the editor we only touch structure/indentation: leave
                // every tag's attributes exactly as the author wrote them.
                .with_verbatim_attributes(true);

            xml_formatter::format_range(format_options, &document.xml_syntax()?, text_range).ok()?
        }
    };

    let range = {
        let range = formatted_text.range()?;
        let LineColRange { start, end } = line_index.line_col_range(range)?;
        Range {
            start: Position::new(start.line, start.col),
            end: Position::new(end.line, end.col),
        }
    };

    let new_text = formatted_text.into_code();
    let edits = vec![TextEdit { range, new_text }];

    Some(edits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp::lsp_types::{Position, Url};

    fn formatting_options() -> FormattingOptions {
        formatting_options_with(4)
    }

    fn formatting_options_with(tab_size: u32) -> FormattingOptions {
        FormattingOptions {
            tab_size,
            insert_spaces: true,
            properties: Default::default(),
            trim_trailing_whitespace: None,
            insert_final_newline: None,
            trim_final_newlines: None,
        }
    }

    fn whole_document_range(text: &str) -> Range {
        let lines = text.lines().count() as u32;
        Range {
            start: Position::new(0, 0),
            end: Position::new(lines, 0),
        }
    }

    #[test]
    fn formats_a_sql_document() {
        let uri = Url::parse("file:///test.sql").unwrap();
        let text = "select   a,b   from t\n";
        let document = CurrentDocument::new_sql(uri, text, SqlFileSource::script());

        let edits = format(&document, formatting_options(), whole_document_range(text))
            .expect("sql document should format");

        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "select a, b from t");
    }

    #[test]
    fn formats_the_query_inside_execute() {
        let uri = Url::parse("file:///test.sql").unwrap();
        let text = "do $$ begin execute 'SELECT * FROM ~$Таблица~ WHERE a = ' || x; end $$;
";
        let document =
            CurrentDocument::new_sql(uri, text, DocumentKind::Sql.sql_file_source().unwrap());

        let edits = format(&document, formatting_options(), whole_document_range(text))
            .expect("sql document should format");

        assert!(
            edits[0]
                .new_text
                .contains("execute 'select * from ~$Таблица~ where a = ' || x;"),
            "{}",
            edits[0].new_text
        );
    }

    #[test]
    fn formats_an_mlang_document() {
        let uri = Url::parse("file:///test.prg").unwrap();
        let text = "var   a=1;\n";
        let document = CurrentDocument::new_mlang(uri, text, MFileSource::module());

        let edits = format(&document, formatting_options(), whole_document_range(text))
            .expect("mlang document should format");

        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "var a = 1;");
    }

    #[test]
    fn cursor_on_function_name_formats_only_that_function() {
        let signature = "Функция Сумма(a,b)  {";
        let text = format!("{signature}\r\nвернуть a+b;\r\n}}\r\n\r\nfunc next(c,d){{}}");
        let uri = Url::parse("file:///test.prg").unwrap();
        let document = CurrentDocument::new_mlang(uri, &text, MFileSource::module());
        let cursor = Position::new(0, 10);
        let edits = format(&document, formatting_options(), Range::new(cursor, cursor)).unwrap();
        let line = Range::new(
            Position::new(0, 0),
            Position::new(0, signature.encode_utf16().count() as u32),
        );

        assert_eq!(
            edits,
            format(&document, formatting_options(), line).unwrap()
        );
        assert_eq!(
            edits[0].range,
            Range::new(Position::new(0, 0), Position::new(2, 1))
        );
        assert!(edits[0].new_text.contains("Сумма(a, b)"));
        assert!(edits[0].new_text.contains("a + b;"));
    }

    #[test]
    fn cursor_on_blank_mlang_line_leaves_the_document_unchanged() {
        let text = "func first(a,b){}\r\n  \r\nfunc next(c,d){}";
        let uri = Url::parse("file:///test.prg").unwrap();
        let document = CurrentDocument::new_mlang(uri, text, MFileSource::module());
        let cursor = Position::new(1, 1);
        let range = Range::new(cursor, cursor);

        assert_eq!(
            format(&document, formatting_options(), range).unwrap(),
            [TextEdit::new(range, String::new())]
        );
    }

    #[test]
    fn range_past_end_of_document_returns_none_not_a_panic() {
        let uri = Url::parse("file:///test.sql").unwrap();
        let text = "select a from t\n";
        let document = CurrentDocument::new_sql(uri, text, SqlFileSource::script());

        // The document only has 2 lines (0 and the trailing empty one); a
        // stale range from a client that hasn't caught up with a recent
        // edit could easily point well past that.
        let range = Range {
            start: Position::new(50, 0),
            end: Position::new(60, 0),
        };

        assert!(format(&document, formatting_options(), range).is_none());
    }

    #[test]
    fn empty_sql_document_does_not_panic() {
        let uri = Url::parse("file:///test.sql").unwrap();
        let text = "";
        let document = CurrentDocument::new_sql(uri, text, SqlFileSource::script());

        let edits = format(&document, formatting_options(), whole_document_range(text))
            .expect("an empty document still produces a (no-op) edit");

        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "");
    }

    #[test]
    fn empty_mlang_document_does_not_panic() {
        let uri = Url::parse("file:///test.prg").unwrap();
        let text = "";
        let document = CurrentDocument::new_mlang(uri, text, MFileSource::module());

        let edits = format(&document, formatting_options(), whole_document_range(text))
            .expect("an empty document still produces a (no-op) edit");

        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "");
    }

    #[test]
    fn malformed_sql_statement_is_kept_verbatim_and_the_rest_formatted() {
        let uri = Url::parse("file:///test.sql").unwrap();
        let text = "select   a from t;\nselect from   where;\n";
        let document = CurrentDocument::new_sql(uri, text, SqlFileSource::script());

        // Only the statement that doesn't parse falls back to its original
        // text; the valid one next to it is still formatted.
        let edits = format(&document, formatting_options(), whole_document_range(text))
            .expect("malformed input should not panic");

        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "select a from t;\nselect from   where;");
    }

    #[test]
    fn xml_formatting_uses_the_editor_indent_size() {
        let uri = Url::parse("file:///doc.rx").unwrap();
        let text = "<root><group name=\"a\"><fields/></group></root>\n";
        let document = CurrentDocument::new_xml(uri, text, XmlFileSource::resource());

        // The editor asks for 3 spaces (the .rx house style); the server honours it.
        let edits = format(
            &document,
            formatting_options_with(3),
            whole_document_range(text),
        )
        .expect("xml document should format");

        assert_eq!(edits.len(), 1);
        // Range formatting omits the document-final newline that whole-file
        // formatting would add.
        assert_eq!(
            edits[0].new_text,
            "<root>\n   <group name=\"a\">\n      <fields/>\n   </group>\n</root>"
        );
    }

    #[test]
    fn xml_formatting_honours_a_four_space_request() {
        let uri = Url::parse("file:///doc.xdic").unwrap();
        let text = "<root><outer><inner/></outer></root>\n";
        let document = CurrentDocument::new_xml(uri, text, XmlFileSource::dictionary());

        let edits = format(
            &document,
            formatting_options_with(4),
            whole_document_range(text),
        )
        .expect("xml document should format");

        assert_eq!(
            edits[0].new_text,
            "<root>\n    <outer>\n        <inner/>\n    </outer>\n</root>"
        );
    }

    #[test]
    fn xml_formatting_leaves_attributes_verbatim() {
        let uri = Url::parse("file:///doc.rx").unwrap();
        // Messy attribute spacing and a list long enough to normally wrap.
        let text = "<root><node   a=\"1\"    b=\"2\" c=\"3\" d=\"4\" e=\"5\" f=\"6\" g=\"7\" h=\"8\" i=\"9\" j=\"10\" k=\"11\" l=\"12\" m=\"13\"/></root>\n";
        let document = CurrentDocument::new_xml(uri, text, XmlFileSource::resource());

        let edits = format(
            &document,
            formatting_options_with(3),
            whole_document_range(text),
        )
        .expect("xml document should format");

        // The tag is reindented, but the attribute region -- including the
        // padding after the tag name -- is untouched.
        assert_eq!(
            edits[0].new_text,
            "<root>\n   <node   a=\"1\"    b=\"2\" c=\"3\" d=\"4\" e=\"5\" f=\"6\" g=\"7\" h=\"8\" i=\"9\" j=\"10\" k=\"11\" l=\"12\" m=\"13\"/>\n</root>"
        );
    }

    #[test]
    fn empty_xml_document_does_not_panic() {
        let uri = Url::parse("file:///doc.rx").unwrap();
        let text = "";
        let document = CurrentDocument::new_xml(uri, text, XmlFileSource::resource());

        let edits = format(&document, formatting_options(), whole_document_range(text))
            .expect("an empty document still produces a (no-op) edit");

        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "");
    }

    #[test]
    fn malformed_xml_does_not_panic() {
        let uri = Url::parse("file:///doc.rx").unwrap();
        let text = "<root><child></root>\n";
        let document = CurrentDocument::new_xml(uri, text, XmlFileSource::resource());

        // The parser recovers; the formatter must not panic on the bogus
        // subtree it produces.
        let edits = format(&document, formatting_options(), whole_document_range(text))
            .expect("malformed input should not panic");

        assert_eq!(edits.len(), 1);
    }

    #[test]
    fn malformed_mlang_recovers_instead_of_panicking() {
        let uri = Url::parse("file:///test.prg").unwrap();
        let text = "var a = ;;;\n";
        let document = CurrentDocument::new_mlang(uri, text, MFileSource::module());

        // mlang's parser has real error recovery (unlike sql's verbatim
        // fallback): it drops the stray extra `;`s and formats what's left.
        let edits = format(&document, formatting_options(), whole_document_range(text))
            .expect("malformed input should not panic");

        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "var a = ;\n");
    }
}
