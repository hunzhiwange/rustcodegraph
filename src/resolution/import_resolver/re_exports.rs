//! JS/TS export bindings. Only top-level export statements define module
//! exports. Comments, template literals and nested code are not declarations.
use crate::resolution::types::ReExport;
use crate::types::Language;

/// Public re-export API only includes bindings forwarded from other modules.
pub fn extract_re_exports(content: &str, language: Language) -> Vec<ReExport> {
    module_exports(content, language)
        .into_iter()
        .filter(|entry| !matches!(entry, ReExport::Named {source, ..} if source.is_empty()))
        .collect()
}

/// The resolver also needs local aliases and the exact default binding. An
/// empty source denotes a local binding and is never resolved as a file.
pub(crate) fn module_exports(content: &str, language: Language) -> Vec<ReExport> {
    if !content.contains("export") {
        return Vec::new();
    }
    super::mappings::parse_script(content, language)
        .map(|tree| script_exports(&tree, content))
        .unwrap_or_default()
}

pub(crate) fn script_exports(tree: &tree_sitter::Tree, content: &str) -> Vec<ReExport> {
    let text = |node: tree_sitter::Node<'_>| {
        content
            .get(node.byte_range())
            .unwrap_or_default()
            .trim_matches(['\'', '"'])
            .to_string()
    };
    let mut entries = Vec::new();
    let mut cursor = tree.walk();
    for stmt in tree
        .root_node()
        .named_children(&mut cursor)
        .filter(|n| n.kind() == "export_statement")
    {
        let source = stmt
            .child_by_field_name("source")
            .map(text)
            .unwrap_or_default();
        if let Some(decl) = stmt.child_by_field_name("declaration")
            && !stmt
                .children(&mut stmt.walk())
                .any(|n| n.kind() == "default")
        {
            // A value may be both named and default. In "export const a, b"
            // the names belong to individual declarators, not their parent.
            let mut cursor = decl.walk();
            let variables = decl
                .named_children(&mut cursor)
                .filter(|n| n.kind() == "variable_declarator")
                .filter_map(|n| n.child_by_field_name("name"))
                .filter(|n| n.kind() == "identifier");
            for name in decl
                .child_by_field_name("name")
                .into_iter()
                .chain(variables)
                .map(text)
            {
                entries.push(ReExport::Named {
                    exported_name: name.clone(),
                    original_name: name,
                    source: String::new(),
                });
            }
        }
        let mut children = stmt.walk();
        for part in stmt.children(&mut children) {
            match part.kind() {
                "*" if !source.is_empty() => entries.push(ReExport::Wildcard {
                    source: source.clone(),
                }),
                "default" => {
                    let binding = stmt
                        .child_by_field_name("declaration")
                        .and_then(|decl| decl.child_by_field_name("name"))
                        .or_else(|| {
                            stmt.child_by_field_name("value")
                                .filter(|v| v.kind() == "identifier")
                        });
                    if let Some(name) = binding {
                        entries.push(ReExport::Named {
                            exported_name: "default".into(),
                            original_name: text(name),
                            source: String::new(),
                        });
                    }
                }
                "export_clause" => {
                    let mut specs = part.walk();
                    for spec in part
                        .named_children(&mut specs)
                        .filter(|s| s.kind() == "export_specifier")
                    {
                        let Some(name) = spec.child_by_field_name("name") else {
                            continue;
                        };
                        let alias = spec.child_by_field_name("alias").unwrap_or(name);
                        entries.push(ReExport::Named {
                            exported_name: text(alias),
                            original_name: text(name),
                            source: source.clone(),
                        });
                    }
                }
                _ => {}
            }
        }
    }
    entries
}
