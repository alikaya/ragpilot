# Changelog

All notable changes to **ragpilot** are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/) and this project adheres to
[Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.12.1] — 2026-12-18

### Fixed
- **Callers that import the project by its own name were dropped.** Tests,
  examples and sibling packages of a monorepo write `import { z } from
  'zod/v4'`; 0.12.0 took that for a library and did not list the call even
  under `possible_callers` — 0.11.0, matching by name, still had. The
  `package.json` files of the project now say what such a name stands for
  (`exports`, conditions and patterns included, built files traced back to
  their source). Where they do not, the call is listed as possible. The
  manifests are read even when the index settings leave them out, and existing
  indexes pick them up when the MCP server starts, without re-indexing.
- The docs said the file watcher runs by default. It is off unless `[watcher]`
  sets `enabled = true`, and stays so: every open session would watch and
  re-index on its own.

### Changed
- `impact_analyze` lists files that only import a changed file under
  `importing_files`; `affected_files` now holds files with callers and nothing
  else.
- `benchmark/call_accuracy` resolves imports of a project's own packages. It
  left those calls out of the comparison, so the share of callers found in
  JavaScript, TypeScript and Vue projects was overstated for 0.12.0: measured
  again it is 81–92% rather than 87–100%, and 43% on zod, which is now part of
  the benchmark. With this release it is 85–100% (zod 94%).

## [0.12.0] — 2026-12-17

### Changed
- **Callers are resolved, not matched by name.** `nav_symbol_resolve`,
  `nav_call_graph`, `impact_analyze` and `review_semantic_diff` used to report
  every call of the same name, so each of five `get` methods listed the callers
  of all five. In Python, TypeScript, JavaScript, Vue and Rust a call is now
  followed through scopes, imports, re-exports, inheritance and known types to
  the definition it reaches. On open-source projects, checked against the
  TypeScript compiler, pyright and rust-analyzer, 8–44% of the reported caller
  files were right before; 94–100% are now (`benchmark/call_accuracy`).
- **`called_by` is what is certain; `possible_callers` is the rest.** A call
  whose receiver type is unknown is listed apart (30 at most, with a count of
  the others) instead of passing for a caller. Other languages still match by
  name: certain when the name is defined once in the project, possible
  otherwise. `impact_analyze` follows only certain callers and says how many
  it left out.
- **Symbols of one file no longer overwrite each other.** Two classes with a
  method of the same name each keep their own entry, with its `class`. Every
  call line is kept (`more_lines`), not just the first per caller.
- **The graph of an existing index is refreshed on its own**, when the MCP
  server starts or at the next index run: files are parsed again, nothing is
  embedded again.
