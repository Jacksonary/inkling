//! Behavioral checks for the shared source/HTML/PDF syntax highlighter.

use inkling_qa_rendering::{highlighted_classes, spans_are_ordered_and_bounded};

#[test]
fn rust_fences_produce_semantic_tokens_without_losing_source() {
    let source = "fn main() {\n    let answer = 42;\n    println!(\"answer = {answer}\");\n}\n";
    let classes = highlighted_classes("rust", source);
    for expected in ["hljs-keyword", "hljs-title", "hljs-number", "hljs-string"] {
        assert!(
            classes.contains(&expected),
            "expected {expected} in {classes:?}"
        );
    }
    assert!(
        spans_are_ordered_and_bounded("rust", source),
        "highlighted spans must be ordered, disjoint, and within the exact source"
    );
}

#[test]
fn unknown_languages_fall_back_without_inventing_tokens() {
    assert!(highlighted_classes("not-a-real-language", "plain <text> & data").is_empty());
}
