# Changelog

## [Unreleased]


## [2.9.13] - 2026-12-28

### Fixes

- macOS releases now build both Apple Silicon and Intel packages on one Mac and retry automatically if GitHub cannot allocate a runner.

## [2.9.12] - 2026-12-28

### Fixes

- On Windows, the shared MCP daemon now starts even when its previous port is reserved or already in use.

## [2.9.11] - 2026-12-28

### Fixes

- Sync and watch now reconnect JavaScript and TypeScript callers when path aliases or workspace package names change.
- TypeScript aliases now resolve imports written with emitted JavaScript extensions, and overlapping wildcard patterns no longer interrupt indexing.
- The asynchronous Rust extraction API now saves files and symbols together and detects changes since the last index, including committed Git renames.
- A failed file read or incomplete directory scan now leaves the previous project index intact.
- Upgrading an older database restores missing search entries, and indexing can recover from an out-of-sync full-text index.
- Indexing now reports failed graph writes, and the next sync retries unfinished work even when no files have changed.
- Removing an event listener now clears obsolete calls between unchanged files, and inline events point to the correct function and line.
- Updating a symbol through the Rust SDK preserves its links and search entries, and failed batch writes or file deletions roll back together.
- Large reference lists and empty edge filters now return consistent results in the Rust SDK.
- JavaScript and TypeScript call queries follow explicit imports, aliases and default exports without mixing in unrelated same-named functions or examples in comments and strings.
- Incremental sync now follows changes through re-export chains and reconnects relative imports when a missing module appears.
- TypeScript imports written with an emitted JavaScript extension now resolve to the source file.
- Selecting files through the Rust SDK now leaves unrelated files untouched.
- Context queries respect depth, node and relationship filters even when adding type information or trimming results.
- The Rust SDK now reports project names, detected frameworks and route summaries without counting duplicate handler links.
- Circular dependency checks can now finish on deep file chains without exhausting the thread stack.
- File context now includes the file’s own imports and cyclic containment no longer lists a symbol as its own ancestor.
- Each MCP client now keeps its own tool selection when sharing a daemon.
- MCP clients in the same project now share a background file watcher so slow registration no longer blocks tool requests.
- Closing MCP input now lets pending replies finish, and an interrupted request gets a retry message if the shared daemon disconnects.
- MCP sessions keep their selected workspace when switching to local processing after a daemon disconnect.
- Standalone installations now identify the running version consistently even in projects with an unrelated package.json.
- An unresponsive daemon now triggers local processing after one handshake deadline.
- Shared daemons now release disconnected clients and protect active requests from idle shutdown.
- Type hierarchies now include both ancestors and descendants without mixing in sibling classes.
- Call and impact queries use the shortest route to each symbol so a longer route no longer hides dependents inside the requested depth.
- Callers no longer include matches inferred from comments, string literals, or unrelated declarations.
- Rust call queries avoid unrelated methods when the arguments conflict or only the filename matches the receiver.
- Search respects path and name filters before pagination and avoids repeating exact matches on later pages.
- CLI text and JSON queries now honor file and symbol filters consistently, including when one filename ends with another filename.
- `rustcodegraph affected` respects custom test globs and follows imports and constructor calls when selecting affected tests.
- Single-line declarations no longer include the source of the next function.
- MCP clients now see the supported search and graph options and receive responses to requests sent while the workspace is being resolved.
- MCP tool selection now applies consistently to status requests and the legacy search alias.
- Project commands now honor `-p` and `--path` so you can run them from another project without changing its index.
- `rustcodegraph init` now leaves a locked or unreadable database intact and reports the problem.
- Rust applications can initialize an index from any working directory without a local copy of the RustCodeGraph source.
- Failed commits and interrupted transactions release the database so subsequent writes can proceed.
- If Git fails to list project files, indexing and syncing stop with an error and preserve the existing index.
- Rebuilding unchanged code no longer produces duplicate relationships just because the order of their details varied.
- Editing a function body or moving its declaration within a file now preserves calls and imports from unchanged files when the declaration can be matched unambiguously.
- Restoring a temporarily deleted file reconnects its matching declarations to unchanged callers, even after restarting RustCodeGraph.
- Adding optional parameters to a uniquely named TypeScript function no longer drops its existing callers during sync.
- Repeated calls from the same function are processed even when they span multiple indexing batches.
- Sync detects equal-length edits saved within the same millisecond on filesystems with precise timestamps.
- Saving a file during parsing no longer causes later syncs to overlook the edit.
- Source files with invalid UTF-8 no longer prevent other changes from syncing.
- `rustcodegraph sync` reports failed index and reference queue writes, and a later sync can finish pending references even without another edit.
- MCP sessions retry failed startup syncs on the next code query.
- `rustcodegraph watch` picks up changes to Git ignore and submodule rules even when filesystem notifications are delayed.
- File watching reports startup failures, releases its resources when a project is dropped, and can restart after a backend failure.
- Syncing a few files in an outdated index keeps the rebuild reminder visible.

