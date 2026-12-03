use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsStr,
    fmt::Debug,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Context;
use gix::{
    ObjectId, Reference, Url,
    actor::SignatureRef,
    bstr::{BStr, ByteSlice},
    object::Kind,
    objs::tree::EntryKind,
    refs::Category,
    url::Scheme,
};

use itertools::{Either, Itertools};
use rocksdb::WriteBatch;
use time::{OffsetDateTime, UtcOffset};
use tracing::{error, info, info_span, instrument, trace, warn};
use xxhash_rust::xxh3::Xxh3;

use crate::{
    IndexStatus,
    database::schema::{
        commit::Commit,
        repository::{ArchivedRepository, Repository, RepositoryId},
        tag::{Tag, TagTree},
    },
    git::{PathVisitor, PathVisitorHandler},
};

use super::schema::tree::{SortedTree, SortedTreeItem, Tree, TreeItem, TreeItemKind, TreeKey};

pub fn run(
    scan_path: &Path,
    repository_list: Option<&Path>,
    db: &Arc<rocksdb::DB>,
    index_status: &IndexStatus,
) {
    let span = info_span!("index_update");
    let _entered = span.enter();

    info!("Starting index update");

    // TODO: Somewhere in here, we need to check repo.objects.store_ref().metrics().unused_slots
    // for each repository, and close / reopen the repo with gixoxide to avoid running out of available
    // slots. See codeberg.org/kallisti5/gitore/issues/22.

    update_repository_metadata(scan_path, repository_list, db, index_status);
    update_repository_reflog(scan_path, db.clone(), index_status);
    update_repository_tags(scan_path, db.clone(), index_status);

    info!("Flushing to disk");
    index_status.begin_phase("flushing", 0);

    if let Err(error) = db.flush() {
        error!(%error, "Failed to flush database to disk");
    }

    info!("Finished index update");
}

#[instrument(skip(db))]
fn update_repository_metadata(
    scan_path: &Path,
    repository_list: Option<&Path>,
    db: &rocksdb::DB,
    index_status: &IndexStatus,
) {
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
        }
    }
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
        let Ok(commit) = reference.unwrap().peel_to_commit() else {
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
fn update_repository_reflog(scan_path: &Path, db: Arc<rocksdb::DB>, index_status: &IndexStatus) {
    let repos = match Repository::fetch_all(&db) {
        Ok(v) => v,
        Err(error) => {
            error!(%error, "Failed to read repository index to update reflog, consider deleting database directory");
            return;
        }
    };
    index_status.begin_phase("reflog", repos.len() as u64);

    for (relative_path, db_repository) in repos {
        let _repo_progress = RepositoryProgressGuard::new(index_status, &relative_path);
        let Some(git_repository) = open_repo(scan_path, &relative_path, db_repository.get(), &db)
        else {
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

        let submodules = match git_repository.submodules() {
            Ok(submodules) => submodules
                .into_iter()
                .flatten()
                .filter_map(|v| Some((v.name().to_path_lossy().to_path_buf(), v.url().ok()?)))
                .collect::<BTreeMap<_, _>>(),
            Err(error) => {
                error!(%error, "Failed to read submodules for {relative_path}");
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
                &submodules,
                index_status,
            ) {
                error!(%error, "Failed to update reflog for {relative_path}@{:?}", valid_references.last());
            }
        }

        if let Err(error) = db_repository.get().replace_heads(&db, &valid_references) {
            error!(%error, "Failed to update heads");
        }
    }
}

#[instrument(skip(reference, db_repository, db, git_repository))]
fn branch_index_update(
    reference: &mut Reference<'_>,
    relative_path: &str,
    db_repository: &ArchivedRepository,
    db: Arc<rocksdb::DB>,
    git_repository: &gix::Repository,
    force_reindex: bool,
    submodules: &BTreeMap<PathBuf, Url>,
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

    let mut hasher = Xxh3::new();
    let mut tree_cache = HashMap::new();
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

            let tree = git_repository.find_tree(commit.tree())?;
            let tree_id = index_tree(
                &db,
                &mut batch,
                &tree,
                &mut hasher,
                &mut tree_cache,
                submodules,
            )?;

            Commit::new(oid, &commit, author, committer, tree_id)?.insert(
                &commit_tree,
                tree_len + i,
                &mut batch,
            )?;
            i += 1;
        }
        index_status.update_reference_progress(processed_commits, i);
        commit_tree.update_counter(tree_len + i, &mut batch)?;
        db.write_without_wal(batch)?;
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
            submodules,
            index_status,
        );
    }

    Ok(())
}

