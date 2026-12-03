<!-- clank-right
languages = ["rust"]
-->

# Project map

gitore is a gitweb/cgit-like web interface for a directory of bare git repositories, forked from https://codeberg.org/kallisti5/gitore (which is in turn based on rgit). Axum serves the pages, gitoxide (`gix`) reads the repositories, Askama renders the HTML, and RocksDB holds the indexed metadata.

- `src/main.rs`: command-line options (each also settable by an environment variable), the router, and startup.
- `src/database/indexer.rs`: the background thread that scans `--scan-path` and indexes each repository's commits, branches and tags into RocksDB, every `--refresh-interval`.
- `src/database/schema/`: what is stored in RocksDB, serialized with `rkyv`.
- `src/git.rs`: what is read from the repositories on demand (trees, files, diffs, READMEs), with a small in-memory cache.
- `src/methods/`: the request handlers; `src/methods/repo/` has one per repository page, and `smart_git.rs` serves `git clone` over HTTP.
- `src/syntax_highlight.rs`, `themes/`: tree-sitter highlighting, with Helix's themes.
- `tree-sitter-grammar-repository/`: a workspace crate whose `build.rs` fetches Helix at a pinned commit, then fetches and compiles each grammar that Helix's `languages.toml` lists (except those in its blacklists), so the first build needs network access and takes a while.
- `templates/`: the Askama templates, compiled into the binary.
- `statics/sass/`: the stylesheet, compiled to CSS by `build.rs` and embedded in the binary.

# Before committing

At the workspace root:

	cargo test