## [2.9.10] - 2026-12-15

### Breaking Changes

- Prebuilt binaries for Apple Silicon and Intel Macs now require macOS 26 or later.

## [2.0.9] - 2026-12-15

### Fixes

- Parent projects now skip third-party Git submodules during indexing and watch, and syncing removes their previously indexed files.

- Small edits in large Git projects sync faster in `rustcodegraph watch` by checking the reported files and doing less work to update cross-file references and framework links.

## [2.0.8] - 2026-12-12

### New Features

- Follow the current step, item counts, and elapsed time during `rustcodegraph init -i`, `index`, `sync`, and each `watch` sync through final database cleanup.

### Fixes

- WordPress and Drupal projects no longer fail to index with a foreign key error when processing PHP functions.
- Indexing repositories with deeply nested CFML templates no longer crashes with a stack overflow.
- Indexing no longer stalls for minutes while checking function references in minified JavaScript.

## [2.0.7] - 2026-12-07

### Fixes

- Make parallel C and C++ header discovery tests reliable on macOS by isolating their temporary projects.

## [2.0.6] - 2026-12-07

### Fixes

- `rustcodegraph upgrade` now follows symlinked launchers on macOS and reports the installed version from any working directory.

## [2.0.5] - 2026-12-07

### Fixes

- Indexing and syncing skip Git's optional index lock to avoid conflicts with concurrent Git commands.
- MCP tools start and respond faster in Git projects with large ignored build directories.

## [2.0.4] - 2026-12-03

### Fixes

- MCP tools now start and respond faster in Git projects with large ignored build directories.

## [2.0.3] - 2026-11-28

### Fixes

- Publish Cargo packages with the generated language parsers needed to build RustCodeGraph from crates.io.

## [2.0.2] - 2026-11-28

### Fixes

- Restore crates.io packaging so RustCodeGraph can be installed with Cargo.

## [2.0.1] - 2026-11-28

### New Features

- Resume release publishing from a previous GitHub Actions run without rebuilding platform artifacts or installer packages.

### Fixes

- Discover all eight RustCodeGraph MCP tools on connection, and get setup guidance when a tool call targets the unindexed workspace.

- Keep GitHub releases tied to their existing version tags so publishing can succeed after newer workflow changes reach the default branch.

## [2.0.0] - 2026-11-06

### Fixes

- Keep Windows workspace paths valid in VS Code MCP configuration so installation, reinstallation, and removal work correctly.

- Restore clean Clippy checks for source builds, including installer code and regression tests.

- Fix building from source on Windows with MSVC when compiling the COBOL parser.

- Preserve main flow source evidence before related code and caller summaries in `rustcodegraph_explore`, while respecting file and response limits.

- Keep key calls and wiring statements visible when `rustcodegraph_explore` shows excerpts from long methods, with original line numbers and explicit notices for omitted evidence.

- Follow Java calls through fields such as `this.service` into their declared service methods and implementation chains.

- Keep CFML calls and template dependencies consistent with a full rebuild after files are changed, removed, or restored.

### New Features

- Follow literal Tauri command calls and events across Rust and frontend code into statically registered handlers and their helper calls within the same app.

- Follow literal Socket.IO events in both directions into statically registered listeners and their helper calls within the same package.