fn index_tree(
    database: &rocksdb::DB,
    batch: &mut WriteBatch,
    tree: &gix::Tree<'_>,
    hasher: &mut Xxh3,
    tree_cache: &mut HashMap<ObjectId, u64>,
    submodules: &BTreeMap<PathBuf, Url>,
) -> Result<u64, anyhow::Error> {
    if let Some(existing) = tree_cache.get(&tree.id) {
        return Ok(*existing);
    }

    if let Some(existing) = Tree::find(database, tree.id)? {
        tree_cache.insert(tree.id, existing);
        return Ok(existing);
    }

    hasher.reset();
    tree.traverse()
        .breadthfirst(&mut PathVisitor::new(TreeHasherVisitor { hasher }))?;
    let digest = hasher.digest();

    if !TreeItem::contains(database, digest)? {
        let mut sorted_out = SortedTree::default();

        tree.traverse()
            .breadthfirst(&mut PathVisitor::new(TreeItemIndexerVisitor {
                buffer: Vec::new(),
                digest,
                database,
                batch,
                submodules,
                sorted: &mut sorted_out,
            }))?;

        sorted_out.insert(digest, database, batch)?;
    }

    Tree {
        indexed_tree_id: digest,
    }
    .insert(database, batch, tree.id)?;
    tree_cache.insert(tree.id, digest);

    Ok(digest)
}

/// Walks the entire tree and hashes all the (path, mode)s so trees can be deduplicated.
///
/// Note: unlike git's tree oid, this does not take into account blob contents.
struct TreeHasherVisitor<'a> {
    hasher: &'a mut Xxh3,
}

impl PathVisitorHandler for TreeHasherVisitor<'_> {
    fn visit(
        &mut self,
        entry: &gix::objs::tree::EntryRef<'_>,
        path: &BStr,
    ) -> gix::traverse::tree::visit::Action {
        self.hasher.update(path);
        self.hasher.update(&entry.mode.value().to_ne_bytes());
        gix::traverse::tree::visit::Action::Continue(true)
    }
}

struct TreeItemIndexerVisitor<'a> {
    digest: u64,
    buffer: Vec<u8>,
    sorted: &'a mut SortedTree,
    database: &'a rocksdb::DB,
    batch: &'a mut WriteBatch,
    submodules: &'a BTreeMap<PathBuf, Url>,
}

impl PathVisitorHandler for TreeItemIndexerVisitor<'_> {
    fn visit(
        &mut self,
        entry: &gix::objs::tree::EntryRef<'_>,
        path: &BStr,
    ) -> gix::traverse::tree::visit::Action {
        let kind = match entry.mode.kind() {
            EntryKind::Blob | EntryKind::BlobExecutable | EntryKind::Link => TreeItemKind::File,
            EntryKind::Commit => {
                let Some(mut url) = self
                    .submodules
                    .get(&path.to_path_lossy().into_owned())
                    .cloned()
                else {
                    return gix::traverse::tree::visit::Action::Continue(true);
                };

                if matches!(url.scheme, Scheme::Git | Scheme::Ssh) {
                    url.scheme = Scheme::Https;
                }

                match entry.oid.as_bytes().try_into() {
                    Ok(oid) => TreeItemKind::Submodule(super::schema::tree::Submodule {
                        url: url.to_string(),
                        oid,
                    }),
                    Err(_) => return gix::traverse::tree::visit::Action::Continue(true),
                }
            }
            EntryKind::Tree => TreeItemKind::Tree,
        };

        // TODO: this could be more optimised doing a recursive DFS to not have to keep diving deep into self.sorted
        if !entry.mode.is_tree() {
            let mut tree = &mut *self.sorted;
            let mut offset = 0;
            for end in memchr::memchr_iter(b'/', path) {
                let path = &path[offset..end];
                offset = end + 1;

                tree = match tree
                    .0
                    .entry(TreeKey(path.to_string()))
                    .or_insert(SortedTreeItem::Directory(SortedTree::default()))
                {
                    SortedTreeItem::Directory(dir) => dir,
                    SortedTreeItem::File => panic!("a file is somehow not in a directory"),
                };
            }
            tree.0
                .insert(TreeKey(path[offset..].to_string()), SortedTreeItem::File);
        }

        TreeItem {
            mode: entry.mode.value(),
            kind,
        }
        .insert(
            &mut self.buffer,
            self.digest,
            path,
            self.database,
            self.batch,
        )
        .expect("failed to insert TreeItem");

        gix::traverse::tree::visit::Action::Continue(true)
    }
}

