//! A small, error-tolerant Kotlin/Java lexer. Used for syntax colours and the symbol scanner.

use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tok {
    Ident,
    Keyword,
    Str,
    Num,
    Comment,
    Annotation,
    Punct,
}

#[derive(Clone, Debug)]
pub struct Token {
    pub kind: Tok,
    pub range: Range<usize>,
}

pub const KEYWORDS: &[&str] = &[
    "abstract",
    "annotation",
    "as",
    "break",
    "by",
    "catch",
    "class",
    "companion",
    "const",
    "constructor",
    "continue",
    "crossinline",
    "data",
    "do",
    "else",
    "enum",
    "extends",
    "external",
    "false",
    "final",
    "finally",
    "for",
    "fun",
    "get",
    "if",
    "implements",
    "import",
    "in",
    "infix",
    "init",
    "inline",
    "inner",
    "interface",
    "internal",
    "is",
    "lateinit",
    "new",
    "noinline",
    "null",
    "object",
    "open",
    "operator",
    "out",
    "override",
    "package",
    "private",
    "protected",
    "public",
    "reified",
    "return",
    "sealed",
    "set",
    "static",
    "super",
    "suspend",
    "tailrec",
    "this",
    "throw",
    "true",
    "try",
    "typealias",
    "val",
    "value",
    "var",
    "vararg",
    "void",
    "when",
    "where",
    "while",
];

pub fn is_keyword(word: &str) -> bool {
    KEYWORDS.binary_search(&word).is_ok()
}

fn ident_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
}

/// Splits `src` into tokens. Whitespace is dropped. Never fails: unknown bytes become `Punct`.
pub fn lex(src: &str) -> Vec<Token> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let start = i;
        let kind = if c.is_ascii_whitespace() {
            i += 1;
            continue;
        } else if b[i..].starts_with(b"//") {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            Tok::Comment
        } else if b[i..].starts_with(b"/*") {
            i = src[i + 2..].find("*/").map_or(b.len(), |p| i + 2 + p + 2);
            Tok::Comment
        } else if b[i..].starts_with(b"\"\"\"") {
            // it ends at the last three quotes of a run: `"""a""""` holds `a"`
            i = src[i + 3..].find("\"\"\"").map_or(b.len(), |p| {
                let end = i + 3 + p + 3;
                end + b[end..].iter().take_while(|&&q| q == b'"').count()
            });
            Tok::Str
        } else if c == b'"' || c == b'\'' {
            i = skip_quoted(b, i);
            Tok::Str
        } else if c == b'@' && i + 1 < b.len() && ident_char(b[i + 1]) {
            i += 1;
            while i < b.len()
                && (ident_char(b[i]) || (b[i] == b'.' && i + 1 < b.len() && ident_char(b[i + 1])))
            {
                i += 1;
            }
            Tok::Annotation
        } else if c == b'`' {
            i = src[i + 1..].find('`').map_or(b.len(), |p| i + 1 + p + 1);
            Tok::Ident
        } else if c.is_ascii_digit() {
            while i < b.len()
                && (ident_char(b[i])
                    || (b[i] == b'.' && i + 1 < b.len() && b[i + 1].is_ascii_digit()))
            {
                i += 1;
            }
            Tok::Num
        } else if ident_char(c) {
            while i < b.len() && ident_char(b[i]) {
                i += 1;
            }
            if is_keyword(&src[start..i]) {
                Tok::Keyword
            } else {
                Tok::Ident
            }
        } else {
            i += src[i..].chars().next().map_or(1, char::len_utf8);
            Tok::Punct
        };
        out.push(Token {
            kind,
            range: start..i,
        });
    }
    out
}

/// Skips a single-line string or char literal, including `${ ... }` templates with nested braces.
fn skip_quoted(b: &[u8], start: usize) -> usize {
    let quote = b[start];
    let mut i = start + 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'\n' => return i,
            c if c == quote => return i + 1,
            b'$' if quote == b'"' && b.get(i + 1) == Some(&b'{') => {
                i = template_end(b, i + 1) + 1;
            }
            _ => i += 1,
        }
    }
    b.len()
}

