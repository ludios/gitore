# The index and what is read from git

- Since schema 8, RocksDB holds only repository metadata, each branch's commits, and tags. The tree page reads trees from git per request (`tree_path` in `src/git.rs`): one tree object for each directory on the way to the path, about 1 ms on nixpkgs.
- Schema 7 and earlier walked the whole tree of every commit and stored a flattened copy for every distinct set of paths. On finssd2 that reached 58 GB for part of nixpkgs (95,662 tree entries, 1.1 million commits). Don't bring a per-commit tree walk back into the indexer.
- Commits are still stored once for each branch that contains them, so the database grows with branches × commits. Four nixpkgs branches (2.7 million commits) take 414 MB and 27 s to index on an idle xclank. A repository with hundreds of long branches would need commits keyed by id, or a log read from git.
- A RocksDB background error (for example a flush that fails with "Too many open files") is kept: every later write and flush returns that same error until the database is reopened. The log then names the same SST file in every error. The indexer ends its pass at the first `rocksdb::Error` (`end_pass_on_database_error`).
- Removing a column family needs a `SCHEMA_VERSION` bump. `open_db` also opens the column families that an older schema left, because RocksDB refuses to open a database unless every column family is named, and the version can only be read from an open database.
- To test against a large repository: `git clone --bare --shared ~/code/system/nixpkgs`, then delete all but a few branches in the clone (the checkout has 322 branches).
- The tree page doesn't percent-decode the path, so a file whose name has a space or a non-ASCII character can't be opened (500). This was so before schema 8 too.
