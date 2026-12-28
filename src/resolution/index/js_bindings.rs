//! Batch-owned conservative lexical binding guards for JS/TS.
use super::{ReferenceResolver, ResolutionContext, UnresolvedRef};
use crate::resolution::import_resolver::{parse_script, script_exports, script_imports};
use crate::types::{Language, ReferenceKind};
#[derive(Default)]
pub(super) struct Bindings {
    pub line_starts: Vec<usize>,
    pub sites: Vec<(String, usize, usize, bool)>,
}
fn names(n: tree_sitter::Node<'_>, source: &[u8], out: &mut Vec<String>) {
    if matches!(
        n.kind(),
        "identifier" | "shorthand_property_identifier_pattern"
    ) {
        if let Ok(s) = n.utf8_text(source) {
            out.push(s.to_owned());
        }
        return;
    }
    if matches!(
        n.kind(),
        "assignment_pattern" | "pair_pattern" | "required_parameter" | "optional_parameter"
    ) {
        if let Some(c) = n
            .child_by_field_name("left")
            .or_else(|| n.child_by_field_name("value"))
            .or_else(|| n.child_by_field_name("pattern"))
        {
            names(c, source, out);
        }
        return;
    }
    let mut c = n.walk();
    for child in n.named_children(&mut c) {
        names(child, source, out);
    }
}
fn walk(
    n: tree_sitter::Node<'_>,
    source: &[u8],
    scope: (usize, usize),
    sites: &mut Vec<(String, usize, usize, bool)>,
) {
    if matches!(n.kind(), "function_declaration" | "class_declaration")
        && let Some(name) = n
            .child_by_field_name("name")
            .and_then(|n| n.utf8_text(source).ok())
    {
        sites.push((name.to_owned(), scope.0, scope.1, false));
    }
    let scope = if matches!(
        n.kind(),
        "statement_block"
            | "function_declaration"
            | "function_expression"
            | "arrow_function"
            | "method_definition"
            | "catch_clause"
            | "for_statement"
            | "for_in_statement"
    ) {
        (n.start_byte(), n.end_byte())
    } else {
        scope
    };
    if n.kind() == "variable_declarator" {
        let mut binding_scope = scope;
        if n.parent()
            .is_some_and(|p| p.kind() == "variable_declaration")
        {
            let mut parent = n.parent();
            while let Some(p) = parent {
                if matches!(
                    p.kind(),
                    "function_declaration"
                        | "function_expression"
                        | "arrow_function"
                        | "method_definition"
                        | "program"
                ) {
                    binding_scope = (p.start_byte(), p.end_byte());
                    break;
                }
                parent = p.parent();
            }
        }
        let known = n.child_by_field_name("value").is_some_and(|v| {
            matches!(
                v.kind(),
                "arrow_function" | "function_expression" | "new_expression"
            )
        });
        // Unknown local values shadow global/imported names. Do not infer their targets.
        if let Some(p) = n.child_by_field_name("name") {
            let mut ns = Vec::new();
            names(p, source, &mut ns);
            for name in ns {
                sites.push((name, binding_scope.0, binding_scope.1, !known));
            }
        }
    } else if n.kind() == "formal_parameters" {
        let mut ns = Vec::new();
        names(n, source, &mut ns);
        for name in ns {
            sites.push((name, scope.0, scope.1, true));
        }
    }
    if n.kind() == "arrow_function"
        && let Some(p) = n.child_by_field_name("parameter")
    {
        let mut ns = Vec::new();
        names(p, source, &mut ns);
        for name in ns {
            sites.push((name, scope.0, scope.1, true));
        }
    }
    if n.kind() == "catch_clause"
        && let Some(p) = n.child_by_field_name("parameter")
    {
        let mut ns = Vec::new();
        names(p, source, &mut ns);
        for name in ns {
            sites.push((name, scope.0, scope.1, true));
        }
    }
    let mut c = n.walk();
    for child in n.named_children(&mut c) {
        walk(child, source, scope, sites);
    }
}
impl ReferenceResolver<'_> {
    pub fn js_binding_analysis_count(&self) -> usize {
        self.js_analysis_count
    }
    // A file can be queried first through a call, an import, or an export.
    // Populate all three caches from one parse, retaining only data, not ASTs.
    pub(super) fn analyze_script(&mut self, file: &str, language: Language) {
        let Some(source) = self.read_file(file) else {
            return;
        };
        let Some(tree) = parse_script(&source, language) else {
            return;
        };
        self.import_mapping_cache
            .set(file.to_owned(), script_imports(&tree, &source).into());
        self.re_export_cache
            .set(file.to_owned(), script_exports(&tree, &source));
        let mut sites = Vec::new();
        walk(
            tree.root_node(),
            source.as_bytes(),
            (0, source.len()),
            &mut sites,
        );
        if self.js_bindings.len() >= 64 {
            self.js_bindings.clear();
        }
        self.js_analysis_count += 1;
        let line_starts = std::iter::once(0)
            .chain(source.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        self.js_bindings
            .insert(file.to_owned(), Bindings { line_starts, sites });
    }

    pub fn js_local_binding_blocks(&mut self, r: &UnresolvedRef) -> bool {
        if !matches!(
            r.language,
            Language::JavaScript | Language::Jsx | Language::TypeScript | Language::Tsx
        ) || !matches!(
            r.reference_kind,
            ReferenceKind::Calls | ReferenceKind::FunctionRef
        ) {
            return false;
        }
        if !self.js_bindings.contains_key(&r.file_path) {
            self.analyze_script(&r.file_path, r.language);
        }
        let Some(b) = self.js_bindings.get(&r.file_path) else {
            return false;
        };
        let Some(&start) = b.line_starts.get(r.line.saturating_sub(1) as usize) else {
            return false;
        };
        let at = start.saturating_add(r.column as usize);
        let receiver = r.reference_name.split('.').next().unwrap_or("");
        b.sites
            .iter()
            .filter(|(name, start, end, _)| name == receiver && *start <= at && at < *end)
            .min_by_key(|(_, start, end, _)| end - start)
            .is_some_and(|(_, _, _, blocks)| *blocks)
    }
}