- Follow literal Bull and BullMQ queue jobs into unambiguous registered handlers and their static helper calls within the same package.

- Follow literal HTTP client requests into unambiguous Express routes and their static handler calls within the same package.

- Follow inline Laravel event publication into statically registered PHP listeners and their helper calls.

- Follow inline Spring event publication into statically registered Java listener methods and their helper calls.

- Follow inline MediatR request and notification dispatch into statically registered C# handlers and their helper calls.

- Follow literal Sidekiq worker dispatch into registered Ruby job bodies and their static helper calls.

- Follow statically bound Celery task dispatch through `delay` and `apply_async` into registered Python task bodies.

- Follow registered Pinia Options store actions and literal Vuex dispatch and commit chains into their declared handlers.

- Follow registered Redux Toolkit thunk chains and RTK Query React hooks into their statically declared endpoint callbacks.

- Search Metal shader declarations and follow static function calls and local header dependencies that stay connected as files change.

- Explore CUDA declarations, static kernel calls, and local header dependencies that stay connected as files change.

- Explore ArkTS declarations, local imports, and ArkUI component rendering links that stay connected as files change.

- Source checkouts now reference pinned upstream grammar repositories instead of storing generated parser sources, keeping language dependency updates easier to review.

- Explore CFML tag and script declarations with static component calls and template dependencies that stay connected as files change.

- Explore COBOL programs, sections, paragraphs, static calls, and copybook references that stay consistent as files change.

- Explore VB.NET declarations, indexed namespace imports, and unambiguous static calls that stay connected as files change.

- Explore Erlang modules, arity-aware functions, static references, and heuristic behaviour callback links that stay consistent as files change.

- Explore Solidity declarations, indexed imports, and unambiguous static calls that stay connected as files change.

- Explore Terraform and OpenTofu declarations and static dependencies across local modules with documented coverage limits.

- Follow Terraform and OpenTofu provider aliases through parent scopes and Cloud Posse remote-state references to unambiguous component outputs.

- Follow local Terraform and OpenTofu module inputs and outputs across files without mixing same-named declarations from unrelated modules.

- Capture Terraform and OpenTofu dependencies on module outputs, provider aliases, and remote state for reference resolution.

- Search Terraform and OpenTofu resources, data sources, modules, variables, outputs, and local values as indexed code symbols.

- Explore Nix code with searchable declarations, static calls, and project-relative module imports that stay connected as files change.

- Index large repositories faster by avoiding repeated full-project searches when resolving symbol and member calls.

- Pi reinstall preserves custom launch settings and user switches, while uninstall preserves other servers and configuration comments.

- Install RustCodeGraph for Pi locally or globally with tools exposed directly to the model.

- Qoder CLI reinstall preserves custom launch settings and user switches, while uninstall preserves other servers, comments, and line endings.

- Install RustCodeGraph for Qoder CLI globally or in trusted projects while preserving existing settings.

- Kimi Code reinstall preserves custom launch settings and user switches, while uninstall preserves other servers, comments, and line endings.

- Connect Kimi Code to RustCodeGraph with local or global installation and support for `KIMI_CODE_HOME`.

- Grok Build uninstall now removes RustCodeGraph settings and environment overrides while preserving other servers, comments, and line endings.

- Grok Build users can install RustCodeGraph locally or globally while preserving existing MCP settings.

- DeepSeek Harness uninstall now removes RustCodeGraph from profile patches while preserving comments, custom settings on reinstall, and other servers.

- DeepSeek Harness users can install RustCodeGraph globally while preserving existing Cordis patches.

- Qwen Code users can install RustCodeGraph in project or global settings while preserving existing configuration.

- Windsurf users can now install RustCodeGraph globally while preserving existing MCP settings.

- Factory Droid now supports local and global MCP installation while preserving existing settings.

- IBM Bob now supports local and global MCP installation while preserving existing settings.

- Install RustCodeGraph globally for the GitHub Copilot plugin in JetBrains IDEs while preserving existing MCP configuration.

### Fixes

- Keep Terraform and OpenTofu references consistent with a fresh index after declarations change or files are added or deleted.

