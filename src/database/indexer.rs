use std::{
    collections::HashSet,
    ffi::OsStr,
    fmt::Debug,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Context;
use gix::{Reference, actor::SignatureRef, bstr::ByteSlice, object::Kind, refs::Category};

use itertools::{Either, Itertools};
use rocksdb::{FlushOptions, WriteBatch};
use time::{OffsetDateTime, UtcOffset};
use tracing::{error, info, info_span, instrument, trace, warn};

use crate::{
    IndexStatus,
    database::schema::{
        WriteFailed,
        commit::Commit,
        prefixes::FAMILIES,
        repository::{ArchivedRepository, Repository, RepositoryId},
        tag::{Tag, TagTree},
    },
};

/// Returns `error` if a write to the database caused it, so that `?` ends the indexing pass:
/// after a failed flush or compaction, `RocksDB` fails every write until it is reopened. Returns
/// `Ok` for any other error; the caller has logged it and goes on with the pass.
fn end_pass_on_write_failure(error: anyhow::Error) -> Result<(), anyhow::Error> {
    if error.downcast_ref::<WriteFailed>().is_some() {
        Err(error)
    } else {
        Ok(())
    }
}

/// Runs one indexing pass: brings the database's repositories, branches and tags up to date with
/// the repositories below `scan_path` (only those that the file `repository_list` names, if it
/// is given), and reports the progress to `index_status`.
///
/// Returns the error if a write to the database failed; the pass ended there.
pub fn run(
    scan_path: &Path,
    repository_list: Option<&Path>,
    db: &Arc<rocksdb::DB>,
    index_status: &IndexStatus,
) -> Result<(), anyhow::Error> {
    let span = info_span!("index_update");
    let _entered = span.enter();

    info!("Starting index update");

    // TODO: Somewhere in here, we need to check repo.objects.store_ref().metrics().unused_slots
    // for each repository, and close / reopen the repo with gixoxide to avoid running out of available
    // slots. See codeberg.org/kallisti5/gitore/issues/22.

    update_repository_metadata(scan_path, repository_list, db, index_status)?;
    update_repository_reflog(scan_path, db.clone(), index_status)?;
    update_repository_tags(scan_path, db.clone(), index_status)?;

    info!("Flushing to disk");
    index_status.begin_phase("flushing", 0);

    // The indexer writes without a write-ahead log, so whatever isn't flushed is lost when the
    // process ends. `DB::flush` would flush only the default column family.
    let mut families = Vec::new();
    for name in FAMILIES {
        families.push(db.cf_handle(name).context("column family missing")?);
    }
    db.flush_cfs_opt(&families, &FlushOptions::default())
        .context(WriteFailed)?;

    info!("Finished index update");
    Ok(())
}

#[instrument(skip(db))]
fn update_repository_metadata(
    scan_path: &Path,
    repository_list: Option<&Path>,
    db: &rocksdb::DB,
    index_status: &IndexStatus,
) -> Result<(), anyhow::Error> {
    let mut discovered = Vec::new();
    discover_repositories(scan_path, repository_list, &mut discovered);
    index_status.begin_phase("metadata", discovered.len() as u64);

    for repository_path in discovered {
        let Some(relative) = get_relative_path(scan_path, &repository_path) else {
            continue;
        };
        let _repo_progress =
            RepositoryProgressGuard::new(index_status, &relative.display().to_string());
        let Some(git_repository) = open_discovered_repo(&repository_path) else {
            continue;
        };

        let id = match Repository::open(db, relative) {
            Ok(v) => v.map_or_else(RepositoryId::new, |v| {
                RepositoryId(v.get().id.0.to_native())
            }),
            Err(error) => {
                // maybe we could nuke it ourselves, but we need to instantly trigger
                // a reindex and we could enter into an infinite loop if there's a bug
                // or something
                error!(%error, "Failed to open repository index {}, please consider nuking database", relative.display());
                continue;
            }
        };

        let Some(name) = relative.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        let description = std::fs::read(repository_path.join("description")).unwrap_or_default();
        let description = String::from_utf8(description)
            .ok()
            .filter(|v| !v.is_empty());

        let owner = git_repository
            .config_snapshot()
            .string("gitweb.owner")
            .map(|v| v.to_string());

        let res = Repository {
            id,
            name: name.to_string(),
            description,
            owner,
            last_modified: {
                let r =
                    find_last_committed_time(&git_repository).unwrap_or(OffsetDateTime::UNIX_EPOCH);
                (r.unix_timestamp(), r.offset().whole_seconds())
            },
            default_branch: find_default_branch(&git_repository).ok().flatten(),
            exported: repository_path.join("git-daemon-export-ok").exists(),
        }
        .insert(db, relative);

        if let Err(error) = res {
            warn!(%error, "Failed to insert repository");
            end_pass_on_write_failure(error)?;
        }
    }

    Ok(())
}

fn find_default_branch(repo: &gix::Repository) -> Result<Option<String>, anyhow::Error> {
    if repo.head()?.is_detached() {
        Ok(None)
    } else {
        Ok(Some(
            repo.head()?
                .referent_name()
                .context("HEAD does not point to anything")?
                .as_bstr()
                .to_string(),
        ))
    }
}

fn find_last_committed_time(repo: &gix::Repository) -> Result<OffsetDateTime, anyhow::Error> {
    let mut timestamp = OffsetDateTime::UNIX_EPOCH;

    for reference in repo.references()?.all()? {
        let Ok(mut reference) = reference else {
            continue;
        };
        let Ok(commit) = reference.peel_to_commit() else {
            continue;
        };

        let committer = commit.committer()?;
        let offset =
            UtcOffset::from_whole_seconds(committer.time()?.offset).unwrap_or(UtcOffset::UTC);
        let committed_time = OffsetDateTime::from_unix_timestamp(committer.time()?.seconds)
            .unwrap_or(OffsetDateTime::UNIX_EPOCH)
            .to_offset(offset);
        timestamp = timestamp.max(committed_time);
    }

    Ok(timestamp)
}

#[instrument(skip(db))]
fn update_repository_reflog(
    scan_path: &Path,
    db: Arc<rocksdb::DB>,
    index_status: &IndexStatus,
) -> Result<(), anyhow::Error> {
    let repos = match Repository::fetch_all(&db) {
        Ok(v) => v,
        Err(error) => {
            error!(%error, "Failed to read repository index to update reflog, consider deleting database directory");
            return Ok(());
        }
    };
    index_status.begin_phase("reflog", repos.len() as u64);

    for (relative_path, db_repository) in repos {
        let _repo_progress = RepositoryProgressGuard::new(index_status, &relative_path);
        let Some(git_repository) = open_repo(scan_path, &relative_path) else {
            continue;
        };

        let references = match git_repository.references() {
            Ok(v) => v,
            Err(error) => {
                error!(%error, "Failed to read references for {relative_path}");
                continue;
            }
        };

        let references = match references.all() {
            Ok(v) => v,
            Err(error) => {
                error!(%error, "Failed to read references for {relative_path}");
                continue;
            }
        };

        let mut valid_references = Vec::new();

        for reference in references {
            let mut reference = match reference {
                Ok(v) => v,
                Err(error) => {
                    error!(%error, "Failed to read reference for {relative_path}");
                    continue;
                }
            };

            let reference_name = reference.name();
            if !matches!(reference_name.category(), Some(Category::LocalBranch)) {
                continue;
            }

            trace!("Processing ref: {relative_path}@{:?}", reference);
            valid_references.push(reference_name.as_bstr().to_string());

            if let Err(error) = branch_index_update(
                &mut reference,
                &relative_path,
                db_repository.get(),
                db.clone(),
                &git_repository,
                false,
                index_status,
            ) {
                error!(%error, "Failed to update reflog for {relative_path}@{:?}", valid_references.last());
                end_pass_on_write_failure(error)?;
            }
        }

        if let Err(error) = db_repository.get().replace_heads(&db, &valid_references) {
            error!(%error, "Failed to update heads");
            end_pass_on_write_failure(error)?;
        }
    }

    Ok(())
}

#[instrument(skip(reference, db_repository, db, git_repository))]
fn branch_index_update(
    reference: &mut Reference<'_>,
    relative_path: &str,
    db_repository: &ArchivedRepository,
    db: Arc<rocksdb::DB>,
    git_repository: &gix::Repository,
    force_reindex: bool,
    index_status: &IndexStatus,
) -> Result<(), anyhow::Error> {
    info!("{}: Refreshing indexes", reference.name().shorten());

    let commit_tree = db_repository.commit_tree(db.clone(), reference.name().as_bstr().to_str()?);

    if force_reindex {
        commit_tree.drop_commits()?;
    }

    let commit = reference.peel_to_commit()?;

    let latest_indexed = if let Some(latest_indexed) = commit_tree.fetch_latest_one()? {
        if commit.id().as_bytes() == latest_indexed.get().hash.as_slice() {
            info!(
                "{}: No changes since last index",
                reference.name().shorten()
            );
            return Ok(());
        }

        Some(latest_indexed)
    } else {
        None
    };

    let tree_len = commit_tree.len()?;
    let mut new_revs = Vec::new();
    let mut seen = latest_indexed.is_none();

    // Walk newest-to-oldest and only retain commits we actually need to index.
    for rev in git_repository.rev_walk([commit.id()]).all()? {
        let rev = rev?;
        if let Some(latest_indexed) = &latest_indexed {
            if rev.id.as_bytes() == latest_indexed.get().hash.as_slice() {
                seen = true;
                break;
            }
        }

        new_revs.push(rev);
    }

    let reference_name = reference.name().shorten().to_string();
    let _reference_progress =
        ReferenceProgressGuard::new(index_status, &reference_name, new_revs.len() as u64);
    let mut processed_commits = 0;
    let mut i = 0;

    for revs in &new_revs.into_iter().rev().chunks(250) {
        if ((i + 1) % 1_000) == 0 {
            info!("{}: {} commits ingested", reference.name().shorten(), i + 1);
        }
        let mut batch = WriteBatch::default();
        for rev in revs {
            processed_commits += 1;
            let commit = rev.object()?;
            let oid = commit.id;
            let commit = commit.decode()?;
            let author = commit.author()?;
            let committer = commit.committer()?;

            Commit::new(oid, &commit, author, committer)?.insert(
                &commit_tree,
                tree_len + i,
                &mut batch,
            )?;
            i += 1;
        }
        index_status.update_reference_progress(processed_commits, i);
        commit_tree.update_counter(tree_len + i, &mut batch)?;
        db.write_without_wal(batch).context(WriteFailed)?;
    }

    if !seen && !force_reindex {
        warn!(
            "{}: Detected converged history, forcing reindex",
            reference.name().shorten()
        );

        return branch_index_update(
            reference,
            relative_path,
            db_repository,
            db,
            git_repository,
            true,
            index_status,
        );
    }

    Ok(())
}

#[instrument(skip(db))]
fn update_repository_tags(
    scan_path: &Path,
    db: Arc<rocksdb::DB>,
    index_status: &IndexStatus,
) -> Result<(), anyhow::Error> {
    let repos = match Repository::fetch_all(&db) {
        Ok(v) => v,
        Err(error) => {
            error!(%error, "Failed to read repository index to update tags, consider deleting database directory");
            return Ok(());
        }
    };
    index_status.begin_phase("tags", repos.len() as u64);

    for (relative_path, db_repository) in repos {
        let _repo_progress = RepositoryProgressGuard::new(index_status, &relative_path);
        let Some(git_repository) = open_repo(scan_path, &relative_path) else {
            continue;
        };

        if let Err(error) = tag_index_scan(
            &relative_path,
            db_repository.get(),
            db.clone(),
            &git_repository,
        ) {
            error!(%error, "Failed to update tags for {relative_path}");
            end_pass_on_write_failure(error)?;
        }
    }

    Ok(())
}

#[instrument(skip(db_repository, db, git_repository))]
fn tag_index_scan(
    relative_path: &str,
    db_repository: &ArchivedRepository,
    db: Arc<rocksdb::DB>,
    git_repository: &gix::Repository,
) -> Result<(), anyhow::Error> {
    let tag_tree = db_repository.tag_tree(db);

    let git_tags: HashSet<_> = git_repository
        .references()
        .context("Failed to scan indexes on git repository")?
        .all()?
        .filter_map(Result::ok)
        .filter(|v| v.name().category() == Some(Category::Tag))
        .map(|v| v.name().as_bstr().to_string())
        .collect();
    let indexed_tags: HashSet<String> = tag_tree.list()?.into_iter().collect();

    // insert any git tags that are missing from the index
    for tag_name in git_tags.difference(&indexed_tags) {
        tag_index_update(tag_name, git_repository, &tag_tree)?;
    }

    // remove any extra tags that the index has
    // TODO: this also needs to check peel_to_tag
    for tag_name in indexed_tags.difference(&git_tags) {
        tag_index_delete(tag_name, &tag_tree)?;
    }

    Ok(())
}

struct RepositoryProgressGuard<'a> {
    index_status: &'a IndexStatus,
}

