use rustcodegraph::extraction::tree_sitter::extract_from_source;
use rustcodegraph::types::{EdgeProvenance, Language, NodeKind, ReferenceKind, Visibility};

use rustcodegraph::extraction::grammars::{detect_language, get_parser, language_key};

#[test]
fn blood_native_grammar() {
    let language = detect_language("sample.blood", None);
    assert_eq!(language_key(&language), "blood");
    let mut parser = get_parser(language).unwrap();
    let tree = parser.parse("pub fn read() { fetch() }", None).unwrap();
    assert!(!tree.root_node.has_error);
    assert_eq!(tree.root_node.node_type, "source_file");
}

#[test]
fn blood_graph_extracts_declarations() {
    use rustcodegraph::extraction::tree_sitter::TreeSitterExtractor;
    let source = "struct Reader {}\npub fn read() { fetch() }";
    let graph = TreeSitterExtractor::new("sample.blood", source, None).extract();
    assert!(graph.nodes.iter().any(|n| n.name == "Reader"));
    assert!(
        graph
            .nodes
            .iter()
            .any(|n| n.name == "read" && n.is_exported == Some(true))
    );
    assert!(
        graph
            .unresolved_references
            .iter()
            .any(|r| r.reference_name == "fetch")
    );
}

// Match the BloodCodeGraph fixtures, including byte columns and source order.
const READER: &str = r##"namespace demo.core
pub linear struct Reader { priv raw: u64 }
pub fn Reader.load(r: Reader) -> str
    needs { std.sys.Fs } fails { std.sys.IoError } {
    // ghost()
    let fixture = r#"fn fake() { hidden() }"#
    if ready() { return lib.decode<str>(fetch()) }
    "ignored()"
}
priv fn ready() -> bool { true }
"##;

#[test]
fn receiver_scope_effect_sets_and_nested_calls() {
    let graph = extract_from_source("reader.blood", READER, None, None);
    assert!(graph.errors.is_empty());
    let nodes = &graph.nodes;
    assert_eq!(nodes.len(), 4);
    let method = &nodes[2];
    assert_eq!(nodes[1].kind, NodeKind::Struct);
    assert_eq!(method.kind, NodeKind::Method);
    assert_eq!(method.qualified_name, "demo.core::Reader::load");
    assert_eq!((method.start_line, method.end_line), (3, 9));
    assert_eq!(
        method.signature.as_deref(),
        Some(
            "pub fn Reader.load(r: Reader) -> str\n    needs { std.sys.Fs } fails { std.sys.IoError }"
        )
    );
    assert_eq!(method.is_exported, Some(true));
    assert_eq!(method.visibility, Some(Visibility::Public));
    assert_eq!(nodes[3].visibility, Some(Visibility::Private));
    assert_eq!(graph.edges[1].source, nodes[1].id);
    assert_eq!(graph.edges[1].target, method.id);
    assert_eq!(graph.edges[1].provenance, Some(EdgeProvenance::TreeSitter));
    let calls = graph
        .unresolved_references
        .into_iter()
        .filter(|r| r.reference_kind == ReferenceKind::Calls)
        .collect::<Vec<_>>();
    assert_eq!(
        calls
            .iter()
            .map(|r| r.reference_name.as_str())
            .collect::<Vec<_>>(),
        ["ready", "lib.decode", "fetch"]
    );
    assert_eq!((calls[1].line, calls[1].column), (7, 24));
    for call in calls {
        assert_eq!(call.from_node_id, method.id);
        assert_eq!(call.reference_kind, ReferenceKind::Calls);
        assert_eq!(call.language, Some(Language::Blood));
        assert_eq!(call.file_path.as_deref(), Some("reader.blood"));
    }
}