- Qwen Code uninstall removes its automatic permission rule while preserving user settings and other MCP servers.

- Windsurf reinstall and uninstall preserve custom launch settings, comments, and other MCP servers.

- Factory Droid reinstall and uninstall preserve custom launch settings, comments, and other MCP servers.

- JetBrains Copilot reinstall preserves custom launch settings, and uninstall keeps comments and other MCP servers.

- Copilot CLI reinstall and uninstall preserve user settings, comments, and other MCP servers.

### New Features

- Install RustCodeGraph for GitHub Copilot CLI using global MCP configuration, including custom COPILOT_HOME directories.

- Install RustCodeGraph for VS Code Copilot Chat with workspace or user MCP configuration while preserving comments and other servers.

- Indexing now limits parallel parsing by available memory while preserving file order in the resulting graph.

### Fixes

- Uninstalling VS Code Copilot MCP configuration now removes empty server containers while preserving comments, other servers, and user settings.

- Installer tests now isolate agent configuration overrides so existing user settings remain untouched.

- MCP configuration editing now preserves JSONC comments and existing user settings, and rejects damaged files without overwriting them.

- Large JavaScript and TypeScript files now retain complete class methods and render flows without spurious members from function bodies.
- Exploration now prioritizes complete connected flows and preserves their source ahead of long caller lists.

- File symbol maps now group repeated names and avoid repeating the file path while retaining every indexed line location.

- MCP exploration and symbol lookup now return the full indexed source and retain retrieval state throughout each connection.

- CLI indexing now uses the full language parser and reference resolution pipeline so code exploration retains symbols missed by the lightweight index.

- JavaScript and TypeScript calls now respect local shadowing while reusing binding analysis during indexing.

- Incremental sync now defers automatic WAL checkpoints during database writes to avoid repeatedly flushing the same data.

### Security

- MCP sessions now keep sensitive default project folders inactive instead of exposing their indexed contents.

## [1.2.11] - 2026-11-01

### New Features

- `rustcodegraph sync` now shows live scanning, parsing, resolution, and database progress so long incremental refreshes no longer appear stuck.

## [1.2.10] - 2026-09-02

### Fixes

- Fixed indexing and sync panics across TypeScript/React, Java, C#, Rust, Dart, Ruby, PHP/Drupal, and C/C++ sources when lookahead windows, summaries, or line calculations ended inside Chinese, emoji, or other multibyte UTF-8 characters.

## [1.2.9] - 2026-08-14

### Fixes

- Published a maintenance release with the latest packaging and release workflow updates.

## [1.2.8] - 2026-08-14

### Fixes

- Published a maintenance release with the latest packaging and release workflow updates.

## [1.2.6] - 2026-07-19

### Fixes

- `rustcodegraph upgrade` now installs the published native release when run from a source checkout instead of telling users to pull and rebuild the repository, and its version status consistently uses the RustCodeGraph name.

## [1.2.5] - 2026-07-17

### Fixes

- Fixed `rustcodegraph watch` on macOS and Windows creating a watcher thread for every directory after folder changes, so large projects keep a constant watcher footprint while copied folders still sync automatically.

## [1.2.4] - 2026-07-09

### Fixes

- Fixed the standalone macOS, Linux, and Windows installers so they can install current cargo-dist release archives without reporting a missing binary.

## [1.2.3] - 2026-07-09

### Fixes

- Published a maintenance release with the latest packaging and release workflow updates.

## [1.2.2] - 2026-07-09

### Fixes

- Published a maintenance release with the latest packaging and release workflow updates.

## [1.2.1] - 2026-07-08

### Fixes

- Published a maintenance release with the latest packaging and release workflow updates.

## [1.2.0] - 2026-07-01

### Fixes

