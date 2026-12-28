//! Callback / dynamic-dispatch edge synthesis.
//!
//! This is the Rust counterpart of `callback-synthesizer.ts`. It runs after
//! normal reference resolution and adds reachability edges for runtime dispatch
//! mechanisms that tree-sitter cannot see statically.
//!
//! 合成边的目标不是“猜完整运行时”，而是补足 agent 最常追问的端到端 flow。
//! 每条启发式边都带 provenance/metadata，方便 explore/node 在输出里说明来源。

use std::collections::HashSet;

use crate::db::queries::QueryBuilder;
use crate::db::sqlite_adapter::SqliteResult;

use super::types::ResolutionContext;

mod arkts;
mod callbacks;
mod celery;
mod common;
mod erlang;
mod gin;
mod go;
mod go_grpc;
mod http_tier;
mod java_xml;
mod laravel_event;
mod mediatr;
mod mobile;
mod overrides;
mod queue_tier;
mod react;
mod redux;
mod sidekiq;
mod socket_tier;
mod spring_event;
mod tauri;
mod templates;
mod terraform;
mod vue_store;

use callbacks::{closure_collection_edges, event_emitter_edges, field_channel_edges};
use gin::gin_middleware_chain_edges;
use go::{go_cross_file_method_contains_edges, go_implements_edges, go_interface_assignment_edges};
use go_grpc::go_grpc_stub_impl_edges;
use java_xml::mybatis_java_xml_edges;
use mobile::{
    expo_cross_platform_edges, fabric_native_impl_edges, rn_cross_platform_edges, rn_event_edges,
};
use overrides::{
    cpp_override_edges, flutter_build_edges, interface_override_edges, kotlin_expect_actual_edges,
};
use react::{react_jsx_child_edges, react_render_edges};
use templates::{pascal_form_edges, svelte_kit_load_edges, vue_template_edges};

/// Synthesize dispatcher-to-callback/dynamic edges and persist them.
pub fn synthesize_callback_edges(
    queries: &mut QueryBuilder,
    ctx: &mut dyn ResolutionContext,
) -> usize {
    synthesize_callback_edges_with_progress(queries, ctx, |_, _, _| {}).unwrap_or_else(|err| {
        crate::errors::log_error(&format!("Dynamic dispatch failed: {err}"), None);
        0
    })
}

pub(crate) fn synthesize_callback_edges_with_progress(
    queries: &mut QueryBuilder,
    ctx: &mut dyn ResolutionContext,
    report: impl FnMut(&str, usize, usize),
) -> SqliteResult<usize> {
    queries.with_savepoint(|q| rebuild_dispatch(q, ctx, report))
}