impl<'a> RepositoryProgressGuard<'a> {
    fn new(index_status: &'a IndexStatus, repository: &str) -> Self {
        index_status.begin_repository(repository);
        Self { index_status }
    }
}

impl Drop for RepositoryProgressGuard<'_> {
    fn drop(&mut self) {
        self.index_status.finish_repository();
    }
}

struct ReferenceProgressGuard<'a> {
    index_status: &'a IndexStatus,
}

impl<'a> ReferenceProgressGuard<'a> {
    fn new(index_status: &'a IndexStatus, reference: &str, total_commits: u64) -> Self {
        index_status.begin_reference(reference, total_commits);
        Self { index_status }
    }
}

impl Drop for ReferenceProgressGuard<'_> {
    fn drop(&mut self) {
        self.index_status.clear_reference();
    }
}

#[instrument(skip(git_repository, tag_tree))]
fn tag_index_update(
    tag_name: &str,
    git_repository: &gix::Repository,
    tag_tree: &TagTree,
) -> Result<(), anyhow::Error> {
    let mut reference = git_repository
        .find_reference(tag_name)
        .context("Failed to read newly discovered tag")?;
    let is_lightweight = tag_ref_target_kind(&reference)? != Kind::Tag;
    let sort_time = tag_sort_time(&reference)?;
    let target_commit = tag_target_commit(&reference)?;

    match reference.peel_to_tag() {
        Ok(tag) => {
            info!("{}: Indexing newly discovered tag", tag_name);
            Tag::new(tag.tagger()?, sort_time, target_commit)?.insert(tag_tree, tag_name)?;
        }
        Err(_) if is_lightweight => {
            info!("{}: Indexing newly discovered lightweight tag", tag_name);
            Tag::new(None, sort_time, target_commit)?.insert(tag_tree, tag_name)?;
        }
        Err(e) => {
            warn!("{}: Unable to peel ref to tag: {}", tag_name, e);
        }
    };

    Ok(())
}