- Fixed a tree-sitter AST conversion bug that could make `rustcodegraph watch` consume gigabytes of memory when syncing Rust files with chained calls or many nested syntax nodes.
- Fixed a watch starvation case where a large copy could leave thousands of pending file events stuck behind a stale high-memory reading, so no-op batches now clear normally and follow-up edits sync instead of waiting forever.
- `rustcodegraph sync` and terminal `rustcodegraph watch` now share the same incremental sync path, so manual and automatic refreshes stay consistent without rebuilding the whole project for every edit.
- Reduced memory and disk use when watching large projects: a single-file change no longer re-reads every source file in the project, so `rustcodegraph watch` stays lightweight on big repos.
- `rustcodegraph watch` no longer piles up back-to-back heavy syncs under bursts of rapid file changes, so a new batch waits for the previous one to finish and release its working memory before continuing. Tune with `RUSTCODEGRAPH_WATCH_MIN_SYNC_INTERVAL_MS`.
- `rustcodegraph watch` now keeps the graph up to date while a large folder is being copied in: previously the unbroken stream of file events could keep postponing the sync indefinitely, so changes were detected but never indexed. A maximum wait now guarantees the index catches up at a steady cadence even while files are still streaming in, tunable via `RUSTCODEGRAPH_WATCH_MAX_DEBOUNCE_MS`.
- `rustcodegraph watch` and MCP status messages now explain when files are waiting for the next batch sync, so longer watch windows no longer look like a stuck watcher or push agents back into file-reading fallbacks.
- `rustcodegraph watch` now reports the same added, modified, and removed file counts as `rustcodegraph sync`, and directory removals now trigger an automatic refresh even when the OS reports only the deleted directory path.

## [1.1.5] - 2026-06-27

### Fixes

- Published a maintenance release with the latest packaging and release workflow updates.

## [1.1.4] - 2026-06-27

### Fixes

- Published a maintenance release with the latest packaging and release workflow updates.

## [1.1.3] - 2026-06-27

### Fixes

- Published a maintenance release with the latest packaging and release workflow updates.

## [1.1.2] - 2026-06-27

### Fixes

- Published a maintenance release with the latest packaging and release workflow updates.

## [1.1.1] - 2026-06-27

### Fixes

- Published a maintenance release with the latest packaging and release workflow updates.

## [1.1.0] - 2026-06-27

### Fixes

- Published a maintenance release with the latest packaging and release workflow updates.
[1.2.0]: https://github.com/hunzhiwange/rustcodegraph/releases/tag/v1.2.0
[1.2.4]: https://github.com/hunzhiwange/rustcodegraph/releases/tag/v1.2.4
[1.2.5]: https://github.com/hunzhiwange/rustcodegraph/releases/tag/v1.2.5
[1.2.6]: https://github.com/hunzhiwange/rustcodegraph/releases/tag/v1.2.6
[1.2.10]: https://github.com/hunzhiwange/rustcodegraph/releases/tag/v1.2.10
[1.2.11]: https://github.com/hunzhiwange/rustcodegraph/releases/tag/v1.2.11
[2.0.0]: https://github.com/hunzhiwange/rustcodegraph/releases/tag/v2.0.0
[2.0.1]: https://github.com/hunzhiwange/rustcodegraph/releases/tag/v2.0.1
[2.0.2]: https://github.com/hunzhiwange/rustcodegraph/releases/tag/v2.0.2
[2.0.3]: https://github.com/hunzhiwange/rustcodegraph/releases/tag/v2.0.3
[2.0.4]: https://github.com/hunzhiwange/rustcodegraph/releases/tag/v2.0.4
[2.0.5]: https://github.com/hunzhiwange/rustcodegraph/releases/tag/v2.0.5
[2.0.6]: https://github.com/hunzhiwange/rustcodegraph/releases/tag/v2.0.6
[2.0.7]: https://github.com/hunzhiwange/rustcodegraph/releases/tag/v2.0.7
[2.0.8]: https://github.com/hunzhiwange/rustcodegraph/releases/tag/v2.0.8
[2.0.9]: https://github.com/hunzhiwange/rustcodegraph/releases/tag/v2.0.9
[2.9.10]: https://github.com/hunzhiwange/rustcodegraph/releases/tag/v2.9.10
[2.9.11]: https://github.com/hunzhiwange/rustcodegraph/releases/tag/v2.9.11
[2.9.12]: https://github.com/hunzhiwange/rustcodegraph/releases/tag/v2.9.12
[2.9.13]: https://github.com/hunzhiwange/rustcodegraph/releases/tag/v2.9.13
