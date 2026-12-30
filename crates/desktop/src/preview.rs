use std::fmt::Write as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HighlightKind {
    Plain,
    Key,
    String,
    Number,
    Bool,
    Null,
    Punctuation,
}

/// Split a JSON or plain-text preview into display rows, omitting the empty row
/// after a final newline.
pub fn syntax_lines(text: &str) -> Vec<Vec<(String, HighlightKind)>> {
    if serde_json::from_str::<serde_json::Value>(text).is_err() {
        return text
            .split_terminator('\n')
            .map(|line| vec![(line.to_owned(), HighlightKind::Plain)])
            .collect();
    }

    let mut offset = 0;
    text.split_terminator('\n')
        .map(|line| {
            let spans = highlight_line(line, &text[offset..]);
            offset += line.len() + 1;
            spans
        })
        .collect()
}

fn highlight_line(line: &str, remaining_text: &str) -> Vec<(String, HighlightKind)> {
    use HighlightKind::{Bool, Key, Null, Number, Plain, Punctuation, String as JsonString};

    if line.is_empty() {
        return vec![(String::new(), Plain)];
    }

    // The complete document has already been validated, so tokens other than
    // whitespace stay within this line, and only strings can contain Unicode.
    let mut spans = Vec::new();
    let mut start = 0;
    while start < line.len() {
        let bytes = &line.as_bytes()[start..];
        let (length, kind) = match bytes[0] {
            b'"' => {
                let length = quoted_length(bytes);
                let after_string = &remaining_text[start + length..];
                let kind = if after_string.trim_start().starts_with(':') {
                    Key
                } else {
                    JsonString
                };
                (length, kind)
            }
            b'-' | b'0'..=b'9' => (
                bytes
                    .iter()
                    .take_while(|&&byte| {
                        matches!(byte, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E')
                    })
                    .count(),
                Number,
            ),
            b't' => (4, Bool),
            b'f' => (5, Bool),
            b'n' => (4, Null),
            b'{' | b'}' | b'[' | b']' | b':' | b',' => (1, Punctuation),
            _ => (
                bytes
                    .iter()
                    .take_while(|byte| byte.is_ascii_whitespace())
                    .count(),
                Plain,
            ),
        };
        let end = start + length;
        spans.push((line[start..end].to_owned(), kind));
        start = end;
    }
    spans
}

fn quoted_length(bytes: &[u8]) -> usize {
    let mut quoted = bytes.iter().enumerate().skip(1);
    while let Some((index, byte)) = quoted.next() {
        match byte {
            b'"' => return index + 1,
            b'\\' => {
                quoted.next();
            }
            _ => {}
        }
    }
    bytes.len()
}

/// Format a classic hex dump of at most `max_bytes` bytes.
pub fn format_hex(bytes: &[u8], max_bytes: usize) -> String {
    let shown = bytes.len().min(max_bytes);
    if shown == 0 {
        return String::new();
    }

    let mut output = String::new();
    for (row, chunk) in bytes[..shown].chunks(16).enumerate() {
        if row != 0 {
            output.push('\n');
        }
        let offset = row * 16;
        let _ = write!(output, "{offset:08x} ");
        for column in 0..16 {
            if column == 8 {
                output.push(' ');
            }
            if let Some(byte) = chunk.get(column) {
                let _ = write!(output, " {byte:02x}");
            } else {
                output.push_str("   ");
            }
        }
        output.push_str("  |");
        for &byte in chunk {
            output.push(match byte {
                b' '..=b'~' => char::from(byte),
                _ => '.',
            });
        }
        output.push('|');
    }
    if shown < bytes.len() {
        let _ = write!(output, "\n… truncated at {shown} bytes");
    }
    output
}

/// Detect NULs or a high proportion of control bytes and malformed UTF-8.
pub fn is_binary(bytes: &[u8]) -> bool {
    let mut suspicious = 0;
    let threshold = bytes.len() / 10;
    for &byte in bytes {
        match byte {
            0 => return true,
            b'\t' | b'\n' | b'\r' => {}
            1..=31 | 127 => suspicious += 1,
            _ => {}
        }
        if suspicious > threshold {
            return true;
        }
    }

    let mut remaining = bytes;
    while let Err(error) = std::str::from_utf8(remaining) {
        let invalid = error.valid_up_to();
        let length = error.error_len().unwrap_or(remaining.len() - invalid);
        suspicious += length;
        if suspicious > threshold {
            return true;
        }
        remaining = &remaining[invalid + length..];
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_formats_groups_offsets_padding_and_ascii() {
        let bytes = b"0123456789ABCDEF\x00\xff~";
        assert_eq!(
            format_hex(bytes, bytes.len()),
            concat!(
                "00000000  30 31 32 33 34 35 36 37  38 39 41 42 43 44 45 46  |0123456789ABCDEF|\n",
                "00000010  00 ff 7e                                          |..~|",
            ),
        );
    }

    #[test]
    fn hex_caps_bytes_and_handles_empty_output() {
        assert_eq!(
            format_hex(b"abc", 2),
            "00000000  61 62                                             |ab|\n… truncated at 2 bytes",
        );
        assert_eq!(format_hex(b"abc", 0), "");
        assert_eq!(format_hex(b"", 10), "");
    }

    #[test]
    fn detects_binary_but_accepts_utf8_text() {
        assert!(!is_binary(b""));
        assert!(!is_binary("café\t日本語 🙂\r\n".as_bytes()));
        assert!(!is_binary(b"an isolated byte: \xff"));
        assert!(is_binary(b"a NUL anywhere in a long text string: \0"));
        assert!(is_binary(b"text\x01\x02\x7f"));
        assert!(is_binary(b"\xf0\x9f"));
        assert!(is_binary(b"\xffa\xff"));
    }

    #[test]
    fn highlights_json_tokens_and_escaped_quotes() {
        use HighlightKind::*;

        let text = r#"{"k\"é":"a\\\"b", "values":[-1.2e+3,true,false,null]}"#;
        let rows = syntax_lines(text);
        let spans: Vec<_> = rows[0]
            .iter()
            .map(|(span, kind)| (span.as_str(), *kind))
            .collect();
        assert_eq!(
            spans,
            [
                ("{", Punctuation),
                (r#""k\"é""#, Key),
                (":", Punctuation),
                (r#""a\\\"b""#, String),
                (",", Punctuation),
                (" ", Plain),
                (r#""values""#, Key),
                (":", Punctuation),
                ("[", Punctuation),
                ("-1.2e+3", Number),
                (",", Punctuation),
                ("true", Bool),
                (",", Punctuation),
                ("false", Bool),
                (",", Punctuation),
                ("null", Null),
                ("]", Punctuation),
                ("}", Punctuation),
            ],
        );
    }

    #[test]
    fn preserves_multiline_json_and_keys_with_colons_on_later_rows() {
        let text = "{\r\n \"key\"\n : \"日\"\n\n}\n";
        let rows = syntax_lines(text);
        let lines: Vec<String> = rows
            .iter()
            .map(|row| row.iter().map(|(span, _)| span.as_str()).collect())
            .collect();
        assert_eq!(lines, ["{\r", " \"key\"", " : \"日\"", "", "}"]);
        assert_eq!(rows[1][1].1, HighlightKind::Key);
        assert_eq!(rows[2][3].1, HighlightKind::String);
    }

    #[test]
    fn uses_plain_spans_for_non_json_and_handles_empty_rows() {
        assert!(syntax_lines("").is_empty());
        assert_eq!(
            syntax_lines("{broken}\r\n\ncafé\n"),
            [
                vec![("{broken}\r".to_owned(), HighlightKind::Plain)],
                vec![(String::new(), HighlightKind::Plain)],
                vec![("café".to_owned(), HighlightKind::Plain)],
            ],
        );
        assert_eq!(
            syntax_lines("\"standalone\""),
            [vec![("\"standalone\"".to_owned(), HighlightKind::String)]],
        );
    }

    #[test]
    fn highlights_a_large_unicode_string() {
        let text = format!("\"{}\"", "語".repeat(100_000));
        assert_eq!(syntax_lines(&text), [vec![(text, HighlightKind::String)]],);
    }
}