#[instrument(skip(db))]
fn update_repository_tags(scan_path: &Path, db: Arc<rocksdb::DB>, index_status: &IndexStatus) {
    let repos = match Repository::fetch_all(&db) {
        Ok(v) => v,
        Err(error) => {
            error!(%error, "Failed to read repository index to update tags, consider deleting database directory");
            return;
        }
    };
    index_status.begin_phase("tags", repos.len() as u64);

    for (relative_path, db_repository) in repos {
        let _repo_progress = RepositoryProgressGuard::new(index_status, &relative_path);
        let Some(git_repository) = open_repo(scan_path, &relative_path, db_repository.get(), &db)
        else {
            continue;
        };

        let submodules = match git_repository.submodules() {
            Ok(submodules) => submodules
                .into_iter()
                .flatten()
                .filter_map(|v| Some((v.name().to_path_lossy().to_path_buf(), v.url().ok()?)))
                .collect::<BTreeMap<_, _>>(),
            Err(error) => {
                error!(%error, "Failed to read submodules for {relative_path}");
                continue;
            }
        };

        if let Err(error) = tag_index_scan(
            &relative_path,
            db_repository.get(),
            db.clone(),
            &git_repository,
            &submodules,
        ) {
            error!(%error, "Failed to update tags for {relative_path}");
        }
    }
}

#[instrument(skip(db_repository, db, git_repository))]
fn tag_index_scan(
    relative_path: &str,
    db_repository: &ArchivedRepository,
    db: Arc<rocksdb::DB>,
    git_repository: &gix::Repository,
    submodules: &BTreeMap<PathBuf, Url>,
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
        tag_index_update(tag_name, git_repository, &tag_tree, submodules)?;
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
    submodules: &BTreeMap<PathBuf, Url>,
) -> Result<(), anyhow::Error> {
    let mut reference = git_repository
        .find_reference(tag_name)
        .context("Failed to read newly discovered tag")?;
    let is_lightweight = tag_ref_target_kind(&reference)? != Kind::Tag;
    let sort_time = tag_sort_time(&reference)?;
    let target_commit = tag_target_commit(&reference)?;

    let tree_id = if let Ok(tree) = reference.peel_to_tree() {
        let mut batch = WriteBatch::default();
        let tree_id = index_tree(
            &tag_tree.db,
            &mut batch,
            &tree,
            &mut Xxh3::new(),
            &mut HashMap::new(),
            submodules,
        )?;
        tag_tree.db.write_without_wal(batch)?;
        Some(tree_id)
    } else {
        None
    };

    match reference.peel_to_tag() {
        Ok(tag) => {
            info!("{}: Indexing newly discovered tag", tag_name);
            Tag::new(tag.tagger()?, sort_time, target_commit, tree_id)?
                .insert(tag_tree, tag_name)?;
        }
        Err(_) if is_lightweight => {
            info!("{}: Indexing newly discovered lightweight tag", tag_name);
            Tag::new(None, sort_time, target_commit, tree_id)?.insert(tag_tree, tag_name)?;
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

#[instrument(skip(scan_path, db_repository, db))]
fn open_repo<P: AsRef<Path> + Debug>(
    scan_path: &Path,
    relative_path: P,
    db_repository: &ArchivedRepository,
    db: &rocksdb::DB,
) -> Option<gix::Repository> {
    let path = scan_path.join(relative_path.as_ref());
    match gix::open_opts(&path, gix_open_options()) {
        Ok(mut v) => {
            v.object_cache_size(10 * 1024 * 1024);
            Some(v)
        }
        Err(_) if matches!(std::fs::exists(&path), Ok(false)) => {
            warn!("Repository gone from disk, removing from db");

            if let Err(error) = db_repository.delete(db, relative_path) {
                warn!(%error, "Failed to delete dangling index");
            }

            None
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
        match gix::open_opts(&dir, gix_open_options()) {
            Ok(_) => discovered_repos.push(dir),
            // gix classifies "not a git repository" as not-found.
            Err(error) if error.is_not_found() && repository_list.is_none() => {
                discover_repositories(&dir, None, discovered_repos);
            }

            Err(error) if error.is_not_found() => {
                warn!(
                    %error,
                    "Repository list points to directory which isn't a Git repository: {}",
                    dir.display()
                );
            }
            Err(error) => {
                warn!(%error, "Failed to open repository {} for indexing", dir.display());
            }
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
