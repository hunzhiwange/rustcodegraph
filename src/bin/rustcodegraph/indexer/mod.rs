//! CLI indexing shares the library extraction and resolution pipeline.

use rustcodegraph::{CodeGraph, IndexOptions, IndexProgress, SyncResult};
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustcodegraph::ui::glyphs::{Glyphs, get_glyphs};

#[derive(Debug, Clone)]
pub(crate) struct IndexSummary {
    /// 成功写入 SQLite `files` 表的源码文件数量。
    pub(crate) files_indexed: usize,
    /// 已发现但无法按文本读取而跳过的文件数量。
    pub(crate) files_skipped: usize,
    pub(crate) nodes_created: usize,
    pub(crate) edges_created: usize,
    pub(crate) duration_ms: u128,
}

pub(crate) struct IndexProgressRenderer {
    enabled: bool,
    last_render: Instant,
    latest: IndexProgress,
    worker: Option<(SyncSender<IndexProgress>, JoinHandle<Display>)>,
}

impl IndexProgressRenderer {
    pub(crate) fn new(enabled: bool) -> Self {
        // Keep the terminal alive during single long SQL statements. Redirected
        // output only gets actual progress events, never periodic redraws.
        let worker = if enabled && io::stderr().is_terminal() {
            let (tx, rx) = mpsc::sync_channel(8);
            thread::Builder::new()
                .spawn(move || {
                    let mut display = Display::new();
                    let mut latest = IndexProgress::default();
                    loop {
                        match rx.recv_timeout(Duration::from_millis(150)) {
                            Ok(event) => latest = event,
                            Err(RecvTimeoutError::Timeout) => {}
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                        if !latest.phase.is_empty() {
                            display.draw(&latest);
                        }
                    }
                    display
                })
                .ok()
                .map(|handle| (tx, handle))
        } else {
            None
        };
        Self {
            enabled,
            last_render: Instant::now(),
            latest: IndexProgress::default(),
            worker,
        }
    }

    pub(crate) fn step(&mut self, phase: &str, step: &str) {
        self.on_progress(&IndexProgress {
            phase: phase.into(),
            step: Some(step.into()),
            ..Default::default()
        });
    }

    fn on_progress(&mut self, event: &IndexProgress) {
        if !self.enabled {
            return;
        }
        if self.latest.phase == event.phase
            && self.latest.step == event.step
            && self.latest.total == event.total
            && (event.total == 0 || event.current != event.total)
            && self.last_render.elapsed() < Duration::from_millis(80)
        {
            return;
        }
        self.last_render = Instant::now();
        self.latest.clone_from(event);
        if let Some((tx, _)) = &self.worker {
            let _ = tx.send(event.clone());
        } else {
            eprintln!("{}  {}", event.phase, detail(event, None));
        }
    }

    pub(crate) fn finish(&mut self) {
        if let Some(display) = self.stop_worker() {
            display.complete_phase();
        }
    }

    fn stop_worker(&mut self) -> Option<Display> {
        let (tx, handle) = self.worker.take()?;
        drop(tx);
        handle.join().ok()
    }
}

impl Drop for IndexProgressRenderer {
    fn drop(&mut self) {
        if self.stop_worker().is_some() {
            eprint!("\r\x1b[2K");
        }
    }
}

fn detail(event: &IndexProgress, glyphs: Option<&Glyphs>) -> String {
    let mut text = event.step.clone().unwrap_or_default();
    if event.total > 0 {
        let percent = event.current.saturating_mul(100) / event.total;
        if let Some(g) = glyphs {
            let filled = percent.min(100) * 8 / 100;
            text.push_str("  ");
            text.push_str(&g.bar_filled.repeat(filled));
            text.push_str(&g.bar_empty.repeat(8 - filled));
        }
        text.push_str(&format!(
            "  {}/{}  {}%",
            event.current, event.total, percent
        ));
    }
    if let Some(file) = &event.current_file {
        text.push_str("  ");
        text.push_str(file);
    }
    text.trim_start().to_owned()
}

struct Display {
    glyphs: Glyphs,
    phase: String,
    started: Instant,
    frame: usize,
}

impl Display {
    fn new() -> Self {
        Self {
            glyphs: get_glyphs(),
            phase: String::new(),
            started: Instant::now(),
            frame: 0,
        }
    }

