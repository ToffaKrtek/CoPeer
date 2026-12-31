//! Tests for the CRDT document wrapper (tasks 3.2–3.4).
//!
//! Convergence scenarios follow TASKS.md 3.3: after all operations are applied,
//! every replica must produce identical `export()` bytes.

use crdt::{
    AttrValue, Attrs, Document, ATTR_BOLD, ATTR_CODE, ATTR_HEADING, ATTR_ITALIC, ATTR_LINK,
    ATTR_LIST, ATTR_STRIKE, ATTR_UNDERLINE,
};
use loro::{LoroValue, TextDelta};

const BASE: &str = "Hello world";

/// Build a fresh document with the base text.
///
/// Two separate calls produce **independent** histories (different container
/// ids), so incremental updates cannot be merged across them. Convergence
/// tests must instead fork replicas from a single shared base snapshot via
/// [`base_replica`].
fn base_doc() -> Document {
    let doc = Document::new();
    doc.insert(0, BASE, &Attrs::new()).unwrap();
    doc
}

/// Persist `base` to a snapshot and re-load it, producing a replica that
/// shares the exact same container history. Remote operations applied on one
/// replica are applicable and convergent on the other.
fn base_replica(base: &Document) -> Document {
    let snap = base.save().expect("base snapshot");
    Document::load(&snap).expect("load base replica")
}

