use rustcodegraph::extraction::tree_sitter::extract_from_source;
use rustcodegraph::types::{Language, NodeKind};

#[test]
fn rust_chained_router_extraction_does_not_clone_ast_subtrees_exponentially() {
    let mut source = String::from(
        r#"
use axum::routing::post;
use axum::Router;

pub(crate) fn router<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new()
"#,
    );
    for index in 0..24 {
        source.push_str(&format!(
            "        .route(\"/task-pool/{index}\", post(handle_{index}))\n"
        ));
    }
    source.push_str("}\n\n");
    for index in 0..24 {
        source.push_str(&format!(
            r#"
async fn handle_{index}() -> Result<(), ApiError> {{
    Ok(())
}}
"#
        ));
    }

    let result = extract_from_source(
        "crates/app/src/task_pool.rs",
        &source,
        Some(Language::Rust),
        None,
    );

    assert!(result.errors.is_empty(), "{:?}", result.errors);
    let functions = result
        .nodes
        .iter()
        .filter(|node| node.kind == NodeKind::Function)
        .count();
    assert!(
        functions >= 25,
        "expected router plus handlers, got {functions} functions"
    );
}

#[test]
fn cloned_nodes_preserve_the_full_ancestor_chain_and_text() {
    use rustcodegraph::web_tree_sitter::{Language as Grammar, Parser};
    let mut parser = Parser::default();
    parser.set_language(Some(Grammar::load("typescript").unwrap()));
    let source = "export class Example { run() { if (true) { const value = 1; return value; } } }";
    let tree = parser.parse(source, None).unwrap();
    let mut pending = vec![tree.root_node.clone()];
    let mut leaf = None;
    while let Some(node) = pending.pop() {
        if node.node_type() == "identifier" && node.text() == "value" {
            leaf = Some(node.clone());
            break;
        }
        pending.extend(node.named_children());
    }
    let mut cursor = leaf.unwrap().parent();
    let mut ancestors = Vec::new();
    while let Some(node) = cursor {
        assert_eq!(node.text(), &source[node.start_index..node.end_index]);
        ancestors.push(node.node_type.clone());
        cursor = node.parent();
    }
    assert!(
        ancestors.iter().any(|kind| kind == "method_definition"),
        "{ancestors:?}"
    );
    assert!(
        ancestors.iter().any(|kind| kind == "export_statement"),
        "{ancestors:?}"
    );
    assert_eq!(ancestors.last().unwrap(), "program");
}

#[test]
fn deeply_nested_cfml_survives_extraction_on_a_worker_stack() {
    // The CFML grammar's stress fixtures contain thousands of nested tags.
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let source = format!(
                "<div>{}<cffunction name=\"deep\"></cffunction>{}</div>",
                "<a>".repeat(500),
                "<a>".repeat(1_500)
            );
            let result = extract_from_source("nested.cfm", &source, Some(Language::Cfml), None);
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            assert!(
                result
                    .nodes
                    .iter()
                    .any(|n| n.kind == NodeKind::Function && n.name == "deep")
            );
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn converted_children_keep_named_siblings_and_field_positions() {
    use rustcodegraph::web_tree_sitter::{Language as Grammar, Parser};
    let mut parser = Parser::default();
    parser.set_language(Some(Grammar::load("javascript").unwrap()));
    let tree = parser.parse("left + right;", None).unwrap();
    let binary = &tree.root_node.named_children[0].named_children[0];
    let left = binary.child_for_field_name("left").unwrap();
    let op = binary.child_for_field_name("operator").unwrap();
    let right = binary.child_for_field_name("right").unwrap();
    assert_eq!(
        (&*left.text, &*op.text, &*right.text),
        ("left", "+", "right")
    );
    assert!(left.previous_named_sibling().is_none());
    assert!(left.next_named_sibling().unwrap().equals(right));
    assert!(op.previous_named_sibling().unwrap().equals(left));
    assert!(op.next_named_sibling().unwrap().equals(right));
    assert!(right.previous_named_sibling().unwrap().equals(left));
    assert!(right.next_named_sibling().is_none());
    assert!(op.parent().unwrap().equals(binary));
}
