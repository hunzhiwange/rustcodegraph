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

    fn get_return_type(&self, node: &SyntaxNode, _: &str) -> Option<String> {
        node.child_for_field_name("return")
            .map(|ty| ty.text.clone())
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
    let mut sig = item.text[..end - item.start_index].trim().to_owned();
    // A compact field signature lets other files resolve receivers without reopening source.
    if item.node_type() == "struct_item" {
        for field in item
            .named_children
            .iter()
            .filter(|f| f.node_type() == "field")
        {
            if let (Some(key), Some(ty)) = (
                field.child_for_field_name("name"),
                field.child_for_field_name("type"),
            ) {
                sig.push_str(&format!(
                    "\n    {}: {}",
                    key.text,
                    ty.text.replace('\n', " ")
                ));
            }
        }
    }
    sig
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
            NodeKind::Constant => {
                if let Some(value) = item.child_for_field_name("value") {
                    visit_calls(item, value, &node.id, ctx);
                }
            }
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
                params.insert(name.text.as_str(), ty.text.as_str());
            }
        }
    }
    if let Some(list) = item.child_for_field_name("parameters") {
        for param in &list.named_children {
            if let Some(value) = param.child_for_field_name("default") {
                visit_values(value, caller, &params, ctx);
            }
        }
    }
    for clause in &item.named_children {
        if matches!(clause.node_type(), "requires_clause" | "ensures_clause") {
            visit_values(clause, caller, &params, ctx);
        }
    }
    let locals = visit_values(body, caller, &params, ctx);
    let mut callbacks = HashMap::new();
    let mut stack = vec![body];
    while let Some(node) = stack.pop() {
        // Mirror expr_comp_node, ql_list_expr and expr_format_node. Calls
        // written inside a quote belong to the generated code.
        match node.node_type() {
            "comprehension" => {
                implicit_call(ctx, caller, node, "std.Vec.new");
                implicit_call(ctx, caller, node, "std.Vec.push");
            }
            "quote_expr" => {
                if let Some(list) = quoted_list(node) {
                    implicit_call(ctx, caller, list, "std.Vec.push");
                }
                continue;
            }
            "string"
                if !node
                    .parent
                    .as_ref()
                    .is_some_and(|p| p.node_type() == "tagged_string")
                    // A recovered dotted tag may be a sibling of the string.
                    && !ctx.source().as_bytes().get(node.start_index.wrapping_sub(1)).is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_') =>
            {
                let mut hole = false;
                for part in &node.named_children {
                    match part.node_type() {
                        "interpolation_name" | "interpolation_expression" => hole = true,
                        "string_content" | "escape_sequence" | "string_dollar"
                        | "string_dollar_raw"
                            if hole =>
                        {
                            implicit_call(ctx, caller, part, "std.text.push");
                            break;
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        if matches!(
            node.node_type(),
            "call_expr" | "generic_call_expr" | "call_block_expr"
        ) {
            record_callback(node, &mut callbacks);
        }
        if matches!(node.node_type(), "call_expr" | "generic_call_expr" | "call_block_expr")
            && let Some(callee) = node.child_for_field_name("function").and_then(|f| {
                if f.node_type() == "applied_head" { f.named_child(0) } else { Some(f) }
            })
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
            // The innermost live binding wins, including an untyped callback.
            let (base, member) = callee.text.split_once('.').unwrap_or((&callee.text, ""));
            let local = locals.iter().rev().find(|b| {
                b.name == base && b.start <= callee.start_index && callee.start_index < b.end
            });
            let via = local.and_then(|b| callbacks.get(&b.start));
            let object = callee.child_for_field_name("object");
            let (literal, call) = object.map(initializer).unwrap_or_default();
            // In x.next().read(), only next's result can own read. The
            // initializer of x is evidence for x.read() alone.
            let producer = if call.is_empty() {
                local.map_or("", |b| b.producer)
            } else {
                call
            };
            let property = callee
                .child_for_field_name("property")
                .map(|p| p.text.as_str());
            if !producer.is_empty()
                && let Some(prop) = property
            {
                let pos = local
                    .filter(|_| call.is_empty())
                    .map_or(callee.start_index, |b| b.start.saturating_sub(1));
                let (root, method) = producer.split_once('.').unwrap_or((producer, ""));
                let receiver = locals
                    .iter()
                    .rev()
                    .find(|b| b.name == root && b.start <= pos && pos < b.end)
                    .map(|b| b.ty)
                    .or_else(|| params.get(root).copied());
                let hints = if call.is_empty() && member.contains('.') {
                    vec![]
                } else if let Some(ty) = receiver {
                    if ty.is_empty() || method.is_empty() || method.contains('.') {
                        vec![]
                    } else {
                        vec![
                            "method".to_owned(),
                            format!("{ty}.{method}"),
                            prop.to_owned(),
                        ]
                    }
                } else {
                    vec!["return".to_owned(), producer.to_owned(), prop.to_owned()]
                };
                ctx.add_reference_with_candidates(reference, hints);
            } else if let Some(ty) = (!literal.is_empty()).then_some(literal).or_else(|| {
                local
                    .filter(|_| via.is_none() || !params.contains_key(base))
                    .map(|b| b.ty)
                    .or_else(|| params.get(base).copied())
            }) {
                // Keep generic arguments for a producer's result, but use the
                // nominal type to look up an ordinary method or struct.
                // A generic inside a slice belongs to its element.
                let ty = if ty.starts_with('[') {
                    ty
                } else {
                    ty.split('<').next().unwrap_or(ty)
                };
                let member = if literal.is_empty() {
                    member
                } else {
                    property.unwrap_or_default()
                };
                let candidates = if ty.is_empty() || member.is_empty() {
                    Vec::new()
                } else if member.contains('.') && via.is_none() && plain_path(callee) {
                    vec!["field".to_owned(), ty.to_owned(), member.to_owned()]
                } else if member.contains('.') {
                    Vec::new()
                } else {
                    let path = format!("{ty}.{member}");
                    if let Some((method, is_method)) = via {
                        vec![
                            path,
                            if *is_method {
                                format!("{ty}.{method}")
                            } else {
                                (*method).to_owned()
                            },
                        ]
                    } else {
                        vec![path]
                    }
                };
                ctx.add_reference_with_candidates(reference, candidates);
            } else {
                ctx.add_unresolved_reference(reference);
            }
        }
        stack.extend(node.named_children.iter().rev());
    }
}

fn implicit_call(ctx: &mut dyn ExtractorContext, caller: &str, site: &SyntaxNode, path: &str) {
    ctx.add_unresolved_reference(UnresolvedReferenceInput {
        from_node_id: caller.to_owned(),
        reference_name: path.to_owned(),
        reference_kind: ReferenceKind::Calls,
        line: Some(site.start_position.row + 1),
        column: Some(site.start_position.column),
        file_path: Some(ctx.file_path().to_owned()),
    });
}

// A call result is deferred until the declaration is known. Never infer
// the return type from a constructor-like name alone.
fn initializer(mut node: &SyntaxNode) -> (&str, &str) {
    if node.node_type() == "question_expr"
        && let Some(inner) = node.named_child(0)
    {
        node = inner;
    }
    let Some(first) = node.named_child(0) else {
        return ("", "");
    };
    match node.node_type() {
        "construct_expr" if first.node_type() == "path" => (&first.text, ""),
        "primary" => match first.node_type() {
            "string" | "raw_string" => ("str", ""),
            "list_expr"
                if first
                    .named_child(0)
                    .is_some_and(|item| item.node_type() == "comprehension") =>
            {
                ("std.Vec", "")
            }
            "number" => (
                [
                    "u8", "i8", "u16", "i16", "u32", "i32", "u64", "i64", "f32", "f64",
                ]
                .into_iter()
                .find(|suffix| first.text.ends_with(suffix))
                .unwrap_or(""),
                "",
            ),
            _ => ("", ""),
        },
        "call_expr" | "generic_call_expr" => {
            let callee = node
                .child_for_field_name("function")
                .filter(|n| plain_path(n));
            ("", callee.map_or("", |n| n.text.as_str()))
        }
        _ => ("", ""),
    }
}

fn quoted_list(node: &SyntaxNode) -> Option<&SyntaxNode> {
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        if n.node_type() == "list_expr"
            && n.named_children
                .iter()
                .any(|c| !matches!(c.node_type(), "line_comment" | "comprehension"))
        {
            return Some(n);
        }
        stack.extend(n.named_children.iter().rev());
    }
    None
}

// Track the enclosing method of v.scope(...) { mut v => ... }. Only the
// resolver can confirm that its callback really receives the same type.
fn record_callback<'a>(node: &'a SyntaxNode, callbacks: &mut HashMap<usize, (&'a str, bool)>) {
    let Some(block) = node.child_for_field_name("body").or_else(|| {
        node.named_children
            .last()?
            .child_for_field_name("value")
            .filter(|n| matches!(n.node_type(), "closure" | "block"))
    }) else {
        return;
    };
    let Some(param) = block.named_child(0) else {
        return;
    };
    if !matches!(param.node_type(), "block_params" | "closure_parameter") {
        return;
    }
    let Some(head) = node.child_for_field_name("function") else {
        return;
    };
    let callee = head.child_for_field_name("function").unwrap_or(head);
    let base = param.text.strip_prefix("mut ").unwrap_or(&param.text);
    if let Some(method) = callee
        .text
        .strip_prefix(base)
        .and_then(|s| s.strip_prefix('.'))
        .filter(|s| !s.contains('.'))
    {
        callbacks.insert(param.end_index, (method, true));
    } else {
        // Free helpers pass the same receiver as an explicit mutable argument.
        let call = if node.node_type() == "call_block_expr" {
            head
        } else {
            node
        };
        if call
            .named_children
            .iter()
            .any(|a| a.node_type() == "argument" && a.text.strip_prefix("mut ") == Some(base))
        {
            callbacks.insert(param.end_index, (&callee.text, false));
        }
    }
}

// A binding is visible only after its initializer and inside its lexical extent.
// Keep byte bounds rather than erasing every use of that spelling in the file.
struct Binding<'a> {
    name: &'a str,
    ty: &'a str,
    producer: &'a str,
    start: usize,
    end: usize,
}

fn bind_pattern<'a>(
    pattern: &'a SyntaxNode,
    start: usize,
    end: usize,
    locals: &mut Vec<Binding<'a>>,
) {
    let mut stack = vec![pattern];
    while let Some(node) = stack.pop() {
        // A constructor path is a type, not a binding of its first segment.
        if node.node_type() == "construct_expr" {
            stack.extend(
                node.named_children
                    .iter()
                    .filter(|f| f.node_type() == "field_initializer"),
            );
            continue;
        }
        if node.node_type() == "member_expr" {
            continue;
        }
        let binding = match node.node_type() {
            "path" if node.named_children.len() == 1 => Some(node),
            // In .Local { site }, the shorthand field binds site.
            "field_initializer" if node.child_for_field_name("value").is_none() => {
                node.child_for_field_name("name")
            }
            _ => None,
        };
        if let Some(name) = binding {
            locals.push(Binding {
                producer: "",
                ty: "",
                name: &name.text,
                start,
                end,
            });
        } else {
            stack.extend(node.named_children.iter());
        }
    }
}