    fn complete_phase(&self) {
        if !self.phase.is_empty() {
            eprintln!(
                "\r\x1b[2K{}  {} {}  {}s",
                self.glyphs.rail,
                self.glyphs.phase_done,
                self.phase,
                self.started.elapsed().as_secs()
            );
        }
    }

    fn status(&self, event: &IndexProgress) -> String {
        let g = &self.glyphs;
        let mut status = detail(event, Some(g));
        if event.total == 0 {
            // An indeterminate bar keeps moving during a single SQL operation.
            let pos = self.frame;
            status.push_str("  ");
            status.push_str(&g.bar_empty.repeat(pos));
            status.push_str(g.bar_filled);
            status.push_str(&g.bar_empty.repeat(g.spinner.len() - pos - 1));
        }
        status
    }

    fn draw(&mut self, event: &IndexProgress) {
        let g = &self.glyphs;
        if self.phase != event.phase {
            self.complete_phase();
            self.phase.clone_from(&event.phase);
            self.started = Instant::now();
        }
        self.frame = (self.frame + 1) % g.spinner.len();
        let status = self.status(event);
        eprint!(
            "\r\x1b[2K{}  {} {}  {}s  {}",
            g.rail,
            g.spinner[self.frame],
            self.phase,
            self.started.elapsed().as_secs(),
            status
        );
        let _ = io::stderr().flush();
    }
}

// All foreground CLI index operations share the same progress lifetime, including
// open/close and every subsequent watch batch. The library and MCP stay silent.
fn run_with_graph<T>(
    project_root: &Path,
    show_progress: bool,
    operation: impl FnOnce(&mut CodeGraph, &mut dyn FnMut(IndexProgress)) -> Result<T, String>,
) -> Result<T, String> {
    let mut progress = IndexProgressRenderer::new(show_progress);
    progress.step("Opening database", "Loading project");
    let mut graph = CodeGraph::open_sync(project_root).map_err(|err| err.message().to_owned())?;
    let result = operation(&mut graph, &mut |event| progress.on_progress(&event));
    if result.is_ok() {
        progress.step("Finalizing index", "Closing database");
    }
    graph.close();
    if result.is_ok() {
        progress.finish();
    }
    result
}

pub(crate) fn run_cli_sync(
    project_root: &Path,
    show_progress: bool,
    paths: Option<&[String]>,
) -> Result<SyncResult, String> {
    run_with_graph(project_root, show_progress, |graph, report| match paths {
        Some(paths) => graph.sync_watch_batch_with_progress(paths, report),
        None => Ok(graph.sync_with_progress(IndexOptions::default(), report)),
    })
}

pub(crate) fn build_sqlite_index(
    project_root: &Path,
    show_progress: bool,
) -> Result<IndexSummary, String> {
    let result = run_with_graph(project_root, show_progress, |graph, report| {
        let result = graph.index_all_with_progress(IndexOptions::default(), report);
        if !result.success {
            return Err(format!("Indexing failed: {:?}", result.errors));
        }
        Ok(result)
    })?;
    Ok(IndexSummary {
        files_indexed: result.files_indexed,
        files_skipped: result.files_skipped,
        nodes_created: result.nodes_created,
        edges_created: result.edges_created,
        duration_ms: result.duration_ms as u128,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_phases_get_live_feedback_without_renderer_registration() {
        let mut display = Display::new();
        let mut event = IndexProgress {
            phase: "Future phase".into(),
            step: Some("Future operation".into()),
            ..Default::default()
        };
        let initial = display.status(&event);
        assert!(initial.contains("Future operation"));
        assert!(!initial.contains('%'));
        display.frame += 1;
        assert_ne!(initial, display.status(&event));

        event.current = 3;
        event.total = 4;
        assert!(display.status(&event).contains("3/4  75%"));
        event.current = 4;
        assert!(display.status(&event).contains("4/4  100%"));
    }
}
