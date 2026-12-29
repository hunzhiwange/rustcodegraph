//! Blood has dotted namespaces and receiver declarations. A method leaf
//! alone carries no evidence about the receiver, even when globally unique.
use crate::resolution::types::{ResolutionContext, ResolvedBy, ResolvedRef, UnresolvedRef};
use crate::types::{Language, NodeKind, ReferenceKind, Visibility};

pub(crate) fn resolve(r: &UnresolvedRef, ctx: &mut dyn ResolutionContext) -> Option<ResolvedRef> {
    let value = r.reference_kind == ReferenceKind::References;
    let caller = ctx.get_node_by_id(&r.from_node_id)?;
    if caller.language != Language::Blood
        || !(matches!(caller.kind, NodeKind::Function | NodeKind::Method)
            || value && caller.kind == NodeKind::Constant)
    {
        return None;
    }
    let hit = |id: &str| ResolvedRef {
        original: r.clone(),
        target_node_id: id.to_owned(),
        confidence: 1.0,
        resolved_by: ResolvedBy::QualifiedName,
    };
    if !value && r.reference_name == "self" {
        return Some(hit(&caller.id));
    }
    let ns = caller.qualified_name.split("::").next()?;
    // An empty callable candidate set in receiver position only permits constants.
    let constant_only = value && r.candidates.as_deref() == Some(&[]);
    let query = match r.candidates.as_deref() {
        None => r.reference_name.as_str(),
        Some([]) if constant_only => r.reference_name.as_str(),
        Some([typed]) => typed,
        Some(_) => return None,
    };
    target(r, ctx, ns, query, constant_only).map(|id| hit(&id))
}

fn target(
    r: &UnresolvedRef,
    ctx: &mut dyn ResolutionContext,
    ns: &str,
    query: &str,
    constant_only: bool,
) -> Option<String> {
    let value = r.reference_kind == ReferenceKind::References;
    let (receiver, name) = query.rsplit_once('.').unwrap_or(("", query));
    if name.is_empty() || query.starts_with('.') {
        return None;
    }
    let normalized;
    let receiver = if value && receiver.contains("r#") {
        normalized = receiver.replace("r#", "");
        normalized.as_str()
    } else {
        receiver
    };
    let nodes = ctx.shared_nodes_by_name(name);
    let mut best = 0;
    let mut result = None;
    for n in nodes.iter() {
        if n.language != Language::Blood
            || !(matches!(n.kind, NodeKind::Function | NodeKind::Method)
                || value && n.kind == NodeKind::Constant)
            || value
                && (n.id == r.from_node_id
                    || n.signature
                        .as_deref()
                        .is_some_and(|sig| sig.starts_with("test ") || sig.starts_with("prop ")))
        {
            continue;
        }
        if constant_only && n.kind != NodeKind::Constant
            || !constant_only && r.candidates.is_some() && n.kind != NodeKind::Method
        {
            continue;
        }
        let local = n
            .qualified_name
            .split_once("::")
            .is_some_and(|(s, _)| s == ns);
        let normalized;
        let qualified = if value && n.qualified_name.contains("r#") {
            normalized = n.qualified_name.replace("r#", "");
            normalized.as_str()
        } else {
            n.qualified_name.as_str()
        };
        let Some((scope, rest)) = qualified.split_once("::") else {
            continue;
        };
        if n.visibility == Some(Visibility::Private) && !local {
            continue;
        }
        let owner = rest.rsplit_once("::").map_or("", |(owner, _)| owner);
        let exact = !receiver.is_empty()
            && (if owner.is_empty() {
                receiver == scope
            } else {
                receiver
                    .strip_prefix(scope)
                    .and_then(|s| s.strip_prefix('.'))
                    == Some(owner)
                    || (receiver == owner
                        && (owner
                            .strip_prefix(scope)
                            .is_some_and(|s| s.starts_with('.'))
                            || (value
                                && n.kind == NodeKind::Constant
                                && (owner == scope || owner.contains('.')))))
            });
        let rank = if exact {
            3
        } else if local && receiver == owner {
            if n.file_path == r.file_path { 2 } else { 1 }
        } else {
            continue;
        };
        if rank > best {
            best = rank;
            result = Some(n.id.as_str());
        } else if rank == best {
            result = None;
        }
    }
    if value
        && result.is_some_and(|id| id.starts_with("constant:"))
        && std::env::var("RUSTCODEGRAPH_VALUE_REFS").ok().as_deref() == Some("0")
    {
        return None;
    }
    // Only try the constant object of CONFIG.field when the full path had no candidate.
    if value && best == 0 && !constant_only && !receiver.is_empty() {
        return target(r, ctx, ns, receiver, true);
    }
    result.map(str::to_owned)
}
