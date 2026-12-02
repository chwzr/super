//! The tree of a line, from the grammar the parts of the spec name their
//! nodes by.

use std::ops::ControlFlow;

use tree_sitter::{Node, ParseOptions, ParseState, Parser, Tree};

/// The deepest tree the check follows. The walk goes down the tree one
/// call per level, so a tree without a limit could use up the stack. No
/// line a person or an agent writes comes near this depth: a chain of two
/// hundred commands joined by `&&` stays below it.
const MAX_DEPTH: usize = 256;

/// How often the parser may report progress on one text before it is
/// stopped. It reports after every hundred of its steps. The longest line
/// the check reads needs under a thousand reports when it parses without
/// an error, whatever it is made of, so only a text on which the parser
/// goes astray is stopped.
const MAX_REPORTS: usize = 4_000;

/// The tree of `text`, or nothing when the parser gives none, works on the
/// text for too long, or the tree is deeper than the check follows.
pub(crate) fn parse(text: &str) -> Option<Tree> {
    parse_within(text, MAX_REPORTS)
}

/// The tree of `text`, when the parser needs no more than `reports`
/// reports of progress for it and the tree is not too deep.
fn parse_within(text: &str, reports: usize) -> Option<Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_bash::LANGUAGE.into())
        .ok()?;
    let bytes = text.as_bytes();
    let mut left = reports;
    let mut progress = |_: &ParseState| match left.checked_sub(1) {
        Some(fewer) => {
            left = fewer;
            ControlFlow::Continue(())
        }
        None => ControlFlow::Break(()),
    };
    let tree = parser.parse_with_options(
        &mut |offset, _| bytes.get(offset..).unwrap_or_default(),
        None,
        Some(ParseOptions::new().progress_callback(&mut progress)),
    )?;
    (!deeper_than(&tree, MAX_DEPTH)).then_some(tree)
}

/// Whether a node of `tree` lies more than `limit` levels below the root.
/// Goes through the tree with a cursor, without a call per level.
fn deeper_than(tree: &Tree, limit: usize) -> bool {
    let mut cursor = tree.walk();
    let mut depth = 0_usize;
    loop {
        if cursor.goto_first_child() {
            depth += 1;
            if depth > limit {
                return true;
            }
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return false;
            }
            depth -= 1;
        }
    }
}

/// The children of `node` in order, tokens included.
pub(crate) fn children<'tree>(node: Node<'tree>) -> Vec<Node<'tree>> {
    let mut cursor = node.walk();
    node.children(&mut cursor).collect()
}

/// The part of `source` that `node` covers.
pub(crate) fn text<'source>(node: Node<'_>, source: &'source str) -> &'source str {
    source.get(node.byte_range()).unwrap_or_default()
}

/// Whether `node` or a node below it passes `test`.
pub(crate) fn any_node(node: Node<'_>, test: &dyn Fn(Node<'_>) -> bool) -> bool {
    test(node)
        || children(node)
            .into_iter()
            .any(|child| any_node(child, test))
}

/// A text with every backslash taken out and the character after it kept.
pub(crate) fn without_backslashes(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        if character == '\\' {
            if let Some(next) = characters.next() {
                plain.push(next);
            }
        } else {
            plain.push(character);
        }
    }
    plain
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_parses_into_the_nodes_the_spec_names() {
        let source = "cat a.txt | wc -l";
        let tree = parse(source).expect("the line parses");
        let root = tree.root_node();
        assert_eq!(root.kind(), "program");
        let pipeline = children(root)[0];
        assert_eq!(pipeline.kind(), "pipeline");
        let kinds: Vec<&str> = children(pipeline).iter().map(|node| node.kind()).collect();
        assert_eq!(kinds, ["command", "|", "command"]);
        assert_eq!(text(children(pipeline)[2], source), "wc -l");
    }

    #[test]
    fn a_text_the_parser_works_on_for_too_long_gives_no_tree() {
        let line = vec!["ls"; 3_333].join("|");
        assert!(parse_within(&line, 10).is_none());
        assert!(parse_within("ls | wc -l", 10).is_some());
        // The longest line the check reads, made of the shortest words,
        // stays far below the limit.
        let dense = vec!["a"; 5_000].join("|");
        assert!(parse_within(&dense, MAX_REPORTS / 4).is_some());
        assert!(parse(&dense).is_some());
    }

    #[test]
    fn the_tree_of_a_text_read_in_pieces_is_the_tree_of_the_text() {
        let source = "cat <<'EOF' | grep -c \"a $(ls)\"\nhello\nEOF\n";
        let tree = parse(source).expect("the line parses");
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_bash::LANGUAGE.into())
            .expect("the grammar loads");
        let whole = parser.parse(source, None).expect("the line parses");
        assert_eq!(tree.root_node().to_sexp(), whole.root_node().to_sexp());
    }

    #[test]
    fn a_tree_that_is_too_deep_is_not_given() {
        let chain = |commands: usize| vec!["id"; commands].join(" && ");
        assert!(parse(&chain(200)).is_some());
        assert!(parse(&chain(400)).is_none());
        let tree = parse("ls | wc").expect("the line parses");
        assert!(deeper_than(&tree, 3));
        assert!(!deeper_than(&tree, 4));
    }

    #[test]
    fn a_node_below_is_found() {
        let tree = parse("ls && (cd sub; ls)").expect("the line parses");
        assert!(any_node(tree.root_node(), &|node| node.kind() == "subshell"));
        assert!(!any_node(tree.root_node(), &|node| node.kind() == "for_statement"));
    }

    #[test]
    fn a_backslash_goes_and_its_character_stays() {
        assert_eq!(without_backslashes(r"a\ b\\c\"), r"a b\c");
    }
}
