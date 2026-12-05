//! Source-level table acceptance probes.
//!
//! `src/tables.rs` is generated into the disposable crate by
//! `scripts/check-full-integration.py`: it is the production source with the
//! GPUI-only `native` module removed, so no application or workspace state is
//! touched.

#[macro_use]
#[path = "../src/i18n.rs"]
mod i18n;
#[path = "../src/tables.rs"]
mod tables;

use std::ops::Range;
use tables::{TableOp, apply, find_table};

fn splice(text: &str, patch: (Range<usize>, String)) -> String {
    format!(
        "{}{}{}",
        &text[..patch.0.start],
        patch.1,
        &text[patch.0.end..]
    )
}

#[test]
fn exact_patch_preserves_bom_crlf_escaped_pipes_and_suffix() {
    let text = "\u{feff}# 标题\r\n\r\n| Row | 中文 |\r\n| :--- | :---: |\r\n| 1 | 甲\\|乙  |\r\n\r\n[ref]: /链接  \r\n";
    let offset = text.find("甲").unwrap();
    let patch = apply(
        text,
        offset,
        TableOp::SetCell {
            row: 1,
            column: 1,
            text: "已改\\|中文".into(),
        },
    )
    .expect("set-cell should produce a patch");
    assert_eq!(splice(text, patch), text.replace("甲\\|乙", "已改\\|中文"));
}

#[test]
fn blockquote_and_omitted_outer_pipes_stay_local() {
    let text = "> intro\n> A | B\n> --- | ---\n> 一 | 二\noutro\n";
    let patch = apply(text, text.find('二').unwrap(), TableOp::AlignRight).unwrap();
    let edited = splice(text, patch);
    assert!(edited.starts_with("> intro\n> A | B\n"));
    assert!(edited.contains("> --- | ---:"));
    assert!(edited.ends_with("outro\n"));
}

#[test]
fn fenced_code_is_never_treated_as_a_table() {
    let text = "~~~md\n| A | B |\n| --- | --- |\n~~~\n\n| C | D |\n| --- | --- |\n| 1 | 2 |\n";
    assert!(find_table(text, text.find('A').unwrap()).is_err());
    assert_eq!(
        find_table(text, text.find('C').unwrap()).unwrap().columns,
        2
    );
}

#[test]
fn structural_patch_can_be_spliced_into_a_document_prefix_and_suffix() {
    let text = "\u{feff}before\r\n| A | B |\r\n| --- | --- |\r\n| 1 | 2 |\r\nafter\r\n";
    let patch = apply(text, text.find('1').unwrap(), TableOp::InsertRow).unwrap();
    let result = splice(text, patch);
    assert!(result.starts_with("\u{feff}before\r\n"));
    assert!(result.ends_with("\r\nafter\r\n"));
    assert_eq!(
        find_table(&result, result.find('A').unwrap())
            .unwrap()
            .columns,
        2
    );
}

#[test]
fn unsafe_cell_text_is_rejected_without_a_patch() {
    let text = "| A | B |\n| --- | --- |\n| x\\|y | z |\n";
    let table = find_table(text, 2).unwrap();
    assert_eq!(table.columns, 2);
    for unsafe_text in ["line1\nline2", "a|b", "carriage\rreturn"] {
        assert!(
            apply(
                text,
                text.find("x").unwrap(),
                TableOp::SetCell {
                    row: 1,
                    column: 0,
                    text: unsafe_text.into(),
                },
            )
            .is_err(),
            "unsafe cell text {unsafe_text:?} must not produce a source patch"
        );
    }
}