fn tag_ref_target_kind(reference: &Reference<'_>) -> Result<Kind, anyhow::Error> {
    let mut reference = reference.clone();
    let target = reference
        .follow_to_object()
        .context("Failed to resolve tag reference target")?;
    Ok(target.header()?.kind())
}

fn tag_sort_time(reference: &Reference<'_>) -> Result<Option<(i64, i32)>, anyhow::Error> {
    let mut reference = reference.clone();

    if let Ok(tag) = reference.peel_to_tag() {
        return tag.tagger()?.map(signature_time).transpose();
    }

    let mut reference = reference.clone();
    if let Ok(commit) = reference.peel_to_commit() {
        return Ok(Some(signature_time(commit.committer()?)?));
    }

    Ok(None)
}

fn signature_time(signature: SignatureRef<'_>) -> Result<(i64, i32), anyhow::Error> {
    let time = signature.time()?;
    Ok((time.seconds, time.offset))
}

fn tag_target_commit(reference: &Reference<'_>) -> Result<Option<[u8; 20]>, anyhow::Error> {
    let mut reference = reference.clone();
    let Ok(commit) = reference.peel_to_commit() else {
        return Ok(None);
    };

    let oid: [u8; 20] = commit
        .id()
        .detach()
        .as_slice()
        .try_into()
        .context("SHA-256 object IDs are not yet supported")?;
    Ok(Some(oid))
}

