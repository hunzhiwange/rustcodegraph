//! Blood has dotted namespaces and receiver declarations. A method leaf
//! alone carries no evidence about the receiver, even when globally unique.
use crate::resolution::types::{ResolutionContext, ResolvedBy, ResolvedRef, UnresolvedRef};
use crate::types::{Language, NodeKind, ReferenceKind, Visibility};

pub(crate) fn resolve(r: &UnresolvedRef, ctx: &mut dyn ResolutionContext) -> Option<ResolvedRef> {
    let value = r.reference_kind == ReferenceKind::References;
    let caller = ctx.get_node_by_id(&r.from_node_id)?;
    if caller.language != Language::Blood
        || !(matches!(caller.kind, NodeKind::Function | NodeKind::Method)
            || caller.kind == NodeKind::Constant)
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
        // The second path is evidence for a mutable callback, not another target.
        Some([typed, via]) if !value => {
            let (owner, _) = typed.rsplit_once('.')?;
            let enclosing = target(r, ctx, ns, via, false)?;
            let method = ctx.get_node_by_id(&enclosing)?;
            let signature = method.signature?;
            let (scope, _) = method.qualified_name.split_once("::")?;
            let local = owner.strip_prefix(scope).and_then(|s| s.strip_prefix('.'));
            if ![Some(owner), local].into_iter().flatten().any(|ty| {
                signature.contains(&format!("|mut {ty}<"))
                    || signature.contains(&format!("|mut {ty}|"))
                    || signature.contains(&format!(": (mut {ty}<"))
                    || signature.contains(&format!(": (mut {ty})"))
            }) {
                return None;
            }
            typed
        }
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
    // Byte slices prefer the specialised bytes companion, then the generic slice.
    let bytes = !value && r.candidates.is_some() && receiver == "[u8]";
    let receiver = if bytes { "std.slice" } else { receiver };
    let normalized;
    let receiver = if receiver.contains("r#") {
        normalized = receiver.replace("r#", "");
        normalized.as_str()
    } else {
        receiver
    };
    let nodes = ctx.shared_nodes_by_name(name);
    let mut best = 0;
    let mut result = None;
    let mut test_message = false;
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
        let qualified = if n.qualified_name.contains("r#") {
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
        // A declaration can repeat its namespace or use an absolute std path.
        let owner = if owner == scope { "" } else { owner };
        let exact = !receiver.is_empty()
            && (if owner.is_empty() {
                receiver == scope
                    || scope.strip_prefix(ns).and_then(|s| s.strip_prefix('.')) == Some(receiver)
            } else {
                receiver
                    .strip_prefix(scope)
                    .and_then(|s| s.strip_prefix('.'))
                    == Some(owner)
                    || (receiver == owner
                        && (owner.starts_with("std.")
                            || owner
                                .strip_prefix(scope)
                                .is_some_and(|s| s.starts_with('.'))
                            || (value && n.kind == NodeKind::Constant && owner.contains('.'))))
            });
        let rank = if bytes && (owner == "std.bytes" || (owner.is_empty() && scope == "std.bytes"))
        {
            4
        } else if exact {
            3
        } else if local && receiver == owner {
            if n.file_path == r.file_path { 2 } else { 1 }
        } else {
            continue;
        };
        if rank > best {
            best = rank;
            result = Some(n.id.as_str());
            test_message = !value
                && matches!(name, "assert_msg" | "fail_msg")
                && (owner == "std.test" || (owner.is_empty() && scope == "std.test"));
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
    if best == 0
        && let Some(full) = prelude_receiver(receiver)
    {
        if let Some(id) = target(r, ctx, ns, &format!("{full}.{name}"), constant_only) {
            return Some(id);
        }
    }
    // Only try the constant object of CONFIG.field when the full path had no candidate.
    if value && best == 0 && !receiver.is_empty() {
        let prefix = if constant_only {
            receiver.split('.').next()?
        } else {
            receiver
        };
        return target(r, ctx, ns, prefix, true);
    }
    // Mirror fail_msg_call_node only for the resolved std wrapper with a complete runtime.
    if test_message
        && result.is_some()
        && ctx.shared_nodes_by_name("Asserts").iter().any(|n| {
            n.language == Language::Blood
                && n.kind == NodeKind::Interface
                && matches!(
                    n.qualified_name.replace("r#", "").as_str(),
                    "std::std.test::Asserts" | "std.test::Asserts"
                )
        })
        && let Some(tag) = target(r, ctx, ns, &format!("std.test.{name}_tag"), false)
    {
        return Some(tag);
    }
    result.map(str::to_owned)
}

// Blood resolve.PRELUDE_ITEMS. Only expand a bare receiver after normal lookup.
fn prelude_receiver(name: &str) -> Option<&'static str> {
    Some(match name {
        "Box" => "std.Box",
        "Show" => "std.Show",
        "Map" => "std.Map",
        "Set" => "std.Set",
        "NotFound" => "std.NotFound",
        "Malformed" => "std.Malformed",
        "Eq" => "std.Eq",
        "Ordering" => "std.Ordering",
        "Ord" => "std.Ord",
        "Hash" => "std.Hash",
        "Default" => "std.Default",
        "Option" => "std.Option",
        "Result" => "std.Result",
        "Vec" => "std.Vec",
        "Portable" => "std.Portable",
        "Shareable" => "std.Shareable",
        "Copy" => "std.Copy",
        "Clone" => "std.Clone",
        "Discard" => "std.Discard",
        "Storable" => "std.Storable",
        "Arena" => "std.mem.Arena",
        "Shared" => "std.sync.Shared",
        "Mutex" => "std.sync.Mutex",
        "Atomic" => "std.sync.Atomic",
        "Gen" => "std.Gen",
        _ => return None,
    })
}
