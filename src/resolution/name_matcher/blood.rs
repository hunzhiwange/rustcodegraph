//! Blood has dotted namespaces and receiver declarations. A method leaf
//! alone carries no evidence about the receiver, even when globally unique.
use crate::resolution::types::{ResolutionContext, ResolvedBy, ResolvedRef, UnresolvedRef};
use crate::types::{Language, NodeKind, Visibility};

pub(crate) fn resolve(r: &UnresolvedRef, ctx: &mut dyn ResolutionContext) -> Option<ResolvedRef> {
    let caller = ctx.get_node_by_id(&r.from_node_id)?;
    if caller.language != Language::Blood
        || !matches!(caller.kind, NodeKind::Function | NodeKind::Method)
    {
        return None;
    }
    let hit = |id: &str| ResolvedRef {
        original: r.clone(),
        target_node_id: id.to_owned(),
        confidence: 1.0,
        resolved_by: ResolvedBy::QualifiedName,
    };
    if r.reference_name == "self" {
        return Some(hit(&caller.id));
    }
    let ns = caller.qualified_name.split("::").next()?;
    let query = match r.candidates.as_deref() {
        None => r.reference_name.as_str(),
        Some([typed]) => typed,
        Some(_) => return None,
    };
    let (receiver, name) = query.rsplit_once('.').unwrap_or(("", query));
    if name.is_empty() || query.starts_with('.') {
        return None;
    }
    let nodes = ctx.shared_nodes_by_name(name);
    let mut best = 0;
    let mut result = None;
    for n in nodes.iter() {
        if n.language != Language::Blood || !matches!(n.kind, NodeKind::Function | NodeKind::Method)
        {
            continue;
        }
        if r.candidates.is_some() && n.kind != NodeKind::Method {
            continue;
        }
        let Some((scope, rest)) = n.qualified_name.split_once("::") else {
            continue;
        };
        if n.visibility == Some(Visibility::Private) && scope != ns {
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
                        && owner
                            .strip_prefix(scope)
                            .is_some_and(|s| s.starts_with('.')))
            });
        let rank = if exact {
            3
        } else if scope == ns && receiver == owner {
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
    result.map(hit)
}