#[instrument(skip(tag_tree))]
fn tag_index_delete(tag_name: &str, tag_tree: &TagTree) -> Result<(), anyhow::Error> {
    info!("Removing stale tag from index");
    tag_tree.remove(tag_name)?;

    Ok(())
}

/// Opens an indexed repository for the reflog and tag passes.
///
/// `scan_path`: the directory given by `--scan-path`.
/// `relative_path`: the repository's path inside `scan_path`, which is also its key in the index.
///
/// Returns `None` (after logging why) if the repository can't be opened. Its index stays, even if
/// its directory is gone, because a scan path on an unmounted volume would otherwise lose the
/// index of every repository in it.
#[instrument(skip(scan_path))]
fn open_repo<P: AsRef<Path> + Debug>(
    scan_path: &Path,
    relative_path: P,
) -> Option<gix::Repository> {
    match gix::open_opts(scan_path.join(relative_path.as_ref()), gix_open_options()) {
        Ok(mut v) => {
            v.object_cache_size(10 * 1024 * 1024);
            Some(v)
        }
        Err(error) => {
            warn!(%error, "Failed to reindex, skipping");
            None
        }
    }
}

fn get_relative_path<'a>(relative_to: &Path, full_path: &'a Path) -> Option<&'a Path> {
    full_path.strip_prefix(relative_to).ok()
}