/// Rich-text state as (chunk, attributes) pairs for assertions.
fn segments(doc: &Document) -> Vec<(String, Vec<(String, AttrValue)>)> {
    doc.delta()
        .into_iter()
        .map(|seg| match seg {
            TextDelta::Insert {
                insert,
                attributes,
            } => {
                let attrs = attributes
                    .map(|map| {
                        map.into_iter()
                            .map(|(k, v)| {
                                let av = match v {
                                    LoroValue::Bool(b) => AttrValue::Bool(b),
                                    LoroValue::String(s) => {
                                        AttrValue::Str(s.as_str().to_owned())
                                    }
                                    other => panic!("unexpected attribute value: {other:?}"),
                                };
                                (k, av)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                (insert, attrs)
            }
            other => panic!("unexpected delta segment in current state: {other:?}"),
        })
        .collect()
}

fn attr<'a>(keys_and_values: &'a [(String, AttrValue)], key: &str) -> Option<&'a AttrValue> {
    keys_and_values
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

// ---------------------------------------------------------------------------
// Task 3.2 — basic operations
// ---------------------------------------------------------------------------

#[test]
fn insert_at_start_and_middle() {
    let doc = base_doc();
    assert_eq!(doc.text(), BASE);

    doc.insert(0, ">> ", &Attrs::new()).unwrap();
    assert_eq!(doc.text(), ">> Hello world");

    // Insert "brave " right before "world" (index 9 in the 14-char string).
    doc.insert(9, "brave ", &Attrs::new()).unwrap();
    assert_eq!(doc.text(), ">> Hello brave world");
    assert_eq!(doc.len(), ">> Hello brave world".chars().count());
}

#[test]
fn insert_with_unicode_positions() {
    let doc = Document::new();
    doc.insert(0, "Привет", &Attrs::new()).unwrap();
    // Positions are Unicode scalar indices, not UTF-8 bytes.
    doc.insert(6, ", мир", &Attrs::new()).unwrap();
    assert_eq!(doc.text(), "Привет, мир");
    assert_eq!(doc.len(), 11);
}

#[test]
fn delete_range() {
    let doc = base_doc();
    doc.delete(0, 6).unwrap(); // "Hello "
    assert_eq!(doc.text(), "world");

    doc.delete(2, 1).unwrap(); // 'r'
    assert_eq!(doc.text(), "wold");
}

#[test]
fn insert_with_attributes() {
    let doc = Document::new();
    doc.insert(0, "bold text", &Attrs::bold()).unwrap();
    doc.insert(9, " + link", &Attrs::link("https://example.com"))
        .unwrap();

    let segs = segments(&doc);
    assert_eq!(segs.len(), 2);
    assert_eq!(segs[0].0, "bold text");
    assert_eq!(attr(&segs[0].1, ATTR_BOLD), Some(&AttrValue::Bool(true)));
    assert_eq!(segs[1].0, " + link");
    assert_eq!(
        attr(&segs[1].1, ATTR_LINK),
        Some(&AttrValue::Str("https://example.com".to_string()))
    );
}

#[test]
fn format_and_unformat() {
    let doc = Document::new();
    doc.insert(0, "HelloWorld", &Attrs::new()).unwrap();
    doc.format(0, 5, &Attrs::bold()).unwrap(); // "Hello"
    doc.format(5, 5, &Attrs::italic()).unwrap(); // "World"

    let segs = segments(&doc);
    assert_eq!(segs.len(), 2);
    assert_eq!(segs[0].0, "Hello");
    assert_eq!(segs[0].1, vec![(ATTR_BOLD.to_string(), AttrValue::Bool(true))]);
    assert_eq!(segs[1].0, "World");
    assert_eq!(segs[1].1, vec![(ATTR_ITALIC.to_string(), AttrValue::Bool(true))]);

    // Remove bold from "Hello"; italic on "World" must be untouched.
    doc.unformat(0, 5, &[ATTR_BOLD]).unwrap();
    let segs = segments(&doc);
    assert_eq!(segs.len(), 2);
    assert_eq!(segs[0].0, "Hello");
    assert!(segs[0].1.is_empty());
    assert_eq!(segs[1].0, "World");
    assert_eq!(attr(&segs[1].1, ATTR_ITALIC), Some(&AttrValue::Bool(true)));
}

#[test]
fn apply_remote_operation() {
    let base = base_doc();
    let a = base_replica(&base);
    let b = base_replica(&base);

    let op = a.insert(5, "!", &Attrs::new()).unwrap();
    b.apply_remote(&op).unwrap();
    assert_eq!(b.text(), "Hello! world");

    let op = a.format(0, 5, &Attrs::bold()).unwrap();
    b.apply_remote(&op).unwrap();
    let segs = segments(&b);
    assert_eq!(attr(&segs[0].1, ATTR_BOLD), Some(&AttrValue::Bool(true)));
}

#[test]
fn out_of_range_operations_are_errors() {
    let doc = base_doc();
    assert!(doc.insert(100, "x", &Attrs::new()).is_err());
    assert!(doc.delete(0, 100).is_err());
    assert!(doc.format(0, 100, &Attrs::bold()).is_err());
}

// ---------------------------------------------------------------------------
// Task 3.3 — convergence and idempotency (>= 5 scenarios)
// ---------------------------------------------------------------------------

/// Scenario 1: two nodes insert at the same position simultaneously.
#[test]
fn concurrent_insert_same_position() {
    let base = base_doc();
    let a = base_replica(&base);
    let b = base_replica(&base);

    let op_a = a.insert(5, " AAA", &Attrs::new()).unwrap();
    let op_b = b.insert(5, " BBB", &Attrs::new()).unwrap();

    a.apply_remote(&op_b).unwrap();
    b.apply_remote(&op_a).unwrap();

    assert_eq!(a.export(), b.export(), "exports must match byte-for-byte");
    assert_eq!(a.text(), b.text());
}

/// Scenario 2: one node deletes, the other formats the same range.
#[test]
fn delete_vs_format_same_range() {
    let base = base_doc();
    let a = base_replica(&base);
    let b = base_replica(&base);

    let op_del = a.delete(0, 5).unwrap(); // delete "Hello"
    let op_fmt = b.format(0, 5, &Attrs::bold()).unwrap(); // bold "Hello"

    a.apply_remote(&op_fmt).unwrap();
    b.apply_remote(&op_del).unwrap();

    assert_eq!(a.export(), b.export());
    assert_eq!(a.text(), " world");
}

/// Scenario 3: applying the same operation twice changes nothing.
#[test]
fn idempotent_apply() {
    let base = base_doc();
    let a = base_replica(&base);
    let b = base_replica(&base);

    let op = a.insert(5, "!", &Attrs::new()).unwrap();
    b.apply_remote(&op).unwrap();
    let once = (b.text(), b.export());

    b.apply_remote(&op).unwrap();
    b.apply_remote(&op).unwrap();
    assert_eq!((b.text(), b.export()), once);
    assert_eq!(a.export(), b.export());
}

/// Scenario 4: three nodes with mixed edits, full-mesh exchange.
#[test]
fn three_node_mesh() {
    let base = base_doc();
    let nodes = [base_replica(&base), base_replica(&base), base_replica(&base)];
    let mut outboxes: [Vec<Vec<u8>>; 3] = [Vec::new(), Vec::new(), Vec::new()];

    outboxes[0].push(nodes[0].insert(5, " AAA", &Attrs::new()).unwrap());
    outboxes[0].push(nodes[0].format(0, 3, &Attrs::bold()).unwrap());
    outboxes[1].push(nodes[1].delete(0, 5).unwrap());
    outboxes[1].push(nodes[1].insert(0, "BBB", &Attrs::bold()).unwrap());
    outboxes[2].push(nodes[2].insert(11, " CCC", &Attrs::italic()).unwrap());

    for i in 0..3 {
        for j in 0..3 {
            if i != j {
                for op in &outboxes[j] {
                    nodes[i].apply_remote(op).unwrap();
                }
            }
        }
    }

    assert_eq!(nodes[0].export(), nodes[1].export());
    assert_eq!(nodes[1].export(), nodes[2].export());
}

/// Scenario 5: operations applied out of order still converge.
#[test]
fn out_of_order_application() {
    let base = base_doc();
    let a = base_replica(&base);
    let b = base_replica(&base);

    let op1 = a.insert(5, " one", &Attrs::new()).unwrap();
    let op2 = a.insert(9, " two", &Attrs::new()).unwrap(); // anchored inside op1's text
    let op3 = b.delete(0, 5).unwrap();

    // b receives op2 before its dependency op1.
    b.apply_remote(&op2).unwrap();
    b.apply_remote(&op1).unwrap();
    b.apply_remote(&op3).unwrap();
    a.apply_remote(&op3).unwrap();

    assert_eq!(a.export(), b.export());
}

/// Scenario 6: concurrent formatting with different attributes.
#[test]
fn concurrent_format_different_attrs() {
    let base = base_doc();
    let a = base_replica(&base);
    let b = base_replica(&base);

    let op_bold = a.format(0, 5, &Attrs::bold()).unwrap();
    let op_italic = b.format(0, 5, &Attrs::italic()).unwrap();

    a.apply_remote(&op_italic).unwrap();
    b.apply_remote(&op_bold).unwrap();

    assert_eq!(a.export(), b.export());
    let segs = segments(&a);
    assert_eq!(segs[0].0, "Hello");
    assert_eq!(attr(&segs[0].1, ATTR_BOLD), Some(&AttrValue::Bool(true)));
    assert_eq!(attr(&segs[0].1, ATTR_ITALIC), Some(&AttrValue::Bool(true)));
}

/// Task 2.3: the full mark set the toolbar can produce (bold, italic,
/// underline, strike, code, link, heading level) converges across replicas
/// forked from a shared base.
#[test]
fn all_marks_converge() {
    let base = base_doc();
    let a = base_replica(&base);
    let b = base_replica(&base);

    let marks = Attrs::new()
        .with_bool(ATTR_BOLD, true)
        .with_bool(ATTR_ITALIC, true)
        .with_bool(ATTR_UNDERLINE, true)
        .with_bool(ATTR_STRIKE, true)
        .with_bool(ATTR_CODE, true)
        .with_str(ATTR_LINK, "https://example.com")
        .with_str(ATTR_HEADING, "2");

    let op = a.format(0, 5, &marks).unwrap();
    b.apply_remote(&op).unwrap();

    assert_eq!(a.export(), b.export(), "exports must match byte-for-byte");

    let segs = segments(&a);
    assert_eq!(segs[0].0, "Hello");
    for key in [
        ATTR_BOLD,
        ATTR_ITALIC,
        ATTR_UNDERLINE,
        ATTR_STRIKE,
        ATTR_CODE,
    ] {
        assert_eq!(
            attr(&segs[0].1, key),
            Some(&AttrValue::Bool(true)),
            "missing mark {key}"
        );
    }
    assert_eq!(
        attr(&segs[0].1, ATTR_LINK),
        Some(&AttrValue::Str("https://example.com".to_string()))
    );
    assert_eq!(
        attr(&segs[0].1, ATTR_HEADING),
        Some(&AttrValue::Str("2".to_string()))
    );
}

/// Task 2.3: unformat removes a single mark key and leaves the others intact,
/// and the result converges.
#[test]
fn unformat_single_mark_converges() {
    let base = base_doc();
    let a = base_replica(&base);
    let b = base_replica(&base);

    let op = a
        .format(
            0,
            5,
            &Attrs::new()
                .with_bool(ATTR_BOLD, true)
                .with_bool(ATTR_UNDERLINE, true),
        )
        .unwrap();
    b.apply_remote(&op).unwrap();

    let op = a.unformat(0, 5, &[ATTR_UNDERLINE]).unwrap();
    b.apply_remote(&op).unwrap();

    assert_eq!(a.export(), b.export());
    let segs = segments(&a);
    assert_eq!(attr(&segs[0].1, ATTR_BOLD), Some(&AttrValue::Bool(true)));
    assert_eq!(attr(&segs[0].1, ATTR_UNDERLINE), None);
}

/// Task 2.3: marks applied through `insert` (the path the frontend uses for
/// typed text) survive replication too.
#[test]
fn inserted_marks_converge() {
    let base = base_doc();
    let a = base_replica(&base);
    let b = base_replica(&base);

    let op = a
        .insert(11, " new", &Attrs::new().with_bool(ATTR_STRIKE, true))
        .unwrap();
    b.apply_remote(&op).unwrap();

    assert_eq!(a.export(), b.export());
    assert_eq!(a.text(), "Hello world new");
    let segs = segments(&a);
    assert_eq!(segs[1].0, " new");
    assert_eq!(
        attr(&segs[1].1, ATTR_STRIKE),
        Some(&AttrValue::Bool(true))
    );
}

/// export() is deterministic: same visible state -> same bytes, and a state
/// change is always reflected.
#[test]
fn export_is_deterministic_and_state_dependent() {
    let a = base_doc();
    let b = base_doc();
    assert_eq!(a.export(), b.export());

    a.format(0, 5, &Attrs::bold()).unwrap();
    assert_ne!(a.export(), b.export());

    let c = base_doc();
    c.format(0, 5, &Attrs::bold()).unwrap();
    assert_eq!(a.export(), c.export());
}

// ---------------------------------------------------------------------------
// Task 3.4 — snapshot export/import
// ---------------------------------------------------------------------------

#[test]
fn save_load_roundtrip() {
    let doc = base_doc();
    doc.format(0, 5, &Attrs::bold()).unwrap();
    doc.insert(11, "!", &Attrs::new()).unwrap();

    let bytes = doc.save().unwrap();
    let loaded = Document::load(&bytes).unwrap();

    assert_eq!(loaded.text(), doc.text());
    assert_eq!(loaded.export(), doc.export());

    // A loaded document can keep working and stays in sync with the original.
    let other = Document::load(&bytes).unwrap();
    let op = loaded.insert(12, "?", &Attrs::new()).unwrap();
    other.apply_remote(&op).unwrap();
    assert_eq!(loaded.export(), other.export());
    assert_eq!(loaded.text(), "Hello world!?");
}

#[test]
fn snapshot_of_10kb_text_is_below_100kb() {
    let doc = Document::new();
    let chunk: String = (0..100)
        .map(|i| (b'a' + (i % 26) as u8) as char)
        .collect();
    let mut pos = 0;
    for _ in 0..100 {
        doc.insert(pos, &chunk, &Attrs::new()).unwrap();
        pos += chunk.len();
    }
    assert_eq!(doc.len(), 10_000);

    let snapshot = doc.save().unwrap();
    assert!(
        snapshot.len() < 100 * 1024,
        "snapshot too big: {} bytes",
        snapshot.len()
    );

    let loaded = Document::load(&snapshot).unwrap();
    assert_eq!(loaded.text(), doc.text());
}

/// Task 2.4: a snapshot carries marks and the heading level, so a reloaded
/// document has identical text and formatting.
#[test]
fn save_load_preserves_marks_and_heading() {
    let doc = Document::new();
    doc.insert(0, "Title", &Attrs::heading("2")).unwrap();
    doc.insert(5, " body", &Attrs::new()).unwrap();
    doc.format(
        5,
        5,
        &Attrs::new()
            .with_bool(ATTR_BOLD, true)
            .with_str(ATTR_LINK, "https://example.com"),
    )
    .unwrap();

    let bytes = doc.save().unwrap();
    let loaded = Document::load(&bytes).unwrap();

    assert_eq!(loaded.text(), doc.text());
    assert_eq!(loaded.export(), doc.export());

    let segs = segments(&loaded);
    assert_eq!(segs[0].0, "Title");
    assert_eq!(
        attr(&segs[0].1, ATTR_HEADING),
        Some(&AttrValue::Str("2".to_string()))
    );
    assert_eq!(segs[1].0, " body");
    assert_eq!(
        attr(&segs[1].1, ATTR_BOLD),
        Some(&AttrValue::Bool(true))
    );
    assert_eq!(
        attr(&segs[1].1, ATTR_LINK),
        Some(&AttrValue::Str("https://example.com".to_string()))
    );

    // The reloaded document keeps working and stays convergent with the source.
    let op = loaded.insert(10, "!", &Attrs::new()).unwrap();
    doc.apply_remote(&op).unwrap();
    assert_eq!(loaded.export(), doc.export());
    assert_eq!(loaded.text(), "Title body!");
}

#[test]
fn load_rejects_corrupted_snapshot() {
    let doc = base_doc();
    let bytes = doc.save().unwrap();
    let truncated = &bytes[..bytes.len() / 2];
    assert!(Document::load(truncated).is_err());
}

/// Task 3.1: HTML export wraps marks and heading blocks in tags; plain export
/// is tag-free.
#[test]
fn export_html_wraps_marks_and_heading_export_text_is_plain() {
    let doc = Document::new();
    let text = "Привет мир https://example.com";
    doc.insert(0, text, &Attrs::new()).unwrap();

    // Heading level 2 over the whole document (mark, not a node — task 2.3).
    doc.format(0, text.chars().count(), &Attrs::heading("2")).unwrap();
    // Bold over "мир".
    let hello_space = "Привет ".chars().count();
    let world_len = "мир".chars().count();
    doc.format(hello_space, world_len, &Attrs::bold()).unwrap();
    // Link over the URL.
    let url_start = "Привет мир ".chars().count();
    let url_len = "https://example.com".chars().count();
    doc.format(url_start, url_len, &Attrs::link("https://example.com")).unwrap();

    let html = doc.export_html();
    assert!(html.contains("<h2>"), "html missing <h2>: {html}");
    assert!(html.contains("</h2>"), "html missing </h2>: {html}");
    assert!(html.contains("<strong>"), "html missing <strong>: {html}");
    assert!(html.contains("</strong>"), "html missing </strong>: {html}");
    assert!(
        html.contains(r#"<a href="https://example.com">"#),
        "html missing link: {html}"
    );
    assert!(!html.contains("<p>"), "heading-only doc must not emit <p>: {html}");

    let plain = doc.export_text();
    assert_eq!(plain, text);
    assert!(!plain.contains('<') && !plain.contains('>'));
}

/// Task 2.5: wrap_list stores the `list` attribute and export_html emits
/// `<ul>`/`<ol>` blocks (one `<li>` per contiguous run in the flat model).
#[test]
fn wrap_list_bullet_renders_ul_and_unwrap_restores_paragraph() {
    let doc = base_doc();
    doc.delete(0, BASE.chars().count()).unwrap();
    let items = "milk\\neggs";
    doc.insert(0, items, &Attrs::new()).unwrap();

    doc.wrap_list(0, items.chars().count(), "bullet").unwrap();
    let html = doc.export_html();
    assert!(html.contains("<ul>"), "bullet list must emit <ul>: {html}");
    assert!(html.contains("</ul>"), "bullet list must emit </ul>: {html}");
    assert!(
        html.contains("<li>") && html.contains("</li>"),
        "list body must be wrapped in <li>: {html}"
    );
    assert!(html.contains("milk") && html.contains("eggs"), "list text survives export: {html}");
    assert!(!html.contains("<p>"), "wrapped run must not emit <p>: {html}");

    // Segment view: the `list` attribute really landed on the range.
    let segs = segments(&doc);
    assert_eq!(
        attr(&segs[0].1, ATTR_LIST),
        Some(&AttrValue::Str("bullet".to_string())),
        "list attr must be present on the wrapped range"
    );

    doc.unwrap_list(0, items.chars().count()).unwrap();
    let restored = doc.export_html();
    assert!(restored.contains("<p>"), "unwrapped text must return to <p>: {restored}");
    assert!(!restored.contains("<ul>"), "no <ul> after unwrap: {restored}");
    assert_eq!(
        attr(&segments(&doc)[0].1, ATTR_LIST),
        None,
        "list attr must be gone after unwrap"
    );
}

/// Task 2.5: ordered kind maps to `<ol>`.
#[test]
fn ordered_list_renders_ol() {
    let doc = Document::new();
    doc.insert(0, "one", &Attrs::new()).unwrap();
    doc.wrap_list(0, 3, "ordered").unwrap();

    let html = doc.export_html();
    assert!(html.contains("<ol>") && html.contains("</ol>"), "ordered list must emit <ol>: {html}");
    assert!(!html.contains("<ul>"), "ordered list must not emit <ul>: {html}");
}

/// Task 2.5: convergence — wrap_list bytes from one forked replica apply
/// cleanly on the other and fingerprints match.
#[test]
fn wrap_list_converges_across_forked_replicas() {
    let base = base_doc();
    let a = base_replica(&base);
    let b = base_replica(&base);

    let bytes = a.wrap_list(0, BASE.chars().count(), "bullet").unwrap();
    b.apply_remote(&bytes).unwrap();
    let a_html = a.export_html();
    let b_html = b.export_html();
    assert_eq!(a_html, b_html, "mirror lists must converge to the same HTML");
    assert!(a.export() == b.export(), "raw fingerprints must match too");

    // Idempotence: re-applying the same wrap changes nothing.
    b.apply_remote(&bytes).unwrap();
    assert_eq!(b.export_html(), a_html);
}

/// Task 2.5: a range mid-text can be wrapped; outside the range stays plain.
#[test]
fn wrap_list_partial_range_only_marks_run() {
    let doc = base_doc();
    let total = BASE.chars().count();
    // Wrap "Hello" (0..5), leave " world" plain.
    doc.wrap_list(0, 5, "bullet").unwrap();
    let html = doc.export_html();
    assert!(
        html.contains("<ul>") && html.contains("Hello</li>"),
        "wrapped run must become <ul><li>: {html}"
    );
    assert!(html.contains("<p> world</p>"), "plain run must remain <p>: {html}");
    let segs = segments(&doc);
    let list_on_hello = segs.iter().any(|(t, a)| t.contains("Hello") && attr(a, ATTR_LIST).is_some());
    assert!(list_on_hello, "`list` attr must sit on the Hello run");
    doc.unwrap_list(0, 5).unwrap();
    assert!(!doc.export_html().contains("<ul>"), "unwrap must remove the list: {html:?}");
}