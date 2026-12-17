<p align="center">
  <img src="https://raw.githubusercontent.com/alikaya/ragpilot/main/logo.png" alt="ragpilot logo" width="200">
</p>

<h1 align="center">ragpilot</h1>

<p align="center">RAG (Retrieval-Augmented Generation) MCP server for local codebases.</p>

<p align="center">
  <a href="https://crates.io/crates/ragpilot"><img src="https://img.shields.io/crates/v/ragpilot.svg" alt="crates.io"></a>
  <a href="https://crates.io/crates/ragpilot"><img src="https://img.shields.io/crates/d/ragpilot.svg" alt="downloads"></a>
  <a href="https://github.com/alikaya/ragpilot/blob/main/LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT license"></a>
</p>

Provides tools to AI agents — Claude Code, Codex, Cursor, VS Code, opencode, Antigravity, and Windsurf — that help them understand your project: semantic search, symbol navigation, impact analysis, and context bundling.

---

## Features

- **Semantic search** — Vector-based code search with Qdrant + fastembed
- **Symbol graph** — Function/struct/class definitions, import and call relationships
- **Multi-language parsing** — Tree-sitter symbol & call extraction for Rust, Python, JavaScript, TypeScript, Go, Java, C, C++, C#, Ruby, PHP, Lua, GDScript, Godot shaders, QML and Vue components (regex fallback for other languages); queries live in `queries/<lang>/*.scm` and can be overridden per project
- **Impact analysis** — Show which files would be affected before refactoring
- **Context bundling** — Complete context in a single call with token budgeting
- **Incremental indexing** — Re-index only changed files
- **Real-time watching** (opt-in) — Re-index files as they change while the MCP server is running
- **Multiple embeddings** — Local (fastembed) or API (OpenAI, Cohere, Jina)
- **Multi-client setup** — One-command MCP registration for Claude Code, Codex, Cursor, VS Code, and opencode (plus paste-in snippets for the global-only Windsurf & Antigravity CLI) via `ragpilot init <dir> <agent>`