/// Helps reduce the frequency of repo reopens to enlarge slots in gitoxide
/// see https://github.com/GitoxideLabs/gitoxide/issues/1788
fn gix_open_options() -> gix::open::Options {
    gix::open::Options::default()
        .object_store_slots(gix::odb::store::init::Slots::AsNeededByDiskState {
            multiplier: 1.5,
            minimum: 512,
        })
        .open_path_as_is(true)
}

fn discover_repositories(
    current: &Path,
    repository_list: Option<&Path>,
    discovered_repos: &mut Vec<PathBuf>,
) {
    let dirs = if let Some(repo_list) = repository_list {
        let repo_list = match std::fs::File::open(repo_list) {
            Ok(v) => BufReader::new(v).lines(),
            Err(error) => {
                error!(%error, "Failed to open repository list file");
                return;
            }
        };

        let mut out = Vec::new();

        for line in repo_list {
            let line = match line {
                Ok(v) => v,
                Err(error) => {
                    error!(%error, "Failed to read repository list file");
                    return;
                }
            };

            out.push(current.join(line));
        }

        Either::Left(out.into_iter())
    } else {
        let current = match std::fs::read_dir(current) {
            Ok(v) => v,
            Err(error) => {
                error!(%error, "Failed to enter repository directory {}", current.display());
                return;
            }
        };

        Either::Right(
            current
                .filter_map(Result::ok)
                .map(|v| v.path())
                .filter(|path| path.is_dir()),
        )
    };

    for dir in dirs {
        let Err(error) = gix::open_opts(&dir, gix_open_options()) else {
            discovered_repos.push(dir);
            continue;
        };

        // gix_open_options() opens the path as is, so `dir` isn't a repository at all if this
        // check fails.
        if gix::discover::is_git(&dir).is_ok() {
            warn!(%error, "Failed to open repository {} for indexing", dir.display());
        } else if repository_list.is_none() {
            discover_repositories(&dir, None, discovered_repos);
        } else {
            warn!(
                %error,
                "Repository list points to directory which isn't a Git repository: {}",
                dir.display()
            );
        }
    }
}

