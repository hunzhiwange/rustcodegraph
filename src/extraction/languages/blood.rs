use crate::extraction::tree_sitter_types::LanguageExtractor;
pub struct BloodExtractor;
pub const BLOOD_EXTRACTOR: BloodExtractor = BloodExtractor;
impl LanguageExtractor for BloodExtractor {
    fn is_exported(&self, node: &crate::web_tree_sitter::SyntaxNode, _source: &str) -> bool {
        node.named_children
            .iter()
            .any(|child| child.node_type == "visibility" && child.text == "pub")
    }
    fn function_types(&self) -> &[&'static str] {
        &["fn_item"]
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
        &["call_expr", "generic_call_expr"]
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