fn rebuild_dispatch(
    queries: &mut QueryBuilder,
    ctx: &mut dyn ResolutionContext,
    mut report: impl FnMut(&str, usize, usize),
) -> SqliteResult<usize> {
    let _line_cache_scope = common::LineCacheScope;
    report("Normalizing routes", 0, 0);
    // Framework post-extract hooks are not run by the native pipeline. Finalize
    // HTTP registration names here, after all files and routes are available.
    let normalized_routes = http_tier::normalize_routes(ctx);
    for route in &normalized_routes {
        queries.update_node(route)?;
    }
    // 这两类 Go 边是结构修补：抽取器可能因为 receiver/type 分文件而漏 contains，
    // 或缺少显式 implements。它们先写入 DB，供后续启发式 pass 复用。
    report("Go methods", 0, 0);
    let go_method_contains = go_cross_file_method_contains_edges(queries);
    if !go_method_contains.is_empty() {
        queries.insert_edges(&go_method_contains)?;
    }

    report("Go implementations", 0, 0);
    let go_impl = go_implements_edges(queries, ctx);
    if !go_impl.is_empty() {
        queries.insert_edges(&go_impl)?;
    }

    let mut all = Vec::new();
    // Keep labels and execution order together. Each pass can borrow the same
    // mutable context, and the total follows additions to this list.
    macro_rules! run_passes {
        ($($label:literal => $action:expr),+ $(,)?) => {{
            let total = [$($label),+].len();
            let mut done = 0;
            $(
                report($label, done, total);
                $action;
                done += 1;
            )+
            report("Dynamic dispatch", done, total);
        }};
    }
    let mut callable_files = Vec::new();
    let mut socket_sites = socket_tier::SocketSites::new();
    run_passes! {
        "ArkTS state" => all.extend(arkts::state_build_edges(queries, ctx)),
        "Erlang behaviours" => all.extend(erlang::behaviour_edges(queries, ctx)),
        "Terraform state" => all.extend(terraform::terraform_remote_state_edges(ctx)),
        "Field callbacks" => {
            callable_files.extend(queries.get_callable_file_paths()?);
            all.extend(field_channel_edges(queries, ctx, &callable_files));
        },
        "Closures" => all.extend(closure_collection_edges(queries, ctx, &callable_files)),
        "Sockets" => all.extend(socket_tier::dispatch_edges(ctx, &mut socket_sites)),
        "Event emitters" => all.extend(event_emitter_edges(ctx, &socket_sites)),
        "Redux thunks" => all.extend(redux::redux_thunk_edges(ctx)),
        "RTK Query" => all.extend(redux::rtk_query_edges(ctx)),
        "Vue stores" => all.extend(vue_store::vue_store_edges(ctx)),
        "Celery" => all.extend(celery::dispatch_edges(ctx)),
        "Sidekiq" => all.extend(sidekiq::dispatch_edges(ctx)),
        "MediatR" => all.extend(mediatr::dispatch_edges(ctx)),
        "Spring events" => all.extend(spring_event::dispatch_edges(ctx)),
        "Laravel events" => all.extend(laravel_event::dispatch_edges(ctx)),
        "HTTP routes" => all.extend(http_tier::dispatch_edges(ctx, &normalized_routes)),
        "Message queues" => all.extend(queue_tier::dispatch_edges(ctx)),
        "Tauri commands" => all.extend(tauri::command_edges(ctx)),
        "Tauri events" => all.extend(tauri::event_edges(ctx)),
        "React render" => all.extend(react_render_edges(queries, ctx)),
        "JSX children" => all.extend(react_jsx_child_edges(ctx)),
        "Vue templates" => all.extend(vue_template_edges(ctx)),
        "SvelteKit loads" => all.extend(svelte_kit_load_edges(ctx)),
        "Pascal forms" => all.extend(pascal_form_edges(ctx)),
        "Go interfaces" => all.extend(go_interface_assignment_edges(ctx)),
        "Flutter builds" => all.extend(flutter_build_edges(queries, ctx)),
        "C++ overrides" => all.extend(cpp_override_edges(queries)),
        "Interface overrides" => all.extend(interface_override_edges(queries)),
        "Kotlin actuals" => all.extend(kotlin_expect_actual_edges(queries)),
        "React Native events" => all.extend(rn_event_edges(ctx)),
        "Fabric bindings" => all.extend(fabric_native_impl_edges(ctx)),
        "Expo modules" => all.extend(expo_cross_platform_edges(queries)),
        "React Native bindings" => all.extend(rn_cross_platform_edges(queries)),
        "MyBatis" => all.extend(mybatis_java_xml_edges(queries)),
        "Go gRPC" => all.extend(go_grpc_stub_impl_edges(queries)),
        "Gin middleware" => all.extend(gin_middleware_chain_edges(queries, ctx)),
    }

    let total = all.len();
    let mut merged = Vec::new();
    let mut seen = HashSet::new();
    for (done, edge) in all.into_iter().enumerate() {
        if done % 256 == 0 {
            report("Merging dynamic edges", done, total);
        }
        // 多个 pass 可能推导出同一 source/target，保留一条即可，避免 explore path
        // 因重复边膨胀。
        let key = format!("{}>{}", edge.source, edge.target);
        if seen.insert(key) {
            merged.push(edge);
        }
    }
    if total > 0 {
        report("Merging dynamic edges", total, total);
    }
    // Defer acquiring the SQLite writer until replacement is ready. On
    // projects without structural repairs the scan above stays read-only.
    report("Clearing old registrations", 0, 0);
    queries.delete_registration_edges()?;
    if !merged.is_empty() {
        report("Saving dynamic edges", 0, merged.len());
        let mut saved = 0;
        for batch in merged.chunks(512) {
            queries.insert_edges_in_transaction(batch)?;
            saved += batch.len();
            report("Saving dynamic edges", saved, merged.len());
        }
    }
    Ok(merged.len() + go_impl.len() + go_method_contains.len())
}
