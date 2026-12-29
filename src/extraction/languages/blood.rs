use crate::extraction::tree_sitter_types::{
    ExtractorContext, LanguageExtractor, NodeExtra, UnresolvedReferenceInput,
};
use crate::types::{NodeKind, ReferenceKind, Visibility};
use crate::web_tree_sitter::SyntaxNode;
use std::collections::HashMap;

pub struct BloodExtractor;
pub const BLOOD_EXTRACTOR: BloodExtractor = BloodExtractor;
impl LanguageExtractor for BloodExtractor {
    fn visit_node(&self, node: &SyntaxNode, ctx: &mut dyn ExtractorContext) -> bool {
        if node.node_type() != "source_file" {
            // An ERROR root is not a declaration list. Generic traversal would
            // turn recovered fragments of migration rule strings into symbols.
            return true;
        }
        let path = ctx.file_path().to_owned();
        visit_items(node, &path, "", &mut HashMap::new(), ctx);
        true
    }

    fn get_visibility(&self, node: &SyntaxNode) -> Option<Visibility> {
        Some(visibility(node))
    }

    fn is_exported(&self, node: &SyntaxNode, _: &str) -> bool {
        visibility(node) == Visibility::Public
    }
    fn function_types(&self) -> &[&'static str] {
        &["fn_item", "test_item"]
    }
    fn class_types(&self) -> &[&'static str] {
        &[]
    }
    fn method_types(&self) -> &[&'static str] {
        &[]
    }
    fn interface_types(&self) -> &[&'static str] {
        &["service_item", "trait_item"]
    }
    fn struct_types(&self) -> &[&'static str] {
        &["struct_item"]
    }
    fn enum_types(&self) -> &[&'static str] {
        &["enum_item"]
    }
    fn type_alias_types(&self) -> &[&'static str] {
        &["type_item"]
    }
    fn import_types(&self) -> &[&'static str] {
        &[]
    }
    fn call_types(&self) -> &[&'static str] {
        &["call_expr", "generic_call_expr", "call_block_expr"]
    }
    fn variable_types(&self) -> &[&'static str] {
        &["const_item"]
    }
    fn name_field(&self) -> &'static str {
        "name"
    }
    fn body_field(&self) -> &'static str {
        "body"
    }
    fn params_field(&self) -> &'static str {
        "parameters"
    }
}

fn visibility(item: &SyntaxNode) -> Visibility {
    match item
        .named_children
        .iter()
        .find(|n| n.node_type() == "visibility")
        .map(|n| n.text.as_str())
    {
        Some("pub") => Visibility::Public,
        Some("priv") => Visibility::Private,
        _ => Visibility::Internal,
    }
}

fn identifiers(node: &SyntaxNode) -> impl Iterator<Item = &SyntaxNode> {
    node.named_children
        .iter()
        .filter(|n| matches!(n.node_type(), "identifier" | "raw_identifier"))
}

// Keep the type path but omit generic arguments in impl<T> Show for Box<T>.
fn impl_receiver(target: &SyntaxNode) -> &str {
    if target.node_type() == "type_path"
        && let Some(segment) = target
            .named_children
            .iter()
            .rfind(|n| n.node_type() == "type_segment")
        && let Some(name) = segment.named_child(0)
    {
        return &target.text[..name.end_index - target.start_index];
    }
    &target.text
}

fn signature(item: &SyntaxNode) -> String {
    let body = item.child_for_field_name("body");
    let end = item
        .children
        .iter()
        .find(|n| matches!(n.node_type(), "{" | "=" | ";") || body.is_some_and(|b| b.id == n.id))
        .map_or(item.end_index, |n| n.start_index);
    item.text[..end - item.start_index].trim().to_owned()
}