fn open_discovered_repo(path: &Path) -> Option<gix::Repository> {
    match gix::open_opts(path, gix_open_options()) {
        Ok(mut repo) => {
            repo.object_cache_size(10 * 1024 * 1024);
            Some(repo)
        }
        Err(error) => {
            warn!(%error, "Failed to reopen repository {} for metadata indexing", path.display());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, process::Command, sync::Arc};

    use anyhow::Context;
    use rocksdb::Options;
    use uuid::Uuid;

    use super::{end_pass_on_write_failure, run};
    use crate::{
        IndexStatus,
        database::schema::{
            WriteFailed, commit::CommitTree, prefixes::COMMIT_FAMILY, repository::Repository,
        },
        open_db,
    };

    #[test]
    fn only_a_failed_write_ends_the_pass() {
        let database_error = || {
            let no_database = rocksdb::DB::open_for_read_only(&Options::default(), "", false);
            anyhow::Error::from(no_database.unwrap_err())
        };

        let failed_write = database_error().context(WriteFailed).context("indexing");
        assert!(end_pass_on_write_failure(failed_write).is_err());

        let failed_read = database_error().context("indexing");
        assert!(end_pass_on_write_failure(failed_read).is_ok());
    }

    #[test]
    fn run_indexes_commits_and_stops_when_the_database_fails() {
        let dir = std::env::temp_dir().join(format!("gitore-indexer-test-{}", Uuid::new_v4()));
        let scan_path = dir.join("repos");
        let repo = scan_path.join("one.git");
        fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let mut command = Command::new("git");
            // A `GIT_DIR` from the caller would aim these commands at the caller's repository.
            let status = command
                .env_remove("GIT_DIR")
                .args(args)
                .current_dir(&repo)
                .status();
            assert!(status.unwrap().success(), "git {args:?} failed");
        };
        git(&["init", "--bare", "--initial-branch=main"]);
        let commit = [
            "-c",
            "user.name=gitore-test",
            "-c",
            "user.email=gitore@example.com",
            "commit-tree",
            "-m",
            "initial",
            // the empty tree
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
        ];
        let output = Command::new("git")
            .env_remove("GIT_DIR")
            .args(commit)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(output.status.success());
        let commit = String::from_utf8(output.stdout).unwrap();
        git(&["update-ref", "refs/heads/main", commit.trim()]);
        // A reference that can't be read costs only itself.
        fs::write(repo.join("refs/heads/broken"), "not a reference\n").unwrap();

        let db_path = dir.join("db");
        let db = open_db(&db_path).unwrap();
        run(&scan_path, None, &db, &IndexStatus::default()).unwrap();
        let indexed = Repository::open(&db, "one.git").unwrap().unwrap();
        let commits: CommitTree = indexed.get().commit_tree(db.clone(), "refs/heads/main");
        assert_eq!(commits.len().unwrap(), 1);
        let flushed = db.live_files().unwrap();
        assert!(
            flushed
                .iter()
                .any(|file| file.column_family_name == COMMIT_FAMILY),
            "the pass ends with the commits on disk"
        );
        drop(indexed);
        drop(commits);
        drop(db);

        // A database that is open only for reading fails every write.
        let families = rocksdb::DB::list_cf(&Options::default(), &db_path).unwrap();
        let read_only =
            rocksdb::DB::open_cf_for_read_only(&Options::default(), &db_path, families, false);
        let error = run(
            &scan_path,
            None,
            &Arc::new(read_only.unwrap()),
            &IndexStatus::default(),
        )
        .unwrap_err();
        assert!(error.downcast_ref::<WriteFailed>().is_some());

        fs::remove_dir_all(&dir).unwrap();
    }
}
