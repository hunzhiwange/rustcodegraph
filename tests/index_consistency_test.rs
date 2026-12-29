//! End-to-end checks against real project files and the persisted SQLite graph.
use rustcodegraph::{CodeGraph, EdgeKind, NodeKind};
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Project {
    root: PathBuf,
    cg: CodeGraph,
}
impl Project {
    fn new(files: &[(&str, &str)]) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "rcg-consistency-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let cg = CodeGraph::init_sync(&root).unwrap();
        let p = Self { root, cg };
        for (path, source) in files {
            p.write(path, source);
        }
        p
    }
    fn write(&self, path: &str, source: &str) {
        let file = self.root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, source).unwrap();
    }
    fn index(&mut self) {
        let result = self.cg.index_all(Default::default());
        assert!(result.success, "{:?}", result.errors);
    }
    fn sync(&mut self) {
        self.cg.try_sync(Default::default()).unwrap();
    }
    fn calls(&mut self, name: &str) -> Vec<String> {
        let target = self
            .cg
            .get_nodes_by_name(name)
            .into_iter()
            .find(|n| n.kind == NodeKind::Function)
            .unwrap();
        let mut calls = self
            .cg
            .get_callees(&target.id, 1)
            .into_iter()
            .filter(|e| e.edge.kind == EdgeKind::Calls)
            .map(|e| format!("{}#{}", e.node.file_path, e.node.name))
            .collect::<Vec<_>>();
        calls.sort();
        calls
    }
}
impl Drop for Project {
    fn drop(&mut self) {
        self.cg.close();
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn explicit_import_beats_nearby_names_in_full_and_incremental_graphs() {
    let mut p = Project::new(&[
        ("app/local.ts", "export function perform() {}"),
        ("other/lib.ts", "export function perform() {}"),
        (
            "app/entry.ts",
            "import {perform} from '../other/lib'; export function startHere(){perform();}",
        ),
    ]);
    p.index();
    assert_eq!(p.calls("startHere"), ["other/lib.ts#perform"]);
    assert_eq!(p.cg.get_file_dependencies("app/entry.ts"), ["other/lib.ts"]);
    p.write(
        "app/entry.ts",
        "import {perform} from './local'; export function startHere(){perform();}",
    );
    p.sync();
    assert_eq!(p.calls("startHere"), ["app/local.ts#perform"]);
    p.index();
    assert_eq!(p.calls("startHere"), ["app/local.ts#perform"]);
}

#[test]
fn imported_bindings_respect_aliases_shadowing_and_missing_exports() {
    let mut p = Project::new(&[
        (
            "a.ts",
            "export function launch() {}\nexport function missing() {}",
        ),
        ("real.ts", "export function actual() {}"),
        (
            "main.ts",
            r#"import {actual as launch, missing} from './real';
export function invoke(){launch();}
export function shadow(launch:()=>void){launch();}
export function invalid(){missing();}"#,
        ),
    ]);
    p.index();
    assert_eq!(p.calls("invoke"), ["real.ts#actual"]);
    assert!(p.calls("shadow").is_empty());
    assert!(p.calls("invalid").is_empty());
    assert!(p.cg.get_file_dependents("a.ts").is_empty());
}

#[test]
fn default_and_namespace_reexports_reach_the_declared_implementation() {
    let mut p = Project::new(&[
        (
            "lib.ts",
            "export function unrelated() {}\nexport default function actual() {}",
        ),
        ("barrel.ts", "export {default as action} from './lib';"),
        (
            "main.ts",
            "import launch from './lib';\nimport * as api from './barrel';\nexport function direct(){launch();}\nexport function indirect(){api.action();}",
        ),
    ]);
    p.index();
    assert_eq!(p.calls("direct"), ["lib.ts#actual"]);
    assert_eq!(p.calls("indirect"), ["lib.ts#actual"]);
}

#[test]
fn retargeting_a_barrel_rebinds_unchanged_callers() {
    let mut p = Project::new(&[
        ("one.ts", "export function first() {}"),
        ("two.ts", "export function second() {}"),
        ("barrel.ts", "export {first as action} from './one';"),
        (
            "main.ts",
            "import {action} from './barrel'; export function invoke(){action();}",
        ),
    ]);
    p.index();
    assert_eq!(p.calls("invoke"), ["one.ts#first"]);
    p.write("barrel.ts", "export {second as action} from './two';");
    p.sync();
    assert_eq!(p.calls("invoke"), ["two.ts#second"]);
    p.index();
    assert_eq!(p.calls("invoke"), ["two.ts#second"]);
}

#[test]
fn explicit_index_files_updates_only_the_requested_paths() {
    let mut p = Project::new(&[
        ("a.ts", "export function first() {}"),
        ("b.ts", "export function second() {}"),
    ]);
    let result = p.cg.index_files(&["./a.ts".into(), "a.ts".into()]);
    assert!(result.success);
    assert_eq!(result.files_indexed, 1);
    assert!(p.cg.get_file("b.ts").is_none());
    p.index();
    p.write("a.ts", "export function replaceFirst() {}");
    p.write("b.ts", "export function replaceSecond() {}");
    let result =
        p.cg.index_files(&[p.root.join("a.ts").to_string_lossy().into_owned()]);
    assert!(result.success);
    assert_eq!(result.files_indexed, 1);
    assert_eq!(p.cg.get_nodes_by_name("replaceFirst").len(), 1);
    assert_eq!(p.cg.get_nodes_by_name("second").len(), 1);
    assert!(p.cg.get_nodes_by_name("replaceSecond").is_empty());
    assert_eq!(p.cg.index_files(&[]).files_indexed, 0);
    assert_eq!(p.cg.get_nodes_by_name("second").len(), 1);
    fs::remove_file(p.root.join("a.ts")).unwrap();
    assert!(p.cg.index_files(&["a.ts".into()]).success);
    assert!(p.cg.get_file("a.ts").is_none());
}

#[test]
fn context_budget_cannot_leave_dangling_roots_or_restore_filtered_edges() {
    let mut p = Project::new(&[(
        "a.ts",
        "export function startOrder(){finishOrder();}\nexport function finishOrder() {}",
    )]);
    p.index();
    for n in 0..=2 {
        let o =
            serde_json::from_value(json!({"maxNodes":n,"searchLimit":2,"edgeKinds":["imports"]}))
                .unwrap();
        let g =
            p.cg.find_relevant_context("startOrder finishOrder", Some(o));
        assert_eq!(g.nodes.len(), n);
        assert_eq!(g.roots.len(), n);
        assert!(g.roots.iter().all(|id| g.nodes.contains_key(id)));
        assert!(g.edges.iter().all(|edge| edge.kind == EdgeKind::Imports));
    }
}

#[test]
fn context_hierarchy_respects_requested_kinds_and_zero_depth() {
    let mut p = Project::new(&[(
        "a.ts",
        "export class ParentController {}\nexport class ChildController extends ParentController {}",
    )]);
    p.index();
    for options in [json!({"traversalDepth":0}), json!({"edgeKinds":["calls"]})] {
        let mut options = options;
        options["searchLimit"] = json!(1);
        let g = p.cg.find_relevant_context(
            "ChildController",
            Some(serde_json::from_value(options).unwrap()),
        );
        assert_eq!(g.nodes.len(), 1);
        assert!(g.edges.is_empty());
    }
}

#[test]
fn missing_module_and_nested_forwarding_recover_across_sync_and_reopen() {
    let mut p = Project::new(&[
        ("src/leaf.ts", "export function handleOrder(){return 1;}"),
        ("src/mid.ts", "export * from './leaf';"),
        ("src/api.ts", "export {handleOrder as submit} from './mid';"),
        (
            "app.ts",
            "import {submit} from './src/api'; export function processOrder(){submit();}",
        ),
    ]);
    p.index();
    assert_eq!(p.calls("processOrder"), ["src/leaf.ts#handleOrder"]);
    fs::remove_file(p.root.join("src/leaf.ts")).unwrap();
    p.sync();
    assert!(p.calls("processOrder").is_empty());
    p.cg.close();
    p.cg = CodeGraph::open_sync(&p.root).unwrap();
    p.write("src/leaf.ts", "export function handleOrder(){return 2;}");
    let mut steps = Vec::new();
    p.cg.try_sync_with_progress(Default::default(), |e| steps.push(e))
        .unwrap();
    assert_eq!(p.calls("processOrder"), ["src/leaf.ts#handleOrder"]);
    for step in ["Checking new module paths", "Resolving module importers"] {
        assert!(
            steps
                .iter()
                .any(|e| e.step.as_deref() == Some(step) && e.total > 0 && e.current == e.total),
            "{step} missing"
        );
    }
    p.write("src/mid.ts", "export * from './other';");
    p.write("src/other.ts", "export function handleOrder(){return 3;}");
    p.sync();
    assert_eq!(p.calls("processOrder"), ["src/other.ts#handleOrder"]);
    assert!(p.cg.get_file_dependents("src/leaf.ts").is_empty());
}

#[test]
fn sdk_reports_detected_frameworks_project_name_and_unique_routes() {
    let mut p = Project::new(&[
        (
            "package.json",
            r#"{"name":"@scope/PaymentFlow","dependencies":{"express":"*"}}"#,
        ),
        (
            "app.ts",
            r#"import express from 'express';
const app = express();
function getA() { return 1; }
function getB() { return 2; }
function getC() { return 3; }
app.get('/alpha', getA);
app.get('/beta', getB);
app.get('/gamma', getC);"#,
        ),
    ]);
    p.index();
    assert!(
        p.cg.get_detected_frameworks()
            .iter()
            .any(|s| s == "express")
    );
    assert!(p.cg.get_project_name_tokens().contains("paymentflow"));
    let top = p.cg.get_top_route_file().unwrap();
    assert_eq!(
        (top.file_path.as_str(), top.route_count, top.total_routes),
        ("app.ts", 3, 3)
    );
    let all = p.cg.get_routing_manifest(None).unwrap();
    assert_eq!(all.entries.len(), 3);
    assert_eq!(all.total_routes, 3);
    assert_eq!(all.top_handler_file_count, 3);
    let limited = p.cg.get_routing_manifest(Some(1)).unwrap();
    assert_eq!(limited.total_routes, 3);
    assert_eq!(limited.entries.len(), 1);
    assert_eq!(limited.entries[0].handler, "getA");
    assert_eq!(limited.entries[0].url, "GET /alpha");
    assert!(p.cg.get_routing_manifest(Some(0)).is_none());
}

#[test]
fn long_dependency_chain_reports_the_cycle_without_recursive_stack_growth() {
    let mut p = Project::new(&[]);
    let db = rusqlite::Connection::open(p.root.join(".rustcodegraph/rustcodegraph.db")).unwrap();
    db.execute_batch("BEGIN;
        WITH RECURSIVE seq(n) AS (SELECT 0 UNION ALL SELECT n+1 FROM seq WHERE n<4095)
        INSERT INTO files(path,content_hash,language,size,modified_at,indexed_at)
          SELECT printf('file%04d.ts',n),'x','typescript',0,0,1 FROM seq;
        INSERT INTO nodes(id,name,qualified_name,file_path,language,kind,start_line,end_line,start_column,end_column,updated_at)
          SELECT path,path,path,path,language,'file',1,1,0,0,1 FROM files;
        INSERT INTO edges(source,target,kind)
          SELECT path, CASE WHEN path='file4095.ts' THEN 'file4093.ts' ELSE printf('file%04d.ts',CAST(substr(path,5,4) AS INTEGER)+1) END,'imports' FROM files;
        COMMIT;").unwrap();
    let cycles = p.cg.find_circular_dependencies();
    assert_eq!(cycles, [vec!["file4093.ts", "file4094.ts", "file4095.ts"]]);
}

#[test]
fn import_syntax_ignores_examples_and_distinguishes_default_from_named_exports() {
    let mut p = Project::new(&[
        ("decoy.ts", "export function launch() {}"),
        (
            "impl.ts",
            "export default function primary() {}\nexport function processOrder() {}",
        ),
        (
            "entry.ts",
            r#"// import {launch} from './decoy';
const example = "import {launch} from './decoy'";
import { /* public alias */ processOrder as launch, default as defaultHandler, primary as wrong } from './impl';
export function invoke(){launch();}
export function runDefault(){defaultHandler();}
export function invalid(){wrong();}
export function viaParameter(processOrder:()=>void){processOrder();}"#,
        ),
    ]);
    p.index();
    assert_eq!(p.calls("invoke"), ["impl.ts#processOrder"]);
    assert_eq!(p.calls("runDefault"), ["impl.ts#primary"]);
    assert!(p.calls("invalid").is_empty());
    assert!(p.calls("viaParameter").is_empty());
}

#[test]
fn emitted_js_paths_rebind_when_typescript_sources_appear() {
    let mut p = Project::new(&[(
        "entry.ts",
        "import {serve as launch} from './core.js'; export function mainEntry(){launch();}",
    )]);
    p.index();
    assert!(p.calls("mainEntry").is_empty());
    p.write("core.ts", "export function serve() {}");
    p.sync();
    assert_eq!(p.calls("mainEntry"), ["core.ts#serve"]);
    p.index();
    assert_eq!(p.calls("mainEntry"), ["core.ts#serve"]);
}

#[test]
fn file_context_reports_its_own_imports_and_a_cycle_never_lists_itself_as_ancestor() {
    let mut p = Project::new(&[
        (
            "a.ts",
            "import { work } from './b'; export function entry(){work();}",
        ),
        ("b.ts", "export function work(){}"),
    ]);
    p.index();
    let file =
        p.cg.get_nodes_in_file("a.ts")
            .into_iter()
            .find(|n| n.kind == NodeKind::File)
            .unwrap();
    let entry = p.cg.get_nodes_by_name("entry").remove(0);
    assert!(
        p.cg.get_context(&file.id)
            .unwrap()
            .imports
            .iter()
            .any(|n| n.file_path == "b.ts")
    );
    let db = rusqlite::Connection::open(p.root.join(".rustcodegraph/rustcodegraph.db")).unwrap();
    db.execute(
        "INSERT INTO edges(source,target,kind) VALUES(?,?,'contains')",
        [&entry.id, &file.id],
    )
    .unwrap();
    let ancestors = p.cg.get_ancestors(&entry.id);
    assert_eq!(ancestors.len(), 1);
    assert_eq!(ancestors[0].id, file.id);
}

#[test]
fn javascript_function_can_have_both_a_default_and_a_named_export() {
    let mut p = Project::new(&[
        (
            "service.js",
            "export const launch = () => 1;\nexport default launch;",
        ),
        (
            "main.js",
            "import execute, { launch as run } from './service.js';\nexport function byName(){run();}\nexport function byDefault(){execute();}",
        ),
    ]);
    p.index();
    assert_eq!(p.calls("byName"), ["service.js#launch"]);
    assert_eq!(p.calls("byDefault"), ["service.js#launch"]);
}

fn event_project() -> Project {
    Project::new(&[
        (
            "src/emitter.ts",
            "export class Emitter {\n  bus: any;\n  ping() {\n    this.bus.emit('ping');\n  }\n}\n",
        ),
        (
            "src/handler.ts",
            "export function onPing() { return 'pong'; }\n",
        ),
        (
            "src/registration.ts",
            "import { onPing } from './handler';\nexport function register(bus: any) {\n  bus.on('ping', onPing);\n}\n",
        ),
    ])
}

fn graph_db(p: &Project) -> rusqlite::Connection {
    rusqlite::Connection::open(p.root.join(".rustcodegraph/rustcodegraph.db")).unwrap()
}

fn event_sites(db: &rusqlite::Connection) -> Vec<String> {
    db.prepare(
        "SELECT json_extract(e.metadata,'$.registeredAt') FROM edges e
        JOIN nodes s ON s.id=e.source JOIN nodes t ON t.id=e.target
        WHERE s.name='ping' AND t.name='onPing' AND e.kind='calls'
          AND json_extract(e.metadata,'$.synthesizedBy')='event-emitter'",
    )
    .unwrap()
    .query_map([], |r| r.get(0))
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

#[test]
fn removing_an_event_registration_invalidates_unchanged_endpoints() {
    let mut p = event_project();
    p.index();
    let db = graph_db(&p);
    assert_eq!(event_sites(&db).len(), 1);
    fs::remove_file(p.root.join("src/registration.ts")).unwrap();
    p.sync();
    assert!(event_sites(&db).is_empty());
    p.index();
    assert!(event_sites(&db).is_empty());
}

#[test]
fn inline_dispatch_uses_the_real_emitter_and_registration_lines() {
    let mut p = event_project();
    p.write(
        "src/emitter.ts",
        "export function ping(bus:any) { bus.emit('ping'); }\r\nexport function unrelated() {}\r\n",
    );
    p.index();
    let db = graph_db(&p);
    assert_eq!(event_sites(&db), ["src/registration.ts:3"]);
    assert!(p.calls("unrelated").is_empty());
}

#[test]
fn failed_dispatch_replacement_rolls_back_and_retries_on_a_clean_scan() {
    let mut p = event_project();
    p.index();
    let db = graph_db(&p);
    let before = event_sites(&db);
    assert_eq!(before.len(), 1);
    db.execute_batch("CREATE TRIGGER fail_dispatch BEFORE INSERT ON edges
         WHEN NEW.provenance='heuristic' AND json_extract(NEW.metadata,'$.synthesizedBy')='event-emitter'
         BEGIN SELECT RAISE(ABORT, 'dispatch failed'); END;").unwrap();
    p.write(
        "src/registration.ts",
        "import { onPing } from './handler';\nbus.on('ping', onPing);\n",
    );
    let err = p.cg.try_sync(Default::default()).unwrap_err();
    assert!(err.contains("dispatch failed"), "{err}");
    assert_eq!(event_sites(&db), before);
    db.execute_batch("DROP TRIGGER fail_dispatch").unwrap();
    p.cg.close();
    p.cg = CodeGraph::open_sync(&p.root).unwrap();
    p.sync();
    assert_eq!(event_sites(&db), ["src/registration.ts:2"]);
    let mut synthesis = false;
    p.cg.try_sync_with_progress(Default::default(), |e| {
        synthesis |= e.phase == "Synthesizing graph"
    })
    .unwrap();
    assert!(!synthesis);
}

#[test]
fn finalization_failure_survives_an_empty_queue_and_reports_recovery() {
    let mut p = event_project();
    let db = graph_db(&p);
    db.execute_batch(
        "CREATE TRIGGER fail_watermark BEFORE INSERT ON project_metadata
        WHEN NEW.key='deduplicated_edge_id' BEGIN SELECT RAISE(ABORT, 'watermark failed'); END;",
    )
    .unwrap();
    let mut steps = Vec::new();
    let result =
        p.cg.index_all_with_progress(Default::default(), |e| steps.extend(e.step));
    assert!(!result.success && format!("{:?}", result.errors).contains("watermark failed"));
    assert!(steps.iter().any(|s| s == "Recording pending graph work"));
    assert_eq!(
        db.query_row("SELECT count(*) FROM unresolved_refs", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    db.execute_batch("DROP TRIGGER fail_watermark").unwrap();
    steps.clear();
    p.cg.try_sync_with_progress(Default::default(), |e| steps.extend(e.step))
        .unwrap();
    assert!(steps.iter().any(|s| s == "Completing graph update"));
    assert_eq!(event_sites(&db).len(), 1);
}

#[test]
fn failed_second_pass_keeps_only_deferred_sites_for_retry() {
    let mut p = Project::new(&[
        (
            "base.ts",
            "export class FormBase { handleSubmit(): void {} }",
        ),
        (
            "main.ts",
            "import {FormBase} from './base';\nexport class LoginForm extends FormBase { wire(): void {} }",
        ),
    ]);
    p.index();
    let db = graph_db(&p);
    // Simulate a queued batch on disk. The first pass can finish its ordinary
    // reference, while this.handleSubmit needs the persisted extends edge.
    db.execute_batch("
        INSERT INTO unresolved_refs(from_node_id,reference_name,reference_kind,line,col,file_path,language)
        SELECT id,'this.handleSubmit','function_ref',2,25,'main.ts','typescript' FROM nodes WHERE name='wire';
        INSERT INTO unresolved_refs(from_node_id,reference_name,reference_kind,line,col,file_path,language)
        SELECT id,'missing','calls',2,35,'main.ts','typescript' FROM nodes WHERE name='wire';
        CREATE TRIGGER fail_inherited BEFORE INSERT ON edges WHEN json_extract(NEW.metadata,'$.fnRef')=1
        BEGIN SELECT RAISE(ABORT, 'inherited failed'); END;
    ").unwrap();
    let err = p.cg.try_sync(Default::default()).unwrap_err();
    assert!(err.contains("inherited failed"), "{err}");
    assert_eq!(
        db.query_row(
            "SELECT group_concat(reference_name) FROM unresolved_refs",
            [],
            |r| r.get::<_, String>(0)
        )
        .unwrap(),
        "this.handleSubmit"
    );
    db.execute_batch("DROP TRIGGER fail_inherited").unwrap();
    p.cg.close();
    p.cg = CodeGraph::open_sync(&p.root).unwrap();
    p.sync();
    assert_eq!(
        db.query_row("SELECT count(*) FROM unresolved_refs", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(db.query_row("SELECT count(*) FROM edges e JOIN nodes s ON e.source=s.id JOIN nodes t ON e.target=t.id
        WHERE s.name='wire' AND t.name='handleSubmit' AND json_extract(e.metadata,'$.fnRef')=1",[],|r|r.get::<_,i64>(0)).unwrap(),1);
}

#[test]
fn finishing_an_older_generation_cannot_acknowledge_a_newer_sync() {
    let mut p = event_project();
    let db = graph_db(&p);
    let mut replaced = false;
    let result = p.cg.index_all_with_progress(Default::default(), |e|{
        if e.step.as_deref()==Some("Deduplicating stored edges"){
            // A second connection commits after synthesis, before cleanup.
            replaced = db.execute("UPDATE project_metadata SET value='newer' WHERE key='pending_graph_finalization'", []).unwrap()==1;
        }
    });
    assert!(result.success && replaced);
    let pending = || {
        db.query_row("SELECT count(*) FROM project_metadata WHERE key='pending_graph_finalization' AND value='newer'",[],|r|r.get::<_,i64>(0)).unwrap()
    };
    assert_eq!(pending(), 1);
    p.sync();
    assert_eq!(pending(), 0);
}

#[test]
fn a_legacy_queue_still_retries_when_only_dispatch_failed() {
    let mut p = event_project();
    p.index();
    let db = graph_db(&p);
    db.execute_batch("DELETE FROM edges WHERE json_extract(metadata,'$.synthesizedBy')='event-emitter';
        INSERT INTO unresolved_refs(from_node_id, reference_name,reference_kind,line,col,file_path,language)
        SELECT id,'missing','calls',4,4,'src/emitter.ts','typescript' FROM nodes WHERE name='ping';
        CREATE TRIGGER fail_write BEFORE INSERT ON edges WHEN NEW.provenance='heuristic'
        BEGIN SELECT RAISE(ABORT, 'write failed'); END;").unwrap();
    assert!(p.cg.try_sync(Default::default()).is_err());
    db.execute_batch("DROP TRIGGER fail_write").unwrap();
    p.sync();
    assert_eq!(event_sites(&db).len(), 1);
}

#[test]
fn removing_a_callback_subscription_clears_its_dispatch_link() {
    let mut p = Project::new(&[
        (
            "src/dispatcher.ts",
            "export class Scene {\n listeners = new Set<Function>();\n onChange(fn:Function){ this.listeners.add(fn); }\n notify(){ this.listeners.forEach(f=>f()); }\n}",
        ),
        ("src/handler.ts", "export function redraw() { return 1; }"),
        (
            "src/wire.ts",
            "import {Scene} from './dispatcher';\nimport {redraw} from './handler';\nexport function wire(scene:Scene) {\n scene.onChange(redraw);\n}",
        ),
    ]);
    p.index();
    let db = graph_db(&p);
    let count = || {
        db.query_row(
            "SELECT count(*) FROM edges WHERE json_extract(metadata,'$.synthesizedBy')='callback'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert_eq!(count(), 1);
    fs::remove_file(p.root.join("src/wire.ts")).unwrap();
    p.sync();
    assert_eq!(count(), 0);
}

#[test]
fn socket_calls_do_not_cross_into_local_event_handlers_in_the_same_file() {
    let mut p = Project::new(&[(
        "client.ts",
        r#"import { io } from 'socket.io-client';
const socket = io();
function handlePing() {}
bus.on('ping', handlePing);
export function sendRemote() { socket.emit('ping'); }
export function sendLocal() { bus.emit('ping'); }
export function example() { /* bus.emit('ping') */ return "bus.emit('ping')"; }
"#,
    )]);
    p.index();
    assert_eq!(p.calls("sendLocal"), ["client.ts#handlePing"]);
    assert!(p.calls("sendRemote").is_empty());
    assert!(p.calls("example").is_empty());
}

#[test]
fn event_scanning_does_not_reserve_the_writer_and_reports_saved_edges() {
    let mut p = event_project();
    let db = graph_db(&p);
    db.busy_timeout(std::time::Duration::ZERO).unwrap();
    let mut checked = false;
    let mut saved = Vec::new();
    let result =
        p.cg.index_all_with_progress(Default::default(), |e| match e.step.as_deref() {
            Some("Event emitters") => {
                db.execute_batch("BEGIN IMMEDIATE; ROLLBACK").unwrap();
                checked = true;
            }
            Some("Saving dynamic edges") => saved.push((e.current, e.total)),
            _ => {}
        });
    assert!(result.success && checked);
    assert_eq!(saved, [(0, 1), (1, 1)]);
}

fn ts_paths(dir: &str) -> String {
    json!({"compilerOptions":{"paths":{"@lib/*":[format!("{dir}/*")]}}}).to_string()
}

#[test]
fn module_config_changes_retarget_an_unchanged_barrel_and_callers() {
    let mut p = Project::new(&[
        ("tsconfig.json", &ts_paths("first")),
        ("first/order.ts", "export function runOrder() {}"),
        ("second/order.ts", "export function runOrder() {}"),
        ("barrel.ts", "export {runOrder} from '@lib/order';"),
        ("api.ts", "export {runOrder} from './barrel';"),
        (
            "main.ts",
            "import {runOrder} from './api'; export function submit(){runOrder();}",
        ),
        ("unrelated.ts", "export function other() {}"),
    ]);
    let mut steps = Vec::new();
    assert!(
        p.cg.index_all_with_progress(Default::default(), |e| steps.extend(e.step))
            .success
    );
    assert_eq!(p.calls("submit"), ["first/order.ts#runOrder"]);
    p.write("tsconfig.json", &ts_paths("second"));
    p.cg.close();
    p.cg = CodeGraph::open_sync(&p.root).unwrap();
    let result =
        p.cg.try_sync_with_progress(Default::default(), |e| steps.extend(e.step))
            .unwrap();
    assert_eq!(p.calls("submit"), ["second/order.ts#runOrder"]);
    assert!(
        !result
            .changed_file_paths
            .unwrap_or_default()
            .iter()
            .any(|path| path == "unrelated.ts")
    );
    for step in [
        "Checking module configuration",
        "Finding affected imports",
        "Saving module configuration",
    ] {
        assert!(steps.iter().any(|s| s == step), "{step}");
    }
    p.write(
        "tsconfig.json",
        &format!("// whitespace only\n{}", ts_paths("second")),
    );
    assert_eq!(p.cg.try_sync(Default::default()).unwrap().nodes_updated, 0);
    fs::remove_file(p.root.join("tsconfig.json")).unwrap();
    p.sync();
    assert!(p.calls("submit").is_empty());
    p.write("jsconfig.json", &ts_paths("first"));
    p.sync();
    assert_eq!(p.calls("submit"), ["first/order.ts#runOrder"]);
}

#[test]
fn module_config_new_targets_and_emitted_extensions_are_resolved() {
    let mut p = Project::new(&[
        ("tsconfig.json", &ts_paths("shared")),
        (
            "main.ts",
            "import {startJob} from '@lib/job.js'; export function execute(){startJob();}",
        ),
        ("decoy.ts", "export function startJob() {}"),
    ]);
    p.index();
    assert!(p.calls("execute").is_empty());
    p.write("shared/job.ts", "export function startJob() {}");
    p.sync();
    assert_eq!(p.calls("execute"), ["shared/job.ts#startJob"]);
    p.index();
    assert_eq!(p.calls("execute"), ["shared/job.ts#startJob"]);
    p.write("shared/job.ts", "export function replacement() {}");
    p.sync();
    assert!(p.calls("execute").is_empty());
    p.write("shared/job.ts", "export function startJob() {return 123;}");
    p.sync();
    assert_eq!(p.calls("execute"), ["shared/job.ts#startJob"]);
}

#[test]
fn module_config_workspace_package_move_rebinds_without_source_edits() {
    let mut p = Project::new(&[
        ("package.json", r#"{"workspaces":["packages/*"]}"#),
        ("packages/a/package.json", r#"{"name":"@pkg/order"}"#),
        ("packages/b/package.json", r#"{"name":"@pkg/spare"}"#),
        ("packages/a/index.ts", "export function runOrder() {}"),
        ("packages/b/index.ts", "export function runOrder() {}"),
        (
            "app.ts",
            "import {runOrder} from '@pkg/order'; export function submit(){runOrder();}",
        ),
    ]);
    p.index();
    assert_eq!(p.calls("submit"), ["packages/a/index.ts#runOrder"]);
    p.write("packages/a/package.json", r#"{"name":"@pkg/spare"}"#);
    p.write("packages/b/package.json", r#"{"name":"@pkg/order"}"#);
    p.sync();
    assert_eq!(p.calls("submit"), ["packages/b/index.ts#runOrder"]);
}

#[test]
fn module_config_wildcard_prefix_and_suffix_cannot_overlap() {
    use rustcodegraph::resolution::path_aliases::{apply_aliases, load_project_aliases};
    let p = Project::new(&[(
        "tsconfig.json",
        r#"{"compilerOptions":{"paths":{"ab*bc":["wrong/*"],"a*":["right/*"]}}}"#,
    )]);
    let map = load_project_aliases(&p.root).unwrap();
    assert_eq!(
        apply_aliases("abc", &map, p.root.to_str().unwrap()),
        ["right/bc"]
    );
}

#[test]
fn failed_source_read_does_not_replace_a_working_index() {
    let mut p = Project::new(&[("app.ts", "export function retained(){}")]);
    p.index();
    let path = p.root.join("app.ts");
    let mut replaced = false;
    let result = p.cg.index_all_with_progress(Default::default(), |event| {
        if !replaced && event.phase == "Parsing code" && event.current == 0 {
            fs::remove_file(&path).unwrap();
            fs::create_dir(&path).unwrap();
            replaced = true;
        }
    });
    assert!(replaced);
    assert!(!result.success, "{result:?}");
    assert_eq!(p.cg.get_nodes_by_name("retained").len(), 1);
}

#[test]
fn failed_module_config_update_is_retried_without_another_edit() {
    let mut p = Project::new(&[
        ("tsconfig.json", &ts_paths("v1")),
        ("v1/order.ts", "export function runOrder() {}"),
        ("v2/order.ts", "export function runOrder() {}"),
        (
            "main.ts",
            "import {runOrder} from '@lib/order'; export function submit(){runOrder();}",
        ),
    ]);
    p.index();
    let db = graph_db(&p);
    db.execute_batch("CREATE TRIGGER fail_main BEFORE INSERT ON files WHEN NEW.path='main.ts' BEGIN SELECT RAISE(ABORT,'test'); END;").unwrap();
    p.write("tsconfig.json", &ts_paths("v2"));
    assert!(p.cg.try_sync(Default::default()).is_err());
    assert_eq!(p.calls("submit"), ["v1/order.ts#runOrder"]);
    db.execute_batch("DROP TRIGGER fail_main").unwrap();
    p.sync();
    assert_eq!(p.calls("submit"), ["v2/order.ts#runOrder"]);
}

#[test]
fn sync_recovers_empty_external_fts_and_preserves_untouched_nodes() {
    let mut p = Project::new(&[
        ("a.ts", "export function original(){}"),
        ("b.ts", "export function retained(){}"),
    ]);
    p.index();
    let db = graph_db(&p);
    db.execute_batch("INSERT INTO nodes_fts(nodes_fts) VALUES('delete-all')")
        .unwrap();
    p.write("a.ts", "export function replacement(){return true;}");
    let mut steps = Vec::new();
    p.cg.try_sync_with_progress(Default::default(), |e| steps.extend(e.step))
        .unwrap();
    assert!(steps.iter().any(|s| s == "Rebuilding search index"));
    db.execute_batch("INSERT INTO nodes_fts(nodes_fts,rank) VALUES('integrity-check',1)")
        .unwrap();
    for name in ["retained", "replacement"] {
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM nodes_fts WHERE name MATCH ?",
                [name],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }
}

#[cfg(unix)]
#[test]
fn unreadable_subtree_does_not_delete_its_graph() {
    use std::os::unix::fs::PermissionsExt;
    let mut p = Project::new(&[("child/entry.ts", "export function keepDuringError(){}")]);
    p.index();
    let dir = p.root.join("child");
    let saved = fs::metadata(&dir).unwrap().permissions();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
    let denied = fs::read_dir(&dir).is_err();
    let sync = p.cg.try_sync(Default::default());
    let full = p.cg.index_all(Default::default());
    fs::set_permissions(&dir, saved).unwrap();
    // Root in a container can still list the directory.
    if denied {
        assert!(sync.is_err());
        assert!(!full.success);
    }
    assert_eq!(p.cg.get_nodes_by_name("keepDuringError").len(), 1);
}

#[test]
fn blood_receiver_scopes_survive_large_files_and_incremental_sync() {
    let source =
        "namespace demo.core\nstruct Reader {}\nfn Reader.load() { ready() }\nfn ready() {}";
    let large = format!("{source}{}", "\n".repeat(5100));
    let mut p = Project::new(&[("reader.blood", &large)]);
    p.index();
    for callee in ["ready", "changed"] {
        if callee == "changed" {
            p.write("reader.blood", &source.replace("ready", callee));
            p.sync();
        }
        let nodes = p.cg.get_nodes_in_file("reader.blood");
        let find = |q: &str| {
            nodes
                .iter()
                .find(|n| n.qualified_name == q)
                .unwrap_or_else(|| panic!("missing {q}: {nodes:?}"))
        };
        let ty = find("demo.core::Reader");
        let method = find("demo.core::Reader::load");
        let target = find(&format!("demo.core::{callee}"));
        assert!(
            p.cg.get_outgoing_edges(&ty.id)
                .iter()
                .any(|e| e.kind == EdgeKind::Contains && e.target == method.id)
        );
        assert!(
            p.cg.get_outgoing_edges(&method.id)
                .iter()
                .any(|e| e.kind == EdgeKind::Calls && e.target == target.id)
        );
    }
}

#[test]
fn blood_calls_require_a_callable_in_the_right_namespace_or_receiver() {
    let mut p = Project::new(&[
        (
            "app.blood",
            r#"namespace app
struct Box {}
fn Box.read(b: Box) {}
fn run(b: Box, other: Other) {
    b.read()
    other.read()
    helper()
    std.path.join()
    std.r#test.TempDir.close_quiet()
    other.clone()
    foreign()
    self(b, other)
}"#,
        ),
        ("local.blood", "namespace app\nfn helper() {}"),
        ("lib.blood", "namespace std.path\npub fn join() {}"),
        (
            "test.blood",
            "namespace std.r#test\npub fn TempDir.close_quiet() {}",
        ),
        (
            "other.blood",
            "namespace unrelated\nfn helper() {}\nfn Api.clone() {}\nfn Kv.close_quiet() {}\nfn Awk.join() {}",
        ),
        ("other.c", "void foreign(void) {}\nvoid self(void) {}"),
    ]);
    p.index();
    let caller = p.cg.get_nodes_by_name("run").into_iter().next().unwrap();
    let mut targets =
        p.cg.get_outgoing_edges(&caller.id)
            .into_iter()
            .filter(|e| e.kind == EdgeKind::Calls)
            .map(|e| p.cg.get_node(&e.target).unwrap().qualified_name)
            .collect::<Vec<_>>();
    targets.sort();
    assert_eq!(
        targets,
        [
            "app::Box::read",
            "app::helper",
            "app::run",
            "std.path::join",
            "std.r#test::TempDir::close_quiet"
        ]
    );
}

#[test]
fn blood_preserves_contains_for_trait_impl_and_same_named_inherent_method() {
    let mut p = Project::new(&[(
        "types.blood",
        "namespace app\nstruct Box {}\nimpl Show for Box { fn show(b: Box) {} }\nfn Box.show(b: Box) {}",
    )]);
    p.index();
    let methods = p.cg.get_nodes_by_name("show");
    assert_eq!(methods.len(), 2);
    for m in methods {
        assert!(
            p.cg.get_incoming_edges(&m.id)
                .iter()
                .any(|e| e.kind == EdgeKind::Contains)
        );
    }
}

#[test]
fn blood_does_not_guess_ambiguous_private_or_callback_targets() {
    let mut p = Project::new(&[
        (
            "run.blood",
            "namespace demo\nfn run(f: fn() -> str) { f()\n ambiguous()\n other.hidden() }",
        ),
        ("a.blood", "namespace demo\nfn f() {}\nfn ambiguous() {}"),
        ("b.blood", "namespace demo\nfn ambiguous() {}"),
        ("other.blood", "namespace other\npriv fn hidden() {}"),
    ]);
    p.index();
    assert_eq!(p.cg.get_nodes_by_name("run").len(), 1);
    assert!(p.calls("run").is_empty());
}

#[test]
fn blood_generic_types_and_strings_are_not_jsx() {
    let mut p = Project::new(&[
        (
            "pack.blood",
            r#"fn pick() -> Option<Destination> { .None }
fn markup() -> str { "<Destination />" }"#,
        ),
        (
            "widget.tsx",
            "export function Destination() { return <span/>; }",
        ),
    ]);
    p.index();
    assert!(p.calls("pick").is_empty());
    assert!(p.calls("markup").is_empty());
}

#[test]
fn blood_value_reads_and_callbacks_respect_scope_and_paths() {
    let mut p = Project::new(&[
        (
            "app.blood",
            r##"namespace app
const K: u64 = 2
const LONG_LIMIT: u64 = 8
const COMBINED: u64 = K + util.LIMIT
fn callback() {}
fn direct<T>() {}
fn run(input: util.Box) {
    let f = callback
    register(util.Box.handle, util.Box.save, util.worker)
    direct<u64>()
    let a = K + LONG_LIMIT + util.LIMIT
    let x = "callback LONG_LIMIT util.worker"
    // util.Box.handle ignored
}
fn hidden(callback: str, input: util.Box) {
    let LONG_LIMIT = 3
    let value = callback
    consume(LONG_LIMIT)
    direct<str>()
    let text = "util.worker"
    other.handle()
    consume(input.save)
}
fn nested() {
    if true { let LONG_LIMIT = 1
        consume(LONG_LIMIT) }
    consume(LONG_LIMIT)
}
fn receiver() { K.to_u64() }
fn remote() { util.LIMIT.to_u64() }
fn util() {}
fn condition() { if true && 1 < util.LIMIT { return } }
fn indexed() { consume(util.TABLE[0]) }
fn default_arg(n: u64 = K) requires (n < LONG_LIMIT) {}
fn read_field() { take(util.CONFIG.field) }
"##,
        ),
        (
            "lib.blood",
            r##"namespace util
pub const LIMIT: u64 = 5
pub const TABLE: [u64] = [1]
pub const CONFIG: Foo = Foo { field: 1 }
pub struct Box { save: u64 }
pub fn Box.handle() {}
pub fn Box.save(b: Box) {}
pub fn worker() {}
"##,
        ),
        (
            "other.blood",
            r##"namespace other
pub const LIMIT: u64 = 9
pub fn worker() {}
pub fn Wrong.handle() {}"##,
        ),
    ]);
    p.index();
    let mut refs = vec![];
    for n in p.cg.get_nodes_in_file("app.blood") {
        for e in p.cg.get_outgoing_edges(&n.id) {
            if e.kind != EdgeKind::References {
                continue;
            }
            let target = p.cg.get_node(&e.target).unwrap();
            let tag = if target.kind == NodeKind::Constant {
                "valueRef"
            } else {
                "fnRef"
            };
            assert_eq!(
                e.metadata.as_ref().and_then(|m| m.get(tag)),
                Some(&json!(true))
            );
            refs.push(format!(
                "{}>{}@{}:{}",
                n.name,
                target.qualified_name,
                e.line.unwrap(),
                e.column.unwrap()
            ));
        }
    }
    refs.sort();
    assert_eq!(
        refs,
        [
            "COMBINED>app::K@4:22",
            "COMBINED>util::LIMIT@4:26",
            "condition>util::LIMIT@32:32",
            "default_arg>app::K@34:24",
            "default_arg>app::LONG_LIMIT@34:41",
            "indexed>util::TABLE@33:23",
            "nested>app::LONG_LIMIT@27:12",
            "read_field>util::CONFIG@35:23",
            "receiver>app::K@29:16",
            "remote>util::LIMIT@30:14",
            "run>app::K@11:12",
            "run>app::LONG_LIMIT@11:16",
            "run>app::callback@8:12",
            "run>util::Box::handle@9:13",
            "run>util::Box::save@9:30",
            "run>util::LIMIT@11:29",
            "run>util::worker@9:45"
        ]
    );
}

#[test]
fn blood_pattern_bindings_mask_only_the_body_not_the_initializer() {
    let mut p = Project::new(&[(
        "scope.blood",
        r#"namespace demo
const K: u64 = 7
fn callback() {}
fn local(x: Option<u64>) {
    if x is .Some(K) { take(K) }
    for K in [1, 2] { take(K) }
    let values = [K for K in [1, 2]]
    run { callback => save(callback) }
    match x { .Some(K) => take(K), _ => none() }
    let f = |callback: u64| callback
}
fn read() {
    let K = K + 1
    take(K)
}
fn site() {}
fn b() {}
fn extra(x: Root) {
    assert x is blood.cfg.Root.Local { site } && blood.Ordinal.index(site) == 1
    let items = [site for arg in args if arg is blood.cfg.Arg.Site { site }]
    while true {
        let b = work.pop() ?? break
        if b >= 3 { continue }
    }
}
fn matched(x: Root) {
    match x { Root.Local { site } => take(site) }
    if x is Root.Local { site } && valid(site) { take(site) }
    let assert Root.Local { site } = x
    take(site)
}
"#,
    )]);
    p.index();
    let mut sites = Vec::new();
    for n in p.cg.get_nodes_in_file("scope.blood") {
        for e in p.cg.get_outgoing_edges(&n.id) {
            if e.kind == EdgeKind::References {
                sites.push(format!(
                    "{}>{}@{}",
                    n.name,
                    p.cg.get_node(&e.target).unwrap().name,
                    e.line.unwrap()
                ));
            }
        }
    }
    assert_eq!(sites, ["read>K@13"]);
}

#[test]
fn blood_sync_drops_stale_value_refs_and_keeps_interpolation_positions() {
    let mut p = Project::new(&[
        (
            "lib.blood",
            "namespace shared\npub const CODE: u64 = 1\npub fn handler() {}",
        ),
        (
            "app.blood",
            r#"namespace shared
fn render() {
    "你好 $CODE"
    register(handler)
}"#,
        ),
    ]);
    p.index();
    let id = p.cg.get_nodes_by_name("render")[0].id.clone();
    let mut sites =
        p.cg.get_outgoing_edges(&id)
            .into_iter()
            .filter(|e| e.kind == EdgeKind::References)
            .map(|e| {
                (
                    p.cg.get_node(&e.target).unwrap().name,
                    e.line.unwrap(),
                    e.column.unwrap(),
                )
            })
            .collect::<Vec<_>>();
    sites.sort();
    assert_eq!(
        sites,
        [("CODE".to_string(), 3, 13), ("handler".to_string(), 4, 13)]
    );
    p.write("app.blood", "namespace shared\nfn render() { handler() }");
    p.sync();
    assert!(
        !p.cg
            .get_outgoing_edges(&id)
            .iter()
            .any(|e| e.kind == EdgeKind::References)
    );
    assert_eq!(p.calls("render"), ["lib.blood#handler"]);
}

#[test]
fn blood_typed_locals_callbacks_and_prelude_method_values() {
    let mut p = Project::new(&[
        (
            "app.blood",
            r#"namespace demo
fn callback() {}
fn Local.run(x: Local) {}
fn Local.group(mut x: Local, body: (mut Local) -> ()) {}
fn Local.other(mut x: Local, body: |mut Other| -> ()) {}
fn Local.kept(x: Local) {}
fn Local.hidden(x: Local) {}
fn main(mut x: Local) {
    x.group() { x => x.kept() }
    x.other() { mut x => x.hidden() }
    let callback = make()
    callback()
    let list: Vec<u8> = Vec.new<u8>()
    list.push(1)
    if true {
        let list: Local = make()
        list.run()
    }
    list.push(2)
    let f = Vec.new
}"#,
        ),
        (
            "vec.blood",
            r#"namespace std
pub fn std.Vec.new<T>() -> Vec<T> {}
pub fn std.Vec.push<T>(mut v: Vec<T>, item: T) {}"#,
        ),
    ]);
    p.index();
    let caller = p.cg.get_nodes_by_name("main").into_iter().next().unwrap();
    let mut targets =
        p.cg.get_outgoing_edges(&caller.id)
            .into_iter()
            .filter(|e| matches!(e.kind, EdgeKind::Calls | EdgeKind::References))
            .map(|e| {
                format!(
                    "{:?} {}",
                    e.kind,
                    p.cg.get_node(&e.target).unwrap().qualified_name
                )
            })
            .collect::<Vec<_>>();
    targets.sort();
    targets.dedup();
    assert_eq!(
        targets,
        [
            "Calls demo::Local::group",
            "Calls demo::Local::kept",
            "Calls demo::Local::other",
            "Calls demo::Local::run",
            "Calls std::std.Vec::new",
            "Calls std::std.Vec::push",
            "References std::std.Vec::new"
        ]
    );
}

#[test]
fn blood_generic_block_calls_quoted_code_and_constant_reads() {
    let mut p = Project::new(&[
        (
            "app.blood",
            r#"namespace demo
fn emit() {}
fn Pair.from_parts() {}
fn seed() -> u64 { 1 }
const K: u64 = seed()
const OTHER: u64 = 0
const demo.CONFIG: u64 = 1
fn fail_msg() {}
fn run(code: u32, bytes: [u8]) {
    bytes.eq(bytes)
    bytes.len()
    fail_msg()
    std.test.assert_msg(true, "ok")
    std.test.fail_msg("no tag")
    let out = ""
    out.push("x")
    "a.b".concat("c")
    code.to_u64()
    let Pair { n } = pair
    Pair.from_parts()
    let a = [v for v in xs]
    let z = sub.LIMIT
    let q = quote { emit(OTHER) }
    std.rt.wrap<u64> { n => n }
    std.test.help()
    let x = CONFIG.field.n
    match x {
        .Err(std.os.Errno { code }) if code == std.os.EINTR => (),
        _ => ()
    }
}"#,
        ),
        (
            "lib.blood",
            r#"namespace demo.sub
pub const LIMIT: u64 = 9
namespace std
pub service std.r#test.Asserts {}
pub fn std.r#test.assert_msg() {}
pub fn std.r#test.assert_msg_tag() {}
pub fn std.r#test.fail_msg() {}
pub fn std.text.push() {}
pub fn std.text.concat() {}
pub fn std.slice.eq() {}
pub fn std.bytes.eq() {}
pub fn std.slice.len() {}
pub fn std.u32.to_u64() {}
pub fn std.Vec.new<T>() {}
pub fn std.Vec.push<T>() {}
namespace std.sync
pub fn std.rt.wrap<T>() {}
pub const std.os.EINTR: i32 = 1
namespace std.r#test
pub fn help() {}"#,
        ),
    ]);
    p.index();
    let mut edges = vec![];
    for name in ["K", "run"] {
        let caller = p.cg.get_nodes_by_name(name).into_iter().next().unwrap();
        for e in p.cg.get_outgoing_edges(&caller.id) {
            if matches!(e.kind, EdgeKind::Calls | EdgeKind::References) {
                let target = p.cg.get_node(&e.target).unwrap();
                if target.name == "eq" {
                    assert_eq!(target.qualified_name, "std::std.bytes::eq");
                }
                edges.push(format!("{name} {:?} {}", e.kind, target.name));
            }
        }
    }
    edges.sort();
    assert_eq!(
        edges,
        [
            "K Calls seed",
            "run Calls assert_msg_tag",
            "run Calls concat",
            "run Calls eq",
            "run Calls fail_msg",
            "run Calls fail_msg",
            "run Calls from_parts",
            "run Calls help",
            "run Calls len",
            "run Calls new",
            "run Calls push",
            "run Calls push",
            "run Calls to_u64",
            "run Calls wrap",
            "run References CONFIG",
            "run References EINTR",
            "run References LIMIT"
        ]
    );
}

#[test]
fn blood_resolves_declared_fields_function_results_and_mutable_callback_receivers() {
    let mut p = Project::new(&[
        (
            "app.blood",
            r#"namespace demo
fn local(mut x: lib.Panel, body: |mut lib.Panel| -> ()) {}
fn emit() {}
fn run(mut p: lib.Panel) {
    p.group({ mut p => p.draw() })
    local(mut p) { p => p.focus() }
    lib.walk(mut p, |mut p| { p.show() })
    lib.other(mut p, |mut p| { p.hidden() })
    p.inner.values.len()
    p.title.contains("x")
    let created = lib.create()
    created.paint()
    created.value().hidden()
    p.value().measure()
    let parsed = p.value()
    parsed.verify()
    lib.create().refresh()
    let n = 3u32
    n.to_u64()
    let list = [x for x in items]
    list.clear()
}
fn compare(xs: Vec<u8>, nested: [Option<u64>]) { nested.len()
    xs.view_of().eq(b"x") }
fn tagged(n: u32) { let s = html.strict"item $n!" }
fn format(n: u32) { let s = "item $n!" }
fn prefix(n: u32) { let s = "item $n" }
fn build() {
    let q = quote { emit([1, 2]) }
}
fn shadow(create: fn() -> lib.Other) {
    let t = create()
    t.paint()
}
fn create() -> lib.Panel {}
"#,
        ),
        (
            "lib.blood",
            r#"namespace lib
pub struct Panel { inner: Inner, title: str }
pub struct Inner { values: Vec<u64> }
pub struct Other {}
pub fn create() -> Panel {}
pub fn walk(mut v: Panel, body: |mut Panel| -> ()) {}
pub fn other(mut v: Panel, body: |mut Other| -> ()) {}
pub fn Panel.group(mut v: Panel, body: |mut Panel| -> ()) {}
pub fn Panel.value() -> Other {}
pub fn Other.measure() {}
pub fn Other.verify() {}
pub fn Panel.draw() {}
pub fn Panel.focus() {}
pub fn Panel.show() {}
pub fn Panel.hidden() {}
pub fn Panel.paint() {}
pub fn Panel.refresh() {}
pub fn Other.paint() {}
pub fn Other.refresh() {}
namespace std
pub fn std.Vec.len() {}
pub fn std.Vec.view_of<T>(v: Vec<T>) -> [T] {}
pub fn std.slice.len() {}
pub fn std.slice.eq() {}
pub fn std.bytes.eq() {}
pub fn std.Vec.new() {}
pub fn std.Vec.clear() {}
pub fn std.Vec.push() {}
pub fn std.text.push() {}
pub fn std.text.contains() {}
pub fn std.u32.to_u64() {}
"#,
        ),
    ]);
    p.index();
    let mut edges = vec![];
    for name in [
        "build", "compare", "tagged", "format", "prefix", "run", "shadow",
    ] {
        let caller = p.cg.get_nodes_by_name(name).into_iter().next().unwrap();
        for e in p.cg.get_outgoing_edges(&caller.id) {
            if e.kind == EdgeKind::Calls {
                edges.push(format!(
                    "{name}>{}",
                    p.cg.get_node(&e.target).unwrap().qualified_name
                ));
            }
        }
    }
    edges.sort();
    assert_eq!(
        edges,
        [
            "build>std::std.Vec::push",
            "compare>std::std.Vec::view_of",
            "compare>std::std.bytes::eq",
            "compare>std::std.slice::len",
            "format>std::std.text::push",
            "run>demo::local",
            "run>lib::Other::measure",
            "run>lib::Other::verify",
            "run>lib::Panel::draw",
            "run>lib::Panel::focus",
            "run>lib::Panel::group",
            "run>lib::Panel::paint",
            "run>lib::Panel::refresh",
            "run>lib::Panel::show",
            "run>lib::Panel::value",
            "run>lib::create",
            "run>lib::other",
            "run>lib::walk",
            "run>std::std.Vec::clear",
            "run>std::std.Vec::len",
            "run>std::std.Vec::new",
            "run>std::std.Vec::push",
            "run>std::std.text::contains",
            "run>std::std.u32::to_u64",
        ]
    );
}