fn visit_items(
    root: &SyntaxNode,
    scope: &str,
    receiver: &str,
    types: &mut HashMap<String, String>,
    ctx: &mut dyn ExtractorContext,
) {
    let mut prefix = scope.to_owned();
    // The facade stores only a one-hop previous-sibling stub. Collect the
    // whole adjacent run here, while the actual siblings are still available.
    let mut comments = Vec::new();
    for item in &root.named_children {
        if matches!(item.node_type(), "line_comment" | "doc_comment") {
            let raw = item.text.as_str();
            let line = raw
                .strip_prefix("///")
                .or_else(|| raw.strip_prefix("//!"))
                .or_else(|| raw.strip_prefix("//"))
                .unwrap_or(raw);
            comments.push(line.trim());
            continue;
        }
        let docstring = (!comments.is_empty())
            .then(|| comments.join("\n").trim().to_owned())
            .filter(|s| !s.is_empty());
        comments.clear();
        let mut kind = match item.node_type() {
            "namespace_item" => {
                prefix = identifiers(item)
                    .map(|n| n.text.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                continue;
            }
            "impl_item" => {
                if let Some(target) = item.child_for_field_name("type") {
                    visit_items(item, &prefix, impl_receiver(target), types, ctx);
                }
                continue;
            }
            "fn_item" | "test_item" => NodeKind::Function,
            "struct_item" => NodeKind::Struct,
            "enum_item" => NodeKind::Enum,
            "trait_item" => NodeKind::Trait,
            "service_item" => NodeKind::Interface,
            "const_item" => NodeKind::Constant,
            "type_item" => NodeKind::TypeAlias,
            _ => continue,
        };

        // The facade retains the last repeated name field. Earlier direct
        // identifiers in the same dotted name form the explicit receiver.
        let Some(key) = item.child_for_field_name("name") else {
            continue;
        };
        let name = if item.node_type() == "test_item" {
            key.text
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(&key.text)
        } else {
            &key.text
        };
        if name.is_empty() {
            continue;
        }
        let mut container = receiver.to_owned();
        for part in identifiers(item).take_while(|n| n.start_index < key.start_index) {
            if !container.is_empty() {
                container.push('.');
            }
            container.push_str(&part.text);
        }
        if !container.is_empty() && kind == NodeKind::Function {
            kind = NodeKind::Method;
        }
        let qualified = [prefix.as_str(), container.as_str(), name]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("::");
        let extra = NodeExtra {
            qualified_name: Some(qualified),
            signature: Some(signature(item)),
            docstring,
            ..Default::default()
        };
        let owner = types.get(&container);
        if let Some(id) = owner {
            ctx.push_scope(id.clone());
        }
        let created = ctx.create_node(kind, name, item, extra);
        if owner.is_some() {
            ctx.pop_scope();
        }
        let Some(node) = created else { continue };
        match kind {
            NodeKind::Function | NodeKind::Method => {
                if let Some(body) = item.child_for_field_name("body") {
                    visit_calls(item, body, &node.id, ctx);
                }
            }
            NodeKind::Constant => {}
            _ => {
                types.insert(name.to_owned(), node.id);
                if matches!(kind, NodeKind::Trait | NodeKind::Interface) {
                    visit_items(item, &prefix, name, types, ctx);
                }
            }
        }
    }
}

fn visit_calls(item: &SyntaxNode, body: &SyntaxNode, caller: &str, ctx: &mut dyn ExtractorContext) {
    let mut params = HashMap::new();
    if let Some(list) = item.child_for_field_name("parameters") {
        for param in &list.named_children {
            if let (Some(name), Some(ty)) = (
                param.child_for_field_name("name"),
                param.child_for_field_name("type"),
            ) {
                params.insert(name.text.as_str(), impl_receiver(ty));
            }
        }
    }
    let mut stack = vec![body];
    while let Some(node) = stack.pop() {
        if matches!(node.node_type(), "call_expr" | "generic_call_expr" | "call_block_expr")
            && let Some(callee) = node.child_for_field_name("function")
            // A trailing block may wrap a call already visited below.
            && !matches!(callee.node_type(), "call_expr" | "generic_call_expr")
        {
            let reference = UnresolvedReferenceInput {
                from_node_id: caller.to_owned(),
                reference_name: callee.text.clone(),
                reference_kind: ReferenceKind::Calls,
                line: Some(callee.start_position.row + 1),
                column: Some(callee.start_position.column),
                file_path: Some(ctx.file_path().to_owned()),
            };
            // A bound parameter shadows any global with the same spelling.
            let (base, member) = callee.text.split_once('.').unwrap_or((&callee.text, ""));
            if let Some(ty) = params.get(base) {
                let candidates = if member.is_empty() || member.contains('.') {
                    Vec::new()
                } else {
                    vec![format!("{ty}.{member}")]
                };
                ctx.add_reference_with_candidates(reference, candidates);
            } else {
                ctx.add_unresolved_reference(reference);
            }
        }
        stack.extend(node.named_children.iter().rev());
    }
}