> ### 💜 Support RagPilot
>
> RagPilot measures its own worth — run `ragpilot stats` to see the tokens it
> saves you versus feeding whole files to your agent. If it earns its keep,
> please **[become a sponsor](https://github.com/sponsors/alikaya)** and keep
> the open-source core independent and free for everyone.
>
> [![Sponsor on GitHub](https://img.shields.io/badge/Sponsor-GitHub_Sponsors-ea4aaa?logo=githubsponsors&logoColor=white)](https://github.com/sponsors/alikaya)

---

## 📊 Performance & Token Efficiency

`ragpilot` is built around token budgeting: instead of dumping whole files into the LLM context, it bundles only the chunks a task needs. The numbers below come from a **reproducible benchmark** — [`benchmark/run_benchmark.sh`](benchmark/run_benchmark.sh) — that runs ten scenarios (search, `context_bundle`, symbol navigation, impact analysis, skeletons, incremental indexing) three times each and writes `results.json` + `report.md` + raw outputs. Point it at any indexed project.

Measured on two codebases with the local `bge-small` model:

| Codebase | Files | `context_bundle` saving (aggregate) | Per-task range | 1-file re-index |
| :--- | :--- | :--- | :--- | :--- |
| **ragpilot** (this repo · Rust) | 31 | **6.0x** — 80–85% fewer tokens | 5.2x–6.72x | ~287 ms |
| **NewPortal** (Nuxt + Rust app) | 213 | **9.12x** — 89% fewer tokens | 3.98x–23.85x | ~272 ms |

- **Semantic search** lands on the right file (e.g. a Qdrant query → `src/store/qdrant.rs`, 0.81 cosine).
- **Skeletons** cut large code files by **84–93%** (signatures kept, bodies elided).
- **Incremental indexing** re-embeds only changed files — a no-op scan is ~240 ms.

> 💡 **How to read this:** the full-file baseline is an **upper bound** (the tokens an agent would spend reading every relevant file whole), so absolute ratios are optimistic and shift with codebase size, language mix, and embedding model. Per task the ratio tracks *how much* context a task retrieves, not its label — it is **not strictly monotonic**. See [`benchmark/report.md`](benchmark/report.md) for full methodology and caveats.

---

## Requirements

- [Qdrant](https://qdrant.tech) vector database
- Rust 1.75+ — only to build from source; the Linux tarball needs no toolchain

```bash
# Start Qdrant with Docker
docker run -d -p 6334:6334 qdrant/qdrant
```

---

## Installation

### Ubuntu 22.04+ / Debian (prebuilt binary)

No Rust toolchain, no compile. Download the tarball from the
[latest release](https://github.com/alikaya/ragpilot/releases/latest) and:

```bash
tar -xzf ragpilot-0.12.0-x86_64-linux-gnu.tar.gz
cd ragpilot-0.12.0-x86_64-linux-gnu
./install.sh
```

It lands in `/usr/local/bin` when you have the rights for it and in
`~/.local/bin` when you do not, so `sudo` is optional rather than assumed. The
installer checks the architecture and your glibc before copying anything, then
runs the binary once to prove the install worked, and tells you about anything
still missing — a `PATH` that does not include the target directory, or a
Qdrant that is not answering yet.

```bash
./install.sh --prefix /opt/ragpilot   # somewhere else
./install.sh --uninstall              # remove the binary, keep your data
```

Requires x86_64 and glibc 2.35 or newer — Ubuntu 22.04, Debian 12, and
everything after them. On anything older or on ARM, install from source.

To build the tarball yourself, see [packaging/](packaging/): one script, and
the compile happens inside `ubuntu:22.04` so the result cannot pick up a newer
glibc than the target has.

### Arch Linux (AUR)

```bash
yay -S ragpilot        # or: paru -S ragpilot
```

Builds from the release tag. Qdrant is an optional dependency — install the
`qdrant` AUR package or run it in Docker.

### From crates.io

```bash
LIBONNXRUNTIME_NO_PKG_CONFIG=1 cargo install ragpilot
```

The variable makes the build embed its own ONNX Runtime. Without it, a system
`onnxruntime` is linked when one is installed, and ragpilot stops starting if
that package is later removed. If you have none installed, plain
`cargo install ragpilot` gives the same result.

### From source

```bash
git clone https://github.com/alikaya/ragpilot
cd ragpilot
cargo install --path .
```

---

## Quick Start

```bash
cd /your/project

# Index the project only
ragpilot init

# Index + register the MCP server with a specific agent:
ragpilot init . claude      # Claude Code  → .mcp.json + CLAUDE.md
ragpilot init . codex       # Codex        → .codex/config.toml + AGENTS.md
ragpilot init . cursor      # Cursor       → .cursor/mcp.json + AGENTS.md
ragpilot init . vscode      # VS Code      → .vscode/mcp.json + AGENTS.md
ragpilot init . opencode    # opencode     → opencode.json + AGENTS.md

# Register every supported client at once
ragpilot init . all
```

> `setup` is an alias for `init <folder> <agent>`, so `ragpilot setup . claude` works too.

See [Supported MCP Clients](#supported-mcp-clients) for the full list, including the global-only clients (Windsurf, Antigravity).

### Manual MCP Registration

Add to `.claude/settings.json`:

```json
{
  "mcpServers": {
    "ragpilot": {
      "type": "stdio",
      "command": "ragpilot",
      "args": ["--mcp-server"]
    }
  }
}
```

---

## Supported MCP Clients

`ragpilot init <dir> <agent>` writes the correct config for each client in its own format. Each client discovers MCP servers differently — `ragpilot` handles the per-client root key and entry shape automatically, and migrates any older `rag` entry to `ragpilot`.

| `<agent>` | Config file written | MCP key | Scope |
|-----------|---------------------|---------|-------|
| `claude` | `.mcp.json` + `CLAUDE.md` | `mcpServers` | project |
| `codex` | `.codex/config.toml` + `AGENTS.md` | `[mcp_servers.ragpilot]` | project |
| `cursor` | `.cursor/mcp.json` + `AGENTS.md` | `mcpServers` | project |
| `vscode` | `.vscode/mcp.json` + `AGENTS.md` | `servers` | project |
| `opencode` | `opencode.json` + `AGENTS.md` | `mcp` (command array) | project |
| `windsurf` | `~/.codeium/windsurf/mcp_config.json` | `mcpServers` | **global** |
| `antigravity` | `~/.gemini/config/mcp_config.json` | `mcpServers` | **global** |
| `all` | every project client + both global snippets | — | — |

**Global-only clients** (Windsurf, Antigravity CLI/IDE) keep their config in `$HOME` and would affect every project, so `ragpilot` never writes outside the repo for them — it prints a ready-to-paste snippet and the exact file path instead.

> **Gemini CLI** was retired on 2026-06-18 in favour of the **Antigravity CLI** (binary `agy`). `gemini` is still accepted as a deprecated alias and is redirected to `antigravity`. Antigravity CLI and IDE 2.0 share `~/.gemini/config/mcp_config.json`; the CLI-only path is `~/.gemini/antigravity-cli/mcp_config.json`.

---

## CLI Commands

| Command | Description |
|---------|-------------|
| `ragpilot init <folder> <agent>` | Index + register the MCP server for an agent (`claude` \| `codex` \| `cursor` \| `vscode` \| `opencode` \| `windsurf` \| `antigravity` \| `all`) |
| `ragpilot setup <folder> <agent>` | Alias for `ragpilot init <folder> <agent>` |
| `ragpilot init [--force]` | Index the project for the first time |
| `ragpilot update` | Re-index changed files |
| `ragpilot status` | Show index statistics |
| `ragpilot clean [--yes]` | Delete the Qdrant collection |
| `ragpilot hooks` | Install git `post-commit` / `post-merge` hooks |
| `ragpilot migrate [--keep]` | Move this project's legacy `.rag/` into the global data directory |
| `ragpilot migrate --scan <dir>` | Inventory every legacy project under a directory (read-only) |
| `ragpilot migrate --all <dir>` | Migrate all of them |
| `ragpilot projects list\|rm\|relink` | Manage registered projects |
| `ragpilot projects sync` | Bring every registered project's agent files up to date — see below |
| `ragpilot paths` | Print where this project's data lives |
| `ragpilot dashboard [--open]` | Local dashboard: projects + brain — see below |
| `ragpilot stats` | Tokens the last `context_bundle` calls saved |
| `ragpilot skeleton <file>` | Print a token-efficient skeleton of a file |
| `ragpilot review [<ref>]` | Semantic diff: which symbols changed and what they reach |
| `ragpilot brain <subcommand>` | The second brain — see [docs/brain.md](docs/brain.md) |
| `ragpilot doctor` | Check installation and configuration |
| `ragpilot --mcp-server` | Start the MCP server over stdio |

### Examples

```bash
# Codex setup for a Vue.js project
ragpilot setup /home/user/vueadmin codex

# Setup with Claude Code
ragpilot setup /home/user/api-server claude

# Index only src/ and lib/ directories (project config)
# include_dirs = ["src", "lib"]
ragpilot update
```

---

## MCP Tools

AI agents use these tools automatically:

| Tool | Description |
|------|-------------|
| `rag_search` | Semantic code search (filter by: path, language, extension) |
| `rag_get_chunks` | Retrieve full content by chunk ID |
| `rag_get_file_ranges` | Read specific line ranges or symbol definitions |
| `rag_get_skeleton` | File structure — signatures without bodies |
| `rag_index_status` | Index status and dirty file count |
| `rag_ensure_index` | Re-index changed files |
| `nav_symbol_resolve` | Symbol definition + call graph |
| `nav_call_graph` | BFS call tree (incoming + outgoing) |
| `impact_analyze` | Pre-refactor impact analysis |
| `context_bundle` | Token-budgeted complete context bundle |
| `review_semantic_diff` | Changed symbols in a diff + their blast radius |
| `brain_load` | Second-brain context for the start of a session |
| `brain_search` | Semantic search across the second brain |
| `brain_note` | Record a decision or a fact, searchable immediately |
| `brain_flush` | Write the session summary to the brain |

---

## Where your data lives

Since 0.6.0 a project keeps **nothing but the MCP config and the agent markdown
file** in its own folder. Everything RagPilot writes lives under one
machine-global root:

```
~/.local/share/ragpilot/          # or $RAGPILOT_DATA_DIR
  config.toml                     # global defaults (Qdrant URL, embedding model)
  registry.json                   # canonical project path → project id
  projects/<id>/                  # config.toml, state.json, stores.db, queries/
  brain/                          # the second brain (see below)
```

A project id is `<folder-slug>-<hash of its canonical path>`, which is also its
Qdrant collection name. `ragpilot paths` prints where any project's data lives.

```bash
ragpilot projects list                       # every registered project
ragpilot projects relink <id> <new-path>     # after moving a folder
ragpilot projects rm <id>                    # unregister + delete its data
```

### Keeping projects up to date

A release that adds a tool or changes the agent instructions leaves every
project you already set up a version behind. `projects sync` closes that gap
without visiting them one by one:

```bash
ragpilot projects sync --dry-run     # what is missing, and where
ragpilot projects sync               # fix it
```

It walks the registry and, per project, restores a missing MCP entry, refreshes
the marked block in the agent file and installs the session hooks when a brain
exists. It runs the same code `init` does, so the two cannot drift apart. Your
own edits are left alone: the MCP entry keeps every key RagPilot does not own —
`env` in particular — and only the marked block in the agent file is rewritten.

```bash
ragpilot projects sync --only api,web     # substring match on the path
ragpilot projects sync --agent codex      # default is claude
ragpilot projects sync --tidy             # also drop preamble the block repeats
```

`--tidy` is opt-in and conservative. Some agent files open with a paragraph
explaining RagPilot that the managed block below now says better; where that
text is **provably** redundant, `--tidy` removes it and prints every line it
would delete first. Without the flag you are only told it is there.

### Upgrading a `.rag/` project

Projects created before 0.6.0 keep working, with a one-line reminder on each
command. When you are ready:

```bash
ragpilot migrate --scan ~/Projects   # inventory: what is still on the old layout
ragpilot migrate --all  ~/Projects   # migrate all of them
```

Or one project at a time:

```bash
cd /path/to/project
ragpilot migrate            # --keep leaves .rag/ in place as a fallback
```

Migration **does not re-index**. The existing Qdrant collection is aliased to
the new name, so it costs no embedding calls and search results are identical
either side of it. Configuration and state are moved, the project is registered,
and `.rag/` is removed only after you confirm.

After migrating, check the result:

```bash
python3 scripts/verify_migration.py
```

It is read-only, and checks the things that would otherwise fail quietly: every
registered project still exists and has its data files, resolves to a real
collection, **owns that collection alone**, and actually answers a search. It
also lists collections nothing claims any more.

`--scan` is read-only — run it first to see what you have. It also flags a real
hazard: the old scheme named collections after the *folder*, so two projects
with the same folder name in different places shared one index. Bulk migration
skips those and tells you which; migrating both would have left them sharing a
single index for good.

---

## Local dashboard

```bash
ragpilot dashboard --open
```

Two views. **Projects**: every registered project with its layout, index
freshness, chunk and point counts. **Brain**: the whole vault, browsable —
persona, rules, open threads, daily logs, knowledge notes, skills, inbox,
archive — with semantic search across all of it. Read any file in place, close
a finished thread, start a compile.

It binds to the loopback interface only and is gated by a token minted at
startup (printed with the URL), because the page can act and a page in your
browser must not be able to act just by knowing the port. There is no build
step and no web framework: the page is embedded in the binary and served over
about a hundred lines of HTTP.

Nothing here talks to a server, and nothing here is reported to one.

---

## Second brain

RagPilot can also keep a **second brain**: a persistent memory that belongs to
you and your machine rather than to a repository. It is markdown in a git repo —
readable, greppable and revertible without RagPilot in the picture.

Sessions stop starting from nothing. When one opens, the agent is handed who you
are, what was left half-done and what was already decided. When it closes, the
session is summarised and written back down. A nightly compiler distils the logs
into knowledge notes; it only ever adds, and marks conflicting information
instead of overwriting it.

```bash
ragpilot brain init          # create the vault
ragpilot brain hooks         # wire it into Claude Code (or: ragpilot init . <agent>)
ragpilot brain import ~/Downloads/conversations.json   # bring your history in
```

**Point your agent at [docs/brain.md](docs/brain.md) and it will set this up for
you** — the file is written to be executed, not just read.

---

## Configuration

The project `config.toml` is created automatically by `ragpilot init`
(`ragpilot paths` prints its location). Machine-wide defaults can go in
`~/.local/share/ragpilot/config.toml`; the precedence is
**environment > project config > global config > built-in defaults**.

```toml
[project]
name = "my-project"

[embedding]
provider = "local"   # "local" | "api"

[embedding.local]
model = "BAAI/bge-small-en-v1.5"   # dim=384, 130MB

[qdrant]
url = "http://localhost:6334"

[indexing]
chunk_size    = 400
chunk_overlap = 50
include_extensions = ["rs", "py", "ts", "js", "go", "md"]
exclude_dirs  = ["target", "node_modules", ".git"]
# include_dirs = ["src", "lib"]   # if empty, the entire project is indexed

[watcher]
enabled     = false   # true: re-index files as they change while MCP is running
debounce_ms = 2000

[symbol_graph]
enabled   = true
max_depth = 3         # impact_analyze BFS depth
```

### Supported Embedding Models

| Model | Dimensions | Size |
|-------|------------|------|
| `BAAI/bge-small-en-v1.5` | 384 | 130 MB (default) |
| `BAAI/bge-base-en-v1.5` | 768 | 430 MB |
| `BAAI/bge-large-en-v1.5` | 1024 | 1.2 GB |
| `nomic-ai/nomic-embed-text-v1.5` | 768 | — |

### Offline / Air-Gapped Operation

With the local provider, only the **first** run needs internet — it downloads
the embedding model from huggingface.co into a cache. After that, indexing and
search run fully offline (verified with all network access blocked).

The cache location is resolved in this order:

1. `embedding.local.cache_dir` in the project config (if set)
2. `<project>/.fastembed_cache/` (if it already exists)
3. `~/.cache/ragpilot/models/` — shared user-level default, so the model is
   downloaded once per machine, not once per project

For a machine with no internet access:

```bash
# On a networked machine (same OS/arch), populate the cache once:
cargo install ragpilot && cd /any/project && ragpilot init

# Copy the cache to the air-gapped machine:
cp -r ~/.cache/ragpilot/models  <air-gapped>:~/.cache/ragpilot/models

# Verify offline readiness on the target machine:
ragpilot doctor    # → "✓ Embedding model cached (…)"
```

Everything else is local by design: Qdrant runs on your own host, the symbol
graph is SQLite on disk, and `ragpilot` never calls a language-model API.

For the full data-flow diagram, trust boundaries, threat model, and a
hardening checklist, see [`docs/SECURITY_MODEL.md`](docs/SECURITY_MODEL.md).

---

## Project Structure

```
src/
  main.rs              CLI dispatcher
  agents.rs            Per-client MCP registration (claude/codex/cursor/vscode/opencode/…)
  wizard.rs            Interactive language/dir detection for init
  config.rs            TOML configuration structs
  indexer.rs           File scanning, chunking, hash detection
  orchestrator.rs      Indexing engine that coordinates all stores
  watcher.rs           Real-time file watcher (notify v6)
  semantic_diff.rs     Symbol-level diff + blast radius (review command)
  skeleton.rs          Token-efficient file skeletons
  tokens.rs            Token estimation
  parser/
    mod.rs             Symbol/import/call data structures
    regex_parser.rs    Language-specific regex parser (fallback)
    tree_sitter_parser.rs  Multi-language tree-sitter parser (tags.scm engine, 11 languages)
    scope.rs           Scopes, imports and types of Python / TypeScript / JavaScript files
    rust_scope.rs      The same for Rust: modules, crates, traits, macro arguments
    vue.rs             Vue components (.vue) read as TypeScript, template included
  embedder/
    mod.rs             Embedder trait + factory
    local.rs           fastembed wrapper
    api.rs             OpenAI/Cohere/Jina HTTP embedder
  store/
    mod.rs             Chunk, SearchFilters, VectorStore trait
    qdrant.rs          Qdrant implementation
    sqlite.rs          SQLite schema and connection manager
    symbol_graph.rs    Symbol graph store
    resolver.rs        Which definition a call reaches
    rust_std.rs        What Option, Vec, Arc, Mutex … do to the type inside
    project_tree.rs    Project tree store
    impact_index.rs    Reverse dependency store
  mcp/
    mod.rs             stdio JSON-RPC server loop
    protocol.rs        McpRequest / McpResponse
    tools/
      mod.rs           McpContext + dispatch (underscore tool names)
      rag.rs           rag_search / rag_get_chunks / rag_get_file_ranges / rag_get_skeleton
      nav.rs           nav_symbol_resolve / nav_call_graph
      impact.rs        impact_analyze
      context.rs       context_bundle
      index.rs         rag_index_status + rag_ensure_index
      review.rs        review_semantic_diff
queries/               Per-language tree-sitter queries (.scm) — embedded, overridable per project
benchmark/             Reproducible performance / token-efficiency harness (run_benchmark.sh)
  call_accuracy/       Reported callers checked against the TypeScript compiler, pyright and rust-analyzer (run.sh)
```

> **Note on tool names:** MCP tools use underscores (e.g. `rag_search`), not dots. Some clients (Antigravity/Gemini, Copilot, Cursor) reject or silently drop names containing dots. Legacy dotted names are still accepted by the dispatcher for backward compatibility.

---

## Data Storage

```
~/.local/share/ragpilot/projects/<id>/
  config.toml    Project configuration
  state.json     File hash table (change detection)
  stores.db      SQLite: symbols, tree, dependencies
  queries/       Per-project tree-sitter query overrides
```

Qdrant collection: the project id, `<folder-slug>-<path-hash>`.
Run `ragpilot paths` to see the resolved locations for any project.

Projects created before 0.6.0 keep everything in a project-local `.rag/`
directory and continue to work — see [Upgrading a `.rag/` project](#upgrading-a-rag-project).

---

## Development

```bash
# Debug build
cargo build

# Test
cargo test

# Log level
RAG_LOG=debug ragpilot update

# MCP server debug
RAG_LOG=debug ragpilot --mcp-server 2>debug.log
```

---

## License

MIT