#[test]
fn trait_impl_constant_and_test_have_distinct_owners() {
    let source = r#"pub const MAX: u64 = 1
enum Color { Red, Blue }
pub trait Show { fn show(c: Self) -> str }
impl Show for Color { fn show(c: Color) -> str { format(c) } }
test "display" { check() }
"#;
    let graph = extract_from_source("sample.blood", source, None, None);
    let nodes = &graph.nodes;
    assert_eq!(nodes.len(), 7);
    assert_eq!(nodes[1].kind, NodeKind::Constant);
    assert_eq!(nodes[1].signature.as_deref(), Some("pub const MAX: u64"));
    assert_eq!(nodes[2].kind, NodeKind::Enum);
    assert_eq!(nodes[3].kind, NodeKind::Trait);
    assert_eq!(nodes[4].kind, NodeKind::Method);
    assert_eq!(nodes[4].qualified_name, "sample.blood::Show::show");
    assert_eq!(nodes[5].qualified_name, "sample.blood::Color::show");
    assert_eq!(graph.edges[3].source, nodes[3].id);
    assert_eq!(graph.edges[4].source, nodes[2].id);
    assert_eq!(nodes[6].name, "display");
    assert_eq!(graph.unresolved_references.len(), 2);
    assert_eq!(graph.unresolved_references[0].from_node_id, nodes[5].id);
    assert_eq!(graph.unresolved_references[1].from_node_id, nodes[6].id);
    assert_eq!(graph.unresolved_references[1].reference_name, "check");
}

#[test]
fn extern_service_type_alias_and_expression_body() {
    let source = r#"namespace demo
pub shareable extern service Store { priv fn get() -> str = "store_get"; }
type Key = str
pub fn run() = load<Key>(next())
"#;
    let graph = extract_from_source("store.blood", source, None, None);
    assert_eq!(graph.nodes.len(), 5);
    assert_eq!(graph.nodes[1].kind, NodeKind::Interface);
    assert_eq!(graph.nodes[2].qualified_name, "demo::Store::get");
    assert_eq!(graph.nodes[3].kind, NodeKind::TypeAlias);
    assert_eq!(graph.nodes[3].visibility, Some(Visibility::Internal));
    assert_eq!(graph.nodes[4].signature.as_deref(), Some("pub fn run()"));
    assert_eq!(
        graph
            .unresolved_references
            .iter()
            .map(|r| r.reference_name.as_str())
            .collect::<Vec<_>>(),
        ["load", "next"]
    );
}

#[test]
fn generic_impl_and_same_line_method_ids() {
    let source = "namespace demo\nstruct Box<T> { value: T }\nimpl<T> Show for Box<T> { fn show(b: Box<T>) { render(b) } } fn Other.show() {}";
    let graph = extract_from_source("box.blood", source, None, None);
    assert_eq!(graph.nodes[2].qualified_name, "demo::Box::show");
    assert_eq!(graph.edges[1].source, graph.nodes[1].id);
    assert_eq!(
        graph.unresolved_references[0].from_node_id,
        graph.nodes[2].id
    );
    assert_eq!(graph.nodes[3].qualified_name, "demo::Other::show");
    assert_ne!(graph.nodes[2].id, graph.nodes[3].id);
    assert_eq!(graph.edges[2].source, graph.nodes[0].id);
}

#[test]
fn trailing_closures_do_not_duplicate_wrapped_calls() {
    let source =
        "fn run() {\n    apply(prepare()) { x => save(x) }\n    items.map { x => read(x) }\n}";
    let graph = extract_from_source("block.blood", source, None, None);
    let calls = graph
        .unresolved_references
        .iter()
        .filter(|r| r.reference_kind == ReferenceKind::Calls)
        .map(|r| r.reference_name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(calls, ["apply", "prepare", "save", "items.map", "read"]);
}

#[test]
fn blood_preserves_multiline_docs() {
    let source = "// First line.\n// Second line.\n// Third line.\npub fn go() {}";
    let graph = extract_from_source("docs.blood", source, None, None);
    assert_eq!(
        graph.nodes[1].docstring.as_deref(),
        Some("First line.\nSecond line.\nThird line.")
    );
}

#[test]
fn blood_string_contents_are_not_documentation() {
    let source = "const TEXT: str = r#\"start\n-----END-----\"#\nfn plain() {}\n// first\n/// second\nfn documented() {}";
    let graph = extract_from_source("docs.blood", source, None, None);
    assert_eq!(graph.nodes[2].name, "plain");
    assert_eq!(graph.nodes[2].docstring, None);
    assert_eq!(graph.nodes[3].docstring.as_deref(), Some("first\nsecond"));
}