- **The brain is scoped to the project a session runs in.** Rules, open threads
  and log entries now belong to a project (from the hook's `cwd`, or the MCP
  server's root; the nearest registered ancestor wins), and a session sees only
  its own project's records plus global ones. A rule noted in one project never
  reaches another project's sessions. Records outside any registered project are
  global. Project rules and threads live in `brain/projects/<id>/`.
- **Vault writes are serialised.** Every write takes an exclusive lock on
  `brain/.lock`, so concurrent sessions no longer overwrite each other's changes
  to the thread list — in a test with ten parallel writers, the previous version
  kept 5 of 10 in one round; the locked one kept 10 of 10 in every round.
- **Schema v2.** On first use the v1 open-thread list, which mixes every project
  and cannot be split reliably, is moved to `brain/unassigned/threads.md`, where
  no session sees it until it is sorted. Rules stay global until they are sorted
  into projects, so no session is left without them. Untagged log entries from
  before v2 are shown to no session.
- **Rules come first in the opening package.** They were capped at 30% of a
  4000-token package — about nine rules, with the rest cut silently. They may
  now take up to 60% of a 9000-token package, ahead of threads and decisions
  (which keep at least 20%); a rule is never cut away from its reason, and the
  package says how many rules it could not fit. A vault still on the old
  default budget is moved to the new one; a budget set by hand is kept.
- **Rules can belong to a git branch.** A rule noted on a feature branch goes to
  that branch (`brain/projects/<id>/branches/<branch>/rules.md`) and loads only
  while it is checked out — a correction about one branch's scope no longer
  spreads to the whole project. When the branch is merged or deleted, the next
  session lists its rules under "Branch rules awaiting a decision";
  `ragpilot brain branch-rules <branch> --promote|--drop` settles them, archiving
  the file either way. The fork point is recorded with the first rule, so a
  branch with no commits of its own is not mistaken for a merged one.
  `brain_note` takes `scope: branch|project|global` to override the default.
- **Always-rules.** `brain_note` takes `always: true` for rules that must hold
  whatever the topic — safety rules above all. Always-rules load ahead of every
  other rule, so when the budget cuts, it cuts topic rules. The tool description
  now also says what a rule is not: facts and designs are notes or decisions.
- **A task queue replaces the thread list.** Open work is numbered per project
  (`T-0042`) in `tasks.md`, waiting `[ ]`, taken `[~]` (with the session that took
  it) or closed `[x]`. `brain_flush` returns the ids it opened and closes by id;
  a new `brain_task` tool lists, adds, takes, closes and reopens. Matching is now
  exact: the old containment match treated "kilitli 1" as a duplicate of
  "kilitli 10" and silently dropped it. A scope still on `threads.md` is read
  from it and numbered in the order the threads were opened.
- **Finished tasks are proposed, not closed.** The session-end summariser is
  given the project's open tasks and may answer `DONE: T-0042 <evidence>`; only
  ids it was shown are accepted. Such a task becomes `[?]` with the evidence,
  and the next session in that project opens with a "Waiting on the user"
  section asking to confirm it — together with tasks open for 30+ days and the
  rules of merged or deleted branches. Nothing closes without the user.
- **Dashboard: per project.** A project picker (with each scope's open and
  waiting counts) shows that project's rules — marked always, project or
  global — its open tasks, and what is waiting on the user: confirm or reopen a
  proposed task, close a stale one, keep a merged branch's rules project-wide
  or drop them. The vault browser lists each project's files and the
  unassigned v1 threads. The old free-text "close thread" endpoint is gone.
- **Brain search is scoped too.** `brain_search`, `rag_search` with `scope:
  brain|both` and the dashboard search drop another project's files, other
  branches' rules, unassigned and archived items and v1 thread lists, and cut a
  daily-log hit down to the lines its own scope may see — a hit with none is
  dropped. They fetch more than asked so filtering still fills the page.
  Knowledge notes and skills stay visible to every session for now.

### Added
- Calls at module level and in anonymous callbacks (tests, above all) and
  `new Foo()` are part of the symbol graph; so are TypeScript's generator
  functions, private methods and arrow-function class fields.
- **Vue components.** Functions in `.vue` files are symbols, calls in the script
  and in the template are edges, and a component is a symbol whose callers are
  the templates that use it. Existing indexes pick this up on their own.
- `.jsx` files are parsed as JavaScript; they used to be indexed as plain text.
- Rust calls inside macro arguments (`assert_eq!(f(), 1)`, `tokio::select!`).
- `benchmark/call_accuracy`: measures reported callers against compilers.

### Fixed
- A very deeply nested source file could overflow the stack and end the process.
- Refreshing the graph reads only files the project scan finds, not whatever
  paths `state.json` names.
- `typeof import('…')` as a type argument hid the rest of a TypeScript file.
- **An unreachable Qdrant broke the MCP session.** `qdrant-client` reports its
  server-version check with `println!` — onto stdout, the JSON-RPC channel — so
  "Failed to obtain server version…" landed between messages and the client
  dropped the session. The check is skipped; stdout carries only JSON-RPC.
- **The session-opening package showed the oldest open threads and no recent
  decisions.** Threads are appended, so the list ran oldest first; once it
  outgrew the budget the cut kept August and dropped October. Threads also took
  everything left, so "Recent decisions" vanished from the package entirely.
  Threads now go newest first and get half of what remains when there are
  decisions to carry; both lists say how many items they left out. On a real
  vault with 381 open threads the package went from 43 August threads and no
  decisions to the 27 newest threads and 9 recent decisions, within budget.

## [0.11.0] — 2026-09-21

### Added
- **QML.** Functions, signals, properties, inline components and `id:` objects,
  plus calls and imports. QML reaches other files by type name rather than by
  import — `services/Audio.qml` is used as `Audio` — so each file is also a
  component symbol named after it, and `Audio { … }` instantiations and
  `Audio.volume` singleton references are recorded as uses. That is what makes
  "who uses Audio" and impact analysis work at file level. The grammar crate
  ships no tags query, so ragpilot supplies one.

### Fixed
- **`init` no longer indexes a fraction of a project without saying so.** When
  any well-known source dir existed (`src/`, `components/`, …), the index was
  restricted to those dirs regardless of where the code was. A Quickshell config
  with `components/`, `modules/` and `services/` got 56 of its 281 QML files.
  Known dirs now narrow the index only when they hold at least 90% of the code;
  otherwise the whole root is indexed. Existing project configs are not changed.

## [0.10.0] — 2026-09-14

### Added
- **Godot: GDScript and the Godot shading language.** Neither grammar crate
  exports a usable tags query, so ragpilot ships its own. GDScript yields
  functions, `class_name`, inner classes, signals, enums and constants, with
  calls including method calls; `preload`, `load` and `extends` become imports
  when they point at a `res://` path — `user://` is runtime data, not a
  dependency. Shaders yield functions and structs, calls, and `#include`.
  `init` offers `.gd`, `.gdshader` and `.gdshaderinc` as one "godot" choice.
  C# and C++ (GDExtension) were already supported.

### Fixed
- **Impact analysis for Lua found no dependents.** `require("core.util")` was
  recorded, but a change to `lua/core/util.lua` was looked up with the generic
  `%lua/core/util.lua%` pattern, which never matches a dotted module name. Lua
  files now map to every dotted suffix of their path (`lua.core.util`,
  `core.util`, `util`), with `init.lua` standing for its directory.

## [0.9.0] — 2026-09-14

### Fixed
- **The session-end flush actually runs now.** Claude Code does not wait for a
  SessionEnd hook: it cancels whatever is still running when the session goes
  away — a plain `sleep 2` is killed too, so this is not a timeout. Summarising
  takes a model call of about ten seconds, so the hook was cancelled every time
  ("Hook cancelled") and nothing was written at session end; the daily blocks
  were coming from PreCompact alone. The hook now resolves the transcript and
  hands the work to a background process in its own process group, returning in
  about 5 ms. An explicit `--transcript` still works inline.
- **The compiler no longer fires the brain hooks on itself.** It summarises by
  running `claude -p`, an agent session that inherited the project's hooks: the
  nested `session-end` wrote a second, reworded summary of the same session, and
  the nested `session-start` consumed the missed-flush marker meant for the next
  real session. The child is now marked with `RAGPILOT_BRAIN_HOOK` and both hooks
  return immediately when they see it.

### Added
- **Prebuilt Linux tarball.** `packaging/build.sh` compiles inside
  `ubuntu:22.04`, so the binary runs on glibc 2.35 and newer, and `--verify`
  installs it into a stock image and runs it. The bundled `install.sh` needs no
  root, checks architecture and glibc first, and warns about a missing CA bundle
  and a `PATH` without the install directory.
- **Lua.** Tree-sitter symbols and calls through the grammar's own tags query —
  `function M.f()`, `function obj:m()`, `local function`, functions assigned to
  locals or table fields — plus a `require` import query covering the call,
  string and long-string forms. `init` detects `.lua` files and offers them.

## [0.8.0] — 2026-09-03

### Fixed
- **Re-registering a project no longer wipes its MCP entry.** `write_json_mcp`
  merged at the top level — other servers and `$schema` survived — but replaced
  the ragpilot entry itself wholesale, destroying any key ragpilot does not
  write. A fleet-wide `projects sync` therefore deleted the `env` block carrying
  the enterprise reporting credentials, and reporting stopped for two days
  without one error message. Ragpilot now owns `type`, `command` and `args`;
  everything else in the entry is the user's and is preserved.

### Added
- **`ragpilot projects sync --tidy`** — removes an older copy of ragpilot's own
  doc sitting above the marked block. `upsert_doc` only upgrades a file that is
  byte-for-byte the shipped doc, so a project carrying an *earlier release* of it
  got the block appended below — the same policy twice, loaded every session.
  Nineteen projects here, 64 KB in total.

  It removes the preamble only when it opens with ragpilot's own heading and at
  least 90% of its lines already appear in the block, and it prints the lines
  that would be lost before deleting anything. On this machine that was one
  line: the `.claude/settings.json` reference a fix in 0.6.0 rewrote. Projects
  whose preamble carries real documentation — an architecture section, a project
  overview — fall below the threshold and are left alone.

- **`ragpilot projects sync --only <pattern>`** — narrow a sync to the projects
  whose path matches, so a fleet-wide write can be tried on two before it is
  trusted on sixty. Comma-separated patterns are a union; leaving the flag off
  still means every project, because narrowing should be something you ask for
  rather than something you get by forgetting a flag.

## [0.7.1] — 2026-09-01

### Fixed
- **A thread stamp fed back into itself.** `session-start` prints open threads
  with their `(opened …)` stamp, that lands in the transcript, and `session-end`
  summarised it straight back — so the same thread reappeared as a new one,
  stamped twice. Stamps are now stripped from incoming items before they are
  compared and before they are written.
- **`flush.model_override` did nothing.** The setting shipped in the config
  template, was documented as "empty = use compiler.model", and had a test — but
  nothing read it, so session summaries always ran on `compiler.model`. Now
  wired: set `compiler.model = "sonnet"` for the nightly compile and
  `flush.model_override = "haiku"` for the per-session summary, which is the far
  easier job.
- **The compiler can no longer invent a wikilink.** It was handed the index of
  existing notes and still linked to slugs that were not in it, leaving dangling
  links for the user to clean up. Links are now filtered at write time against
  the notes that exist plus the ones being written in the same run — a rule the
  model cannot argue with. A hand-written dangling link is still reported, which
  is what that check is for.

### Added
- **`ragpilot projects sync [--agent <a>] [--dry-run]`** — brings every
  registered project's own files up to date with the installed version: the MCP
  registration, the marked block in its agent markdown, and the session hooks
  when a brain exists. New features that live in the binary reach a project on
  its next MCP start; the ones that live *in the project folder* did not, and
  the only way to close that was to visit each project by hand. `--dry-run`
  lists the gaps without writing.

  It calls the same `agents::configure` that `init` does, so the two cannot
  drift, and every write is idempotent.

### Changed
- **Tool descriptions trimmed: ~1940 → ~1570 tokens (19%).** Tool schemas sit in
  the prefix of every single request, so their cost is paid continuously rather
  than per call. Each description still says when to reach for the tool; the
  prose around that is gone. A project created before this keeps its own
  `search_tool_description` — configs are the user's, and are never rewritten.

### Added
- **`ragpilot dashboard`** — a local window onto the project fleet and the
  brain, in two views. **Projects**: layout, index freshness, chunk and point
  counts per project. **Brain**: the whole vault browsable — persona, rules,
  open threads, daily logs, knowledge, skills, inbox, archive — with semantic
  search across all of it. Read any file in place, close a finished thread,
  start a compile. Loopback only, gated by a token minted at startup, no build
  step and no web framework: the page is embedded and served over a small
  hand-written HTTP layer, so the crate stays lean. File reads go through
  `resolve_in_root`, the same guard the MCP file tools use.
- **Rules that accumulate.** `brain_note` with `kind: "rule"` records a
  correction — and the reason for it — in `rules.md`, which loads at the start
  of every session ahead of anything situational. A correction now only has to
  be made once. Duplicates are ignored, so being told the same thing twice does
  not produce two rules.
- **Open work now survives sessions that never mention it.** `brain_load` read
  only the *last* session's open-threads block, so a thread left alone for a few
  days disappeared from the opening context. Threads live in `threads.md` until
  `brain_flush` closes them; upgrading an existing vault seeds the list from
  every session block in the log rather than losing what was there.
- **A session that ends without being recorded now says so.** The hooks make the
  write a mechanism rather than a discipline, but a mechanism can still fail —
  no engine, no network, a model that answers nothing. Every failure path leaves
  a marker; the next `brain session-start` surfaces it once and `brain doctor`
  reports it.
- **`ragpilot migrate --scan <dir>`** — a read-only inventory of every legacy
  `.rag/` project under a directory: where it is, what collection it uses, the
  id it will get, how much project-local data it holds, and whether it has been
  migrated already. Upgrading used to mean remembering where every project was
  and visiting each one.
- **`ragpilot migrate --all <dir>`** — migrates them in one pass.
- **`scripts/verify_migration.py`** — a read-only health check for a migrated
  fleet: every project resolves, has its data, owns its collection alone, and
  answers a search.

### Fixed
- **`brain_note` and `brain_flush` no longer write into a brain that was never
  set up.** They created `daily/` and appended to it in a directory with no
  config, no git and no persona — a half-made vault that `brain_search` then
  correctly reported as missing. Both now refuse, like the read tools do.
- **Two projects can no longer end up sharing one index.** The old scheme named
  a collection after the *folder*, so `~/dev/api` and `~/tmp/api` were one
  collection. Migrating the second aliased it onto the first's index, and from
  then on both projects searched the same one. Migration now refuses to alias a
  collection another project has already claimed, and bulk migration skips such
  projects and names them.
- **`brain compile` no longer loses the material behind a skipped chunk.** A
  chunk whose model output failed to parse was reported as skipped, but its
  source files were still recorded as compiled — so that day's log was never
  retried and its content was silently gone. Chunks now carry the sources that
  went into them, and only the sources of chunks that actually succeeded are
  recorded.
- **`ragpilot brain session-end` no longer hangs in a terminal.** It reads the
  hook payload from stdin, which blocks to EOF on a tty; run by hand with no
  `--transcript` it simply sat there. It now checks for a terminal first and
  exits with the same message it always intended to print.
- `brain doctor`'s git check leaked a heap allocation per pending file.

## [0.7.0] — 2026-08-27

The **second brain**: a persistent memory that belongs to you and your machine
rather than to a repository. Markdown in a git repo — readable, greppable and
revertible without RagPilot in the picture. The vector collection is a
retrieval layer rebuilt from it, never the only copy of anything.

### Added
- **`ragpilot brain init`** — creates `<data_root>/brain/`
  (`daily/ knowledge/ skills/ inbox/ archive/`), makes it a git repo with a
  first commit, and writes `persona.md` and `config.toml`. An existing brain is
  **upgraded, never wiped**: the schema version is bumped and every setting is
  left as it was.
- **Four MCP tools that work in any folder, project or not** — `brain_load`
  (a token-budgeted opening package: persona, open threads, recent decisions),
  `brain_search`, `brain_note` (searchable within a second) and `brain_flush`.
- **Session hooks.** `SessionStart` / `SessionEnd` / `PreCompact` are installed
  into `.claude/settings.local.json` for Claude Code, so context arrives and
  the session is recorded without the agent choosing to cooperate. Clients
  without lifecycle hooks get the same contract as a convention block in their
  agent markdown.
- **`ragpilot brain compile`** — distils changed logs and inbox drops into
  knowledge notes with frontmatter and wikilinks, drafts `skills/` from repeated
  procedures, and commits. It **never deletes**: conflicting information is
  marked with a `> ⚠ Çelişki:` comment under the old claim. Output that does not
  parse is skipped whole and reported — a chunk is never half-applied.
- **`ragpilot brain import`** — ChatGPT exports, claude.ai exports, Claude Code
  and Codex session logs, and plain markdown. Raw conversations are archived
  verbatim; `--limit` and `--since` make a large archive tractable.
- **`ragpilot brain doctor [--fix]`** — schema, engine, scheduler, wikilinks,
  index drift, orphaned vectors and git state. `--fix` repairs only what is
  derived from the markdown; a broken wikilink is reported with a suggestion and
  left to you. `ragpilot doctor` summarises the brain too.
- **`ragpilot brain schedule`** — a systemd user timer or a launchd agent for
  the daily compile. Always explicit; nothing registers a background job on its
  own.
- **Two compiler engines behind one trait.** `claude-cli` runs on your existing
  Claude subscription with no API key; `gemini-api` uses `GEMINI_API_KEY`, read
  from the environment at call time and never written to a config file.
  `--engine` overrides either for one run.
- `rag_search` gained `scope: project | brain | both`; `context_bundle` gained an
  opt-in `include_brain`. Both default to the previous behaviour.
- **[docs/brain.md](docs/brain.md)** — a setup spec written to be handed to a
  coding agent and executed.

### Security
- **Brain data can never reach a reporting path.** `brain_*` calls are excluded
  from the observation seam before any observer is invoked — enforced in the
  open source rather than promised by a separate build, and covered by a test.
  See [SECURITY_MODEL §10](docs/SECURITY_MODEL.md).

## [0.6.0] — 2026-08-27

**A project folder now keeps nothing but its MCP config and agent markdown.**
Everything RagPilot writes moves to one machine-global data root.

### Added
- **Global data layout** — `~/.local/share/ragpilot/` (override with
  `RAGPILOT_DATA_DIR`) holding `registry.json` and `projects/<id>/`. A project
  id is `<folder-slug>-<blake3 of its canonical path>`, which is also its Qdrant
  collection name.
- **`ragpilot migrate [--keep]`** — moves a `.rag/` project into the global
  layout **without re-indexing**: the existing collection is aliased to the new
  name, so search results are identical either side of it. `--keep` copies
  rather than moves, leaving `.rag/` as a working fallback.
- **`ragpilot projects list | rm <id> | relink <id> <path>`**. `rm` follows an
  alias to the physical collection so a migrated project leaves nothing behind,
  and never touches the project's own files.
- **`ragpilot paths`** — prints the resolved locations for the current project,
  so scripts stop guessing at `.rag/`.
- **Layered configuration**: environment > project config > global config >
  built-in defaults. Tables merge; arrays replace.

### Changed
- `ragpilot init <agent>` no longer creates `.rag/`. It registers the project,
  writes the MCP config, and maintains a marked
  `<!-- ragpilot:start -->` block in the agent markdown — created if absent,
  replaced in place if present, appended below your own text otherwise, and
  never duplicated.
- Un-migrated indexes are protected: if the new collection is missing while the
  old name still holds vectors, indexing stops and points at `migrate` rather
  than quietly building an empty collection beside it.

### Fixed
- `ragpilot doctor` checked `.claude/settings.json` for the MCP registration,
  which `init` has not written for some time — a correctly configured project
  failed the check. It now looks at `.mcp.json`, with the old location as a
  fallback.

### Compatibility
- Projects with a `.rag/` directory keep working for one minor release, with a
  one-line migrate reminder on each command.

### Changed
- **The crate is now a library as well as the `ragpilot` binary.** All CLI
  logic moved into the library (`ragpilot::run`); `main.rs` is a thin entry
  point. This lets a separate distribution reuse the exact same engine instead
  of forking it.
- **Generic observation seam** (`ToolObserver` / `ObserverContext` +
  `run_server_with`). The MCP server can call an optional observer *after* each
  exchange is answered — a neutral extension point with no behaviour of its own.
  The open-source binary ships **no** observer and makes no network calls; a
  separate build can attach one. (The core carries no usage/telemetry code.)

### Security
- **Fixed a path-traversal vulnerability** in the file-serving MCP tools
  (`rag_get_file_ranges`, `rag_get_skeleton`). The previous `starts_with`
  containment check was lexical, so `../../../../etc/passwd` resolved and read
  files outside the project root. Paths now go through `resolve_in_root`, which
  rejects `..` and absolute paths and enforces canonical containment (defeating
  symlink escapes); covered by tests and live exploit re-tests.
- Added **[docs/SECURITY_MODEL.md](docs/SECURITY_MODEL.md)** — data-flow
  diagram, trust boundaries, threat table, and a hardening checklist, each
  grounded in the code.

### Added
- **Offline / air-gapped operation** is now first-class: deterministic model
  cache resolution (config `cache_dir` → project `.fastembed_cache` → shared
  `~/.cache/ragpilot/models`), an actionable error when the model is missing,
  a `ragpilot doctor` offline-readiness check, and a README section (verified
  with all network access blocked).

### Fixed
- Config parse errors are surfaced instead of being masked as
  "No .rag/config.toml found".

## [0.5.0] - 2026-07-05

### Added
- **`--version` / `-V` flag** and first **crates.io release**
  (`cargo install ragpilot`).
- **Project-root resolution for folder-independent MCP clients** — the server
  now resolves its project in priority order: an explicit `--root <path>` /
  `RAGPILOT_ROOT` env var, the workspace root the client announces during
  `initialize` (`rootUri` / `workspaceFolders` / `rootPath`), then the working
  directory. Global clients (Antigravity, Windsurf) get `--root`-pinned config
  snippets from `init`.
- **Dart/Flutter** in the `init` language selection; `.dart` files are labeled
  `dart` in search results and language filters.

### Changed
- **Impact analysis is now call-graph-driven.** `impact_analyze` walks
  incoming call edges transitively (BFS with hop distance and `via` chain),
  derives affected files from real callers, matches the import graph with
  language-aware module patterns (Rust `crate::`/`super::`, Python dotted
  modules, JS/TS relative + index imports), skips ambiguous names (multiple
  project-wide definitions) with an explicit signal instead of flooding
  results, and reports real direct-caller counts in `breaking_signals`.
- **`rag_get_file_ranges` resolves symbols through the symbol graph** — exact
  start/end lines for any indexed kind (`const`, `struct`, `pub async fn`, …),
  with a broader qualifier-stripping text fallback.
- **All output is English-only** — generated `AGENTS.md`/`CLAUDE.md` policy
  docs, `doctor` warnings, `init`/`setup` labels, and agent registration
  notices.

### Fixed
- `impact_analyze` returned empty results structurally: imports are stored as
  module paths but were queried with file paths, and the call graph was never
  consulted.
- MCP server startup no longer `exit(1)`s before answering `initialize` when
  no config is found (clients saw `calling "initialize": EOF`); it now answers
  the handshake and reports a clear error on tool calls instead.
- Deleted files no longer leave stale rows in the import-dependency index
  (cleanup on delete + orphan pruning on reindex).

## [0.4.0] - 2026-06-29

### Added
- **MIT `LICENSE` file** and complete Cargo metadata (description, license,
  repository, keywords, categories) — the README already declared MIT, but the
  license file itself was missing.
- **Governance docs**: `CONTRIBUTING.md`, `SECURITY.md`, `CODE_OF_CONDUCT.md`,
  `ROADMAP.md`.
- **Reproducible benchmark harness** under `benchmark/` (replacing the ad-hoc
  `bench/` scripts): ten scenarios, three runs each, writes `results.json` +
  `report.md` + raw outputs.
- Project logo.

## [0.3.0] - 2026-06-20

### Added
- **Multi-client MCP registration** (`src/agents.rs`) — one command,
  `ragpilot init <dir> <agent>`, writes the correct config in each client's
  own format: `claude` (`.mcp.json`), `codex` (`.codex/config.toml`),
  `cursor` (`.cursor/mcp.json`), `vscode` (`.vscode/mcp.json`, root key
  `servers`), and `opencode` (`opencode.json`, root key `mcp` with a command
  array). `all` registers every project client at once.
- **Antigravity CLI support** — Google retired the Gemini CLI on 2026-06-18 in
  favour of the Antigravity CLI (binary `agy`). `antigravity` is now a
  first-class target; `gemini` is accepted as a deprecated alias that
  redirects to it. Antigravity and Windsurf are global-only, so `init` prints
  a ready-to-paste snippet and the exact `$HOME` path instead of writing
  outside the repo.

### Changed
- **Underscore tool names** — all MCP tools were renamed from dotted to
  underscored form (`rag.search` → `rag_search`, `context.bundle` →
  `context_bundle`, etc.). Several clients (Antigravity/Gemini, Copilot,
  Cursor) reject or silently drop names containing dots, which left their tool
  lists empty. The dispatcher normalizes any legacy dotted name to its
  underscore form, so older configs keep working.
- **`initialize` echoes the client's `protocolVersion`** so strict newer
  clients negotiate cleanly, falling back to a known-good version otherwise.
- **English init/setup prompts** — the interactive language/directory
  questions shown during `init` are now in English.
- README and `docs/USAGE.md` updated for the new clients, the underscore tool
  names, and the Gemini → Antigravity migration.

### Fixed
- The registered MCP command and server key are now always `ragpilot`, never
  `rag`. Existing configs written by older versions (`.mcp.json`,
  `.codex/config.toml`) are migrated from the legacy `rag` key/command to
  `ragpilot` in place.

## [0.2.0] - 2026-06-18

### Added
- **Project-aware `init`** — detects the project's languages and source
  directories and pre-fills `include_extensions` / `include_dirs`
  interactively, confirming sensible defaults. Falls back to pure
  auto-detection when stdin/stdout is not a TTY (scripts, agent-driven
  `setup`), so it never blocks. Fixes empty indexes (`Indexed 0 of 0`) on
  non-Rust or non-`src/` projects, where the old hardcoded filters matched
  nothing.
- **Symbols & Graph dashboard** in `ragpilot status` — symbol / call / import
  totals, a by-kind breakdown, hot (most-called) project symbols, and the
  largest files by symbol count, rendered with bar charts from the symbol
  graph.
- **Tree-sitter Rust parser** behind the existing parser trait — exact symbol
  spans, methods inside `impl`, and cross-file call edges that the regex
  heuristic missed (≈12× more call edges measured on this repo). Every other
  language falls back to the regex parser.
- **Semantic diff** — `ragpilot review [<ref>]` (CLI) and the
  `review.semantic_diff` MCP tool. Classifies changes per symbol
  (added / removed / signature_changed / modified) and attaches the blast
  radius (callers from the symbol graph, dependent files from the import
  graph) for PR review and commit-message generation. Defaults to the working
  tree vs `HEAD`; accepts a ref (`HEAD~1`) or range (`main..HEAD`).
- **AST-style context pruning** — `ragpilot skeleton <file>` (CLI) and the
  `rag.get_skeleton` MCP tool render a token-efficient file skeleton
  (signatures, type/struct definitions, imports, doc comments) with bodies
  elided to `...`.

### Fixed
- Symbol-graph orphan cleanup: deleted/moved files no longer leave stale
  symbols behind. `remove_file` now also prunes the symbol graph, and every
  index run self-heals orphans whose path is no longer scanned — keeping
  `nav.symbol_resolve` / `nav.call_graph` / `impact.analyze` and the dashboard
  accurate.
- `ragpilot init --force` now drives a full re-index **without** clobbering a
  user-customized `.rag/config.toml`.

### Changed
- `Cargo.lock` is now tracked (dependencies added → reproducible builds).

## [0.1.0] - 2026-06-18

### Added
- Initial release: local RAG MCP server for Claude Code / Codex — semantic
  code search, `context.bundle`, symbol graph & call graph navigation, impact
  analysis, honest token-saving metrics, and git post-commit/post-merge
  auto-indexing.
