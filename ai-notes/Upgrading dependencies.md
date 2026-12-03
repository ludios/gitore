# Upgrading dependencies

`cargo test` covers little of the rendering, so compare HTML instead:

- Run the old and the new binary against the same bare repositories: `gitore -s DIR -b 127.0.0.1:PORT -d $(mktemp -d) --refresh-interval never`. Wait for the log line "Finished periodic index", then fetch every page type (index, summary, about, refs, log, tree, a highlighted file, commit, diff, patch, tag, snapshot, and `git clone` over HTTP) and `diff -r` the results. Compare the snapshot tarballs byte for byte: a change of flate2 backend (which gix's features can pull in) changes the bytes but not the files.
- Before diffing, normalize the footer's `at <timestamp>` and `in <duration>`, the port, "N days ago", and the content hashes in `style-*.css` and `highlight-*.css`.
- `git http-backend` serves only repositories that have a `git-daemon-export-ok` file.
- Right after a restart, the log page can briefly show no commits. 0.3.2 does this too, so it isn't a regression.

Other gotchas:

- `~/.cargo/config.toml` sets `global-min-publish-age = "3 days"`. If every allowed version of a locked crate is yanked, `cargo update` fails; running `cargo update -p NAME@VERSION` for every other package keeps the locked one.
- The Dockerfile's `rust:` image must be at least the highest `rust-version` in Cargo.lock (1.95 since gix 0.91).
- `cargo fmt --check` wasn't clean before 2026-12, so format only the lines you change.