fn plain_path(mut node: &SyntaxNode) -> bool {
    while node.node_type() == "member_expr" {
        let Some(object) = node.child_for_field_name("object") else {
            return false;
        };
        node = object;
    }
    node.node_type() == "primary" && node.named_child(0).is_some_and(|n| n.node_type() == "path")
}

fn visit_values<'a>(
    body: &'a SyntaxNode,
    owner: &str,
    params: &HashMap<&str, &str>,
    ctx: &mut dyn ExtractorContext,
) -> Vec<Binding<'a>> {
    let mut locals = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut stack = vec![(body, body.end_index, 0)];
    let mut pattern_end = None;
    while let Some((node, mut end, guard_end)) = stack.pop() {
        let kind = node.node_type();
        if matches!(kind, "block" | "closure" | "loop_expr") {
            end = node.end_index;
        }
        let mut skip = None;
        let mut positive_end = 0;
        match kind {
            "if_expr" | "while_expr" => {
                let field = if kind == "if_expr" { "then" } else { "body" };
                if let Some(branch) = node.child_for_field_name(field) {
                    positive_end = guard_end.max(branch.end_index);
                }
            }
            "binary_expr" => {
                // The success bindings of "is" extend through the rest of an
                // && chain and the positive branch, never through the else.
                let limit = if guard_end == 0 {
                    node.end_index
                } else {
                    guard_end
                };
                if node.children.iter().any(|c| c.node_type() == "&&") {
                    positive_end = limit;
                } else if node.children.iter().any(|c| c.node_type() == "is")
                    && let Some(pattern) = node.child_for_field_name("right")
                {
                    pattern_end = Some(pattern.end_index);
                    bind_pattern(pattern, pattern.end_index, limit, &mut locals);
                    skip = Some(pattern.id);
                }
            }
            // A shorthand pattern in "assert x is T { field } && ..." may be
            // split into two statements. Recover only the adjacent binding block.
            "block" if guard_end > node.end_index && node.named_children.len() == 1 => {
                if let Some(start) = pattern_end
                    && ctx
                        .source()
                        .get(start..node.start_index)
                        .is_some_and(|gap| gap.trim().is_empty())
                    && let Some(expr) = node.named_child(0).and_then(|stmt| stmt.named_child(0))
                    && expr.node_type() == "primary"
                {
                    bind_pattern(expr, node.start_index, guard_end, &mut locals);
                }
            }
            "comprehension" => {
                // The filter can bind a name used by the syntactically earlier item.
                if let (Some(item), Some(filter)) = (
                    node.child_for_field_name("item"),
                    node.child_for_field_name("filter"),
                ) && filter.children.iter().any(|c| c.node_type() == "is")
                    && let Some(rhs) = filter.child_for_field_name("right")
                {
                    bind_pattern(rhs, item.start_index, item.end_index, &mut locals);
                }
                if let Some(pattern) = node.child_for_field_name("pattern") {
                    for field in ["item", "filter"] {
                        if let Some(part) = node.child_for_field_name(field) {
                            bind_pattern(pattern, part.start_index, part.end_index, &mut locals);
                        }
                    }
                    skip = Some(pattern.id);
                }
            }
            "let_statement" | "match_arm" | "catch_arm" | "for_expr" => {
                if let Some(pattern) = node.child_for_field_name("pattern") {
                    let bounds = match kind {
                        "let_statement" => {
                            // A newline after "?? break" terminates the initializer even
                            // when the grammar absorbs the next statement as a break value.
                            let mut start = node.end_index;
                            if let Some(exit) = node
                                .child_for_field_name("value")
                                .and_then(|v| v.child_for_field_name("right"))
                                && exit.node_type() == "break_expr"
                                && let Some(next) = exit.named_child(0)
                                && next.start_position.row > exit.start_position.row
                            {
                                start = next.start_index;
                            }
                            (start, end)
                        }
                        "for_expr" => node
                            .child_for_field_name("body")
                            .map_or((pattern.end_index, node.end_index), |b| {
                                (b.start_index, b.end_index)
                            }),
                        _ => (pattern.end_index, node.end_index),
                    };
                    let before = locals.len();
                    bind_pattern(pattern, bounds.0, bounds.1, &mut locals);
                    if kind == "let_statement"
                        && locals.len() == before + 1
                        && locals[before].name == pattern.text
                    {
                        if let Some(ty) = node.child_for_field_name("type") {
                            locals[before].ty = ty.text.as_str();
                        } else if let Some(v) = node.child_for_field_name("value") {
                            let (ty, producer) = initializer(v);
                            locals[before].ty = ty;
                            locals[before].producer = producer;
                        }
                    }
                    skip = Some(pattern.id);
                }
            }
            "block_params" | "closure_parameter" | "loop_state" => {
                for name in identifiers(node) {
                    locals.push(Binding {
                        producer: "",
                        ty: "",
                        name: &name.text,
                        start: node.end_index,
                        end,
                    });
                }
            }
            "call_expr" | "generic_call_expr" | "call_block_expr" => {
                if let Some(callee) = node.child_for_field_name("function")
                    && callee.node_type() == "primary"
                    && callee
                        .named_child(0)
                        .is_some_and(|n| n.node_type() == "path")
                {
                    skip = Some(callee.id);
                }
            }
            "assignment_expr" => {
                if let Some(left) = node.child_for_field_name("left")
                    && left.node_type() == "primary"
                {
                    skip = Some(left.id);
                }
            }
            "quote_expr" | "applied_head" => continue,
            "path" | "interpolation_name" | "member_expr" | "applied_member_expr" => {
                let mut receiver = false;
                let node = if matches!(kind, "member_expr" | "applied_member_expr") {
                    let Some(object) = node.child_for_field_name("object") else {
                        continue;
                    };
                    if !plain_path(object) {
                        stack.push((object, end, 0));
                        continue;
                    }
                    // Conditions and subscripts may use member_expr for the full value.
                    match node.parent.as_ref().map(|p| p.node_type()) {
                        Some("call_expr" | "generic_call_expr" | "call_block_expr") => {
                            receiver = true;
                            object
                        }
                        Some("construct_expr") => continue,
                        _ => node,
                    }
                } else {
                    node
                };
                if kind == "path"
                    && !node
                        .parent
                        .as_ref()
                        .is_some_and(|p| p.node_type() == "primary")
                {
                    continue;
                }
                let raw = node.text.strip_prefix('$').unwrap_or(&node.text);
                let base = raw.split('.').next().unwrap_or(raw);
                if base == "_"
                    || locals.iter().rev().any(|b| {
                        b.name == base && b.start <= node.start_index && node.start_index < b.end
                    })
                {
                    continue;
                }
                // A parameter field read is not a method value, even when a
                // method with the field's name exists on that type.
                if params.contains_key(base) {
                    continue;
                }
                if !seen.insert((raw, receiver)) {
                    continue;
                }
                let reference = UnresolvedReferenceInput {
                    from_node_id: owner.to_owned(),
                    reference_name: raw.to_owned(),
                    reference_kind: ReferenceKind::References,
                    line: Some(node.start_position.row + 1),
                    column: Some(
                        node.start_position.column + usize::from(kind == "interpolation_name"),
                    ),
                    file_path: Some(ctx.file_path().to_owned()),
                };
                if receiver {
                    // LIMIT.to_u64() reads LIMIT, but lib.run() cannot be a callback named lib.
                    ctx.add_reference_with_candidates(reference, Vec::new());
                } else {
                    ctx.add_unresolved_reference(reference);
                }
                continue;
            }
            _ => {}
        }
        for child in node.named_children.iter().rev() {
            if Some(child.id) != skip {
                stack.push((
                    child,
                    end,
                    if matches!(child.node_type(), "binary_expr" | "if_expr" | "block") {
                        positive_end
                    } else {
                        0
                    },
                ));
            }
        }
    }
    locals
}