/// The `}` that closes the template whose `{` is at `i` (the end of the text when none does).
fn template_end(b: &[u8], mut i: usize) -> usize {
    let mut depth = 0;
    while i < b.len() {
        match b[i] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            b'"' => i = skip_quoted(b, i) - 1,
            // a brace or a quote in a char literal, up to `'\u007D'` (not the `'` of a word)
            b'\'' => {
                let end = skip_quoted(b, i);
                if (3..=8).contains(&(end - i)) && b[end - 1] == b'\'' {
                    i = end - 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    b.len()
}

/// [`lex`] for Kotlin code that looks for names: a string with templates is its fixed pieces, each
/// a `Str` token, with the tokens of the code in `$name` and `${…}` between them (the pieces hold
/// the `$`, `{` and `}`).
pub fn lex_names(src: &str) -> Vec<Token> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    for t in lex(src) {
        if t.kind != Tok::Str || b[t.range.start] != b'"' {
            out.push(t);
            continue;
        }
        let raw = b[t.range.start..].starts_with(b"\"\"\"");
        let mut from = t.range.start;
        let mut i = from + if raw { 3 } else { 1 };
        while i + 1 < t.range.end {
            let (code, next) = match (b[i], b[i + 1]) {
                (b'\\', _) if !raw => {
                    i += 2;
                    continue;
                }
                (b'$', b'{') => {
                    let end = template_end(b, i + 1).min(t.range.end);
                    (i + 2..end.max(i + 2), end)
                }
                (b'$', _) if src[i + 1..].starts_with(|c: char| c.is_alphabetic() || c == '_') => {
                    let name = &src[i + 1..t.range.end];
                    let end = i + 1 + name.find(|c: char| !c.is_alphanumeric() && c != '_').unwrap_or(name.len());
                    (i + 1..end, end)
                }
                _ => {
                    i += 1;
                    continue;
                }
            };
            out.push(Token {
                kind: Tok::Str,
                range: from..code.start,
            });
            out.extend(lex_names(&src[code.clone()]).into_iter().map(|t| Token {
                kind: t.kind,
                range: t.range.start + code.start..t.range.end + code.start,
            }));
            from = next;
            i = next;
        }
        if from < t.range.end {
            out.push(Token {
                kind: Tok::Str,
                range: from..t.range.end,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(src: &str) -> Vec<(Tok, &str)> {
        lex(src)
            .into_iter()
            .map(|t| (t.kind, &src[t.range]))
            .collect()
    }

    #[test]
    fn names_in_string_templates_are_tokens() {
        let names = |src: &str| -> Vec<String> {
            let mut end = 0;
            let toks = lex_names(src);
            for t in &toks {
                assert!(t.range.start >= end && t.range.end <= src.len(), "{src}: {toks:?}");
                end = t.range.end;
            }
            let idents = toks.iter().filter(|t| t.kind == Tok::Ident);
            idents.map(|t| src[t.range.clone()].to_string()).collect()
        };
        assert_eq!(names(r#""a $user b ${x.name} c""#), ["user", "x", "name"]);
        assert_eq!(names(r#""${list.map { "${it.id}" }}!""#), ["list", "map", "it", "id"]);
        assert_eq!(names("\"\"\"$a\n${b(\"}\")} \\$c\"\"\""), ["a", "b", "c"]);
        assert_eq!(names(r#""\$no $5 ${} $" + yes"#), ["yes"]);
        assert_eq!(names("'$' + \"${near"), ["near"]);
        assert_eq!(names("\"$count… $größe€ $_x\""), ["count", "größe", "_x"]);
        assert_eq!(names(r#""${a { it == '}' }} ${b('"', '\'', '\u007D')} $c""#), ["a", "it", "b", "c"]);
        // the text around the code stays a string from its first piece to its last
        let ends = lex_names(r#""${a}""#);
        assert_eq!((ends[0].kind, ends[2].kind, ends.len()), (Tok::Str, Tok::Str, 3));
    }

    #[test]
    fn keywords_are_sorted_for_binary_search() {
        assert!(KEYWORDS.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn lexes_annotations_strings_and_templates() {
        let t = kinds(r#"@Preview(name = "a ${x + "}"} b") fun `odd name`() // c"#);
        assert_eq!(t[0], (Tok::Annotation, "@Preview"));
        assert_eq!(t[4], (Tok::Str, r#""a ${x + "}"} b""#));
        assert_eq!(t[6], (Tok::Keyword, "fun"));
        assert_eq!(t[7], (Tok::Ident, "`odd name`"));
        assert_eq!(t.last().unwrap(), &(Tok::Comment, "// c"));
    }

    #[test]
    fn a_raw_string_ends_at_the_last_three_quotes_of_a_run() {
        let t = kinds("f(\"\"\"a=\"b\"\"\"\") + \"\"\"\"\"\"\"\"");
        assert_eq!(t[2], (Tok::Str, "\"\"\"a=\"b\"\"\"\""));
        assert_eq!(t[3], (Tok::Punct, ")"));
        assert_eq!(t.last().unwrap(), &(Tok::Str, "\"\"\"\"\"\"\"\""));
    }

    #[test]
    fn a_dollar_char_template_then_four_quotes_keeps_the_string_whole() {
        let t = kinds("c(\"\"\"${'$'}d\"\"\"\" in e)");
        assert_eq!(t[2], (Tok::Str, "\"\"\"${'$'}d\"\"\"\""));
        assert_eq!(t[3], (Tok::Keyword, "in"));
    }

    #[test]
    fn unterminated_block_comment_runs_to_end() {
        assert_eq!(
            kinds("a /* b"),
            vec![(Tok::Ident, "a"), (Tok::Comment, "/* b")]
        );
    }
}
