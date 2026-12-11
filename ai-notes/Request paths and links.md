# Request paths and links

- `service` in `src/methods/repo/mod.rs` splits the raw request path at its slashes and percent-decodes each segment (`path_segments`), then `find_page` looks up runs of leading segments in the index, shortest first, until one is a repository and the rest names a page. So a repository below a directory named `tree`, or named `log`, works, and a file named `log` inside the tree too. A segment that decodes to `..` or contains `/` (from `%2F`) is rejected.
- Lookups stop once the run is longer than `PATH_MAX` (4096 bytes); a 60 KB path costs about 12 ms in a debug build.
- `smart_git::handle` gets `PATH_INFO` (`/info/refs` or `/git-upload-pack`) from `find_page` through the `SmartGitPath` extension. `git http-backend` serves only a repository that has a `git-daemon-export-ok` file, so a clone of a test repository without one answers 404.
- Every link percent-encodes what it interpolates: repository paths, tree paths and `h=` values in the templates with askama's `urlencode` filter (it keeps `/`), and `UriQuery`'s `Display` in `src/methods/repo/tree.rs` with `askama::filters::urlencode`, so that both spell a name the same way.
- To test by hand: bare clones with names such as `my repo.git`, `rate%20limit.git`, `grp/tree/deep.git`, `grp2/log`, files such as `a b.txt`, `50%.txt`, `x#y.txt`, `q?.txt`, `src/log`, and refs such as `v1.0+build1`, `fix#1`, `a&b`; run the server with `--scan-path`, `--db-store` and `--bind-address`, then follow every same-site `href` from `/` and look for statuses other than 200.

## Still open

- A tree entry or ref whose name isn't UTF-8 can't be opened: `TreeEntry.name` is a lossy `String`, and `path_segments` requires UTF-8.
- A database error during the repository lookup counts as "not a repository" (`unwrap_or_default` in `service`).
- `latest_commit`, `readme` and `archive` in `src/git.rs` resolve `h` with `find_reference`, which tries tags before branches; `root_tree` and the log page try branches first.
- The commit page's download link falls back to a branch named `master` when HEAD is detached, and the snapshot's `Content-Disposition` doesn't escape `"` in a ref's name.
- A tree `id` that isn't in the repository answers 500.
