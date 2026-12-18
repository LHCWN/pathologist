use std::ops::Range;

/// Recognize the package header before parsing TypeScript-shaped declarations.
/// Keep its byte range so callers can mask it without moving source positions.
pub(crate) fn package_header(source: &str) -> Option<(String, Range<usize>)> {
    let mut rest = source.strip_prefix('\u{feff}').unwrap_or(source);
    loop {
        rest = rest.trim_start();
        if let Some(comment) = rest.strip_prefix("//") {
            rest = comment.split_once('\n')?.1;
        } else if let Some(comment) = rest.strip_prefix("/*") {
            rest = comment.split_once("*/")?.1;
        } else {
            break;
        }
    }
    let start = source.len() - rest.len();
    let name = rest.strip_prefix("package")?;
    if !name.starts_with(char::is_whitespace) {
        return None;
    }
    let (name, _) = name.split_once(';')?;
    let components: Vec<_> = name.split('.').map(str::trim).collect();
    if !components.iter().all(|component| {
        let mut chars = component.chars();
        chars.next().is_some_and(|c| c == '_' || c.is_alphabetic())
            && chars.all(|c| c == '_' || c.is_alphanumeric())
    }) {
        return None;
    }
    let end = start + "package".len() + name.len() + 1;
    Some((components.join("."), start..end))
}

/// Source rewritten for the grammar while preserving every byte offset.
#[derive(Debug, Clone, Default)]
pub struct NormalizedSource {
    pub text: String,
    /// Byte ranges of `native` declaration modifiers in `text`.
    pub native_ranges: Vec<Range<usize>>,
}

/// Recover ArkTS declarations from a TypeScript grammar. Inspect syntax tokens
/// so comments, regular expressions, strings and template text stay intact.
pub fn normalize(source: &str, tree: &tree_sitter::Tree) -> NormalizedSource {
    let mut tokens = Vec::new();
    let mut cursor = tree.walk();
    loop {
        if cursor.node().kind() != "comment" && cursor.goto_first_child() {
            continue;
        }
        let node = cursor.node();
        if node.kind() != "comment" && !node.is_missing() {
            tokens.push(node);
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return replace_modifiers(source, &tokens);
            }
        }
    }
}

fn replace_modifiers(source: &str, tokens: &[tree_sitter::Node<'_>]) -> NormalizedSource {
    let mut text = source.as_bytes().to_vec();
    let mut ranges = Vec::new();
    for (index, &token) in tokens.iter().enumerate() {
        if !matches!(
            token.kind(),
            "identifier" | "property_identifier" | "native" | "ERROR"
        ) || &source[token.byte_range()] != "native"
        {
            continue;
        }
        let Some(next) = tokens.get(index + 1) else {
            continue;
        };
        if token.end_position().row != next.start_position().row {
            continue;
        }
        let member = tokens[index + 1..]
            .iter()
            .skip_while(|node| matches!(&source[node.byte_range()], "static" | "async"))
            .take(2)
            .map(|node| node.kind())
            .collect::<Vec<_>>();
        let class_member = matches!(
            member.as_slice(),
            ["identifier" | "property_identifier", "(" | "<"]
        ) && in_class_body(token);
        if next.kind() == "function" || class_member {
            let range = token.byte_range();
            text[range.clone()].fill(b' ');
            ranges.push(range);
        }
    }
    NormalizedSource {
        text: String::from_utf8(text).expect("normalization preserves UTF-8"),
        native_ranges: ranges,
    }
}

fn in_class_body(mut node: tree_sitter::Node<'_>) -> bool {
    while let Some(parent) = node.parent() {
        match parent.kind() {
            "class_body" | "struct_body" => return true,
            "statement_block" | "program" => return false,
            _ => node = parent,
        }
    }
    false
}

/// Whether a `native` modifier is written immediately before `offset`.
pub fn native_before(source: &str, ranges: &[Range<usize>], offset: usize) -> bool {
    ranges
        .iter()
        .any(|range| range.end <= offset && source.get(range.end..offset).is_some_and(only_trivia))
}

fn only_trivia(mut text: &str) -> bool {
    loop {
        text = text.trim_start();
        if text.is_empty() {
            return true;
        }
        if let Some(comment) = text.strip_prefix("/*") {
            let Some((_, rest)) = comment.split_once("*/") else {
                return false;
            };
            text = rest;
        } else if let Some(comment) = text.strip_prefix("//") {
            text = comment.split_once('\n').map_or("", |(_, rest)| rest);
        } else {
            return false;
        }
    }
}

/// Whether a `native` modifier is written inside `start..end`.
pub fn native_within(ranges: &[Range<usize>], start: usize, end: usize) -> bool {
    ranges
        .iter()
        .any(|range| range.start >= start && range.end <= end)
}

/// Byte offsets of every line start, used to convert tree-sitter byte columns
/// to character columns.
pub(crate) fn line_starts(source: &str) -> Vec<usize> {
    let mut starts = vec![0];
    for (index, byte) in source.bytes().enumerate() {
        if byte == b'\n' {
            starts.push(index + 1);
        }
    }
    starts
}

/// Convert a 0-based tree-sitter byte column to trace's 1-based character
/// column. Tree-sitter reports UTF-8 byte offsets inside a line.
pub(crate) fn char_column(
    source: &str,
    line_starts: &[usize],
    row: usize,
    byte_column: usize,
) -> u32 {
    let Some(start) = line_starts.get(row).copied() else {
        return 1;
    };
    let line = source.get(start..).unwrap_or("");
    let mut end = byte_column.min(line.len());
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    line[..end].chars().count() as u32 + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_only_whole_word_native() {
        let source = "export native function f(): void {}\nconst constructor = 1; // native\nconst s = 'native';\n";
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_arkts::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        let normalized = normalize(source, &tree);
        assert_eq!(normalized.text.len(), source.len());
        assert!(!normalized.text.contains(" native "));
        assert!(normalized.text.contains("constructor"));
        assert_eq!(normalized.native_ranges.len(), 1);
        assert_eq!(&source[normalized.native_ranges[0].clone()], "native");
    }

    #[test]
    fn preserves_utf8_offsets() {
        let source = "// привет\nnative function f() {}\n";
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_arkts::LANGUAGE.into())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        let normalized = normalize(source, &tree);
        assert_eq!(normalized.text.len(), source.len());
        assert_eq!(normalized.native_ranges.len(), 1);
        assert!(normalized.text.contains("function f"));
    }

    #[test]
    fn converts_byte_columns_to_character_columns() {
        let source = "你好 x\nplain\n";
        let starts = line_starts(source);
        assert_eq!(char_column(source, &starts, 0, 0), 1);
        assert_eq!(char_column(source, &starts, 0, "你好 ".len()), 4);
        assert_eq!(char_column(source, &starts, 1, 0), 1);
        assert_eq!(char_column(source, &starts, 1, 2), 3);
    }
}
