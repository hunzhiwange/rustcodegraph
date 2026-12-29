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
