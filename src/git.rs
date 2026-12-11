use anyhow::{Context, Result, anyhow};
use axum::response::IntoResponse;
use bytes::{BufMut, Bytes, BytesMut, buf::Writer};
use comrak::{Options, options::Plugins};
use flate2::write::GzEncoder;
use gix::{
    ObjectId, ThreadSafeRepository,
    actor::SignatureRef,
    bstr::{BStr, BString, ByteSlice, ByteVec},
    diff::blob::{
        InternedInput, UnifiedDiff, diff_with_slider_heuristics,
        platform::prepare_diff::Operation,
        unified_diff::{ConsumeHunk, ContextSize, DiffLineKind, HunkHeader},
    },
    object::Kind,
    objs::{
        CommitRef, TagRef,
        tree::{EntryKind, EntryRef},
    },
    prelude::TreeEntryRefExt,
    traverse::tree::visit::Action,
    url::Scheme,
};
use itertools::Either;
use linkify::{LinkFinder, LinkKind};
use moka::future::Cache;
use std::{
    borrow::Cow,
    collections::VecDeque,
    ffi::OsStr,
    fmt::{self, Arguments, Write},
    io::{self, ErrorKind},
    iter::Copied,
    path::{Component, Path, PathBuf},
    str::FromStr,
    sync::Arc,
    time::Duration,
};
use tar::Builder;
use time::{OffsetDateTime, UtcOffset};
use tracing::{error, instrument, warn};
use tree_sitter_highlight::HighlightConfiguration;
use yoke::{Yoke, Yokeable};


use crate::{
    methods::{filters::DisplayHexBuffer, repo::DEFAULT_BRANCHES},
    syntax_highlight::{
        ComrakHighlightAdapter, FileIdentifier, fetch_highlighter_config, format_file,
        format_file_inner,
    },
};

/// Escape essential html
fn escape(text: &str, dest: &mut Vec<u8>) {
    for c in text.bytes() {
        match c {
            b'&' => dest.extend_from_slice(b"&amp;"),
            b'<' => dest.extend_from_slice(b"&lt;"),
            b'>' => dest.extend_from_slice(b"&gt;"),
            b'"' => dest.extend_from_slice(b"&quot;"),
            b'\'' => dest.extend_from_slice(b"&#39;"),
            _ => dest.push(c),
        }
    }
}

/// The schemes of the URLs that `linkify` makes clickable. A link with another scheme, such as
/// `javascript:`, could run script when someone clicks it.
const LINK_SCHEMES: [&str; 5] = ["http", "https", "ftp", "git", "ssh"];

/// Returns whether the scheme of `url` is one of `LINK_SCHEMES`.
fn has_link_scheme(url: &str) -> bool {
    let Some((scheme, _)) = url.split_once(':') else {
        return false;
    };
    LINK_SCHEMES.iter().any(|s| s.eq_ignore_ascii_case(scheme))
}

/// Returns `text` as HTML, in which each URL with one of `LINK_SCHEMES` is a link.
pub fn linkify(text: &BStr) -> BString {
    let mut link_finder = LinkFinder::new();
    link_finder.url_must_have_scheme(true);

    let mut bytes = Vec::new();
    for span in link_finder.spans(&text.to_string()) {
        match span.kind() {
            Some(LinkKind::Url) if has_link_scheme(span.as_str()) => {
                bytes.extend_from_slice(b"<a href=\"");
                escape(span.as_str(), &mut bytes);
                bytes.extend_from_slice(b"\" target=\"_blank\">");
                escape(span.as_str(), &mut bytes);
                bytes.extend_from_slice(b"</a>");
            },
            _ => {
                escape(span.as_str(), &mut bytes);
            }
        }
    }
    bytes.into()
}

type ReadmeCacheKey = (PathBuf, Option<Arc<str>>);

pub struct Git {
    commits: Cache<(ObjectId, bool), Arc<Commit>, hashbrown::DefaultHashBuilder>,
    readme_cache:
        Cache<ReadmeCacheKey, Option<(ReadmeFormat, Arc<str>)>, hashbrown::DefaultHashBuilder>,
    open_repositories: Cache<PathBuf, ThreadSafeRepository, hashbrown::DefaultHashBuilder>,
}

impl Git {
    #[instrument]
    pub fn new() -> Self {
        Self {
            commits: Cache::builder()
                .time_to_live(Duration::from_secs(30))
                .max_capacity(100)
                .build_with_hasher(hashbrown::DefaultHashBuilder::default()),
            readme_cache: Cache::builder()
                .time_to_live(Duration::from_secs(30))
                .max_capacity(100)
                .build_with_hasher(hashbrown::DefaultHashBuilder::default()),
            open_repositories: Cache::builder()
                .time_to_idle(Duration::from_secs(120))
                .max_capacity(100)
                .build_with_hasher(hashbrown::DefaultHashBuilder::default()),
        }
    }
}

impl Git {
    #[instrument(skip(self))]
    pub async fn repo(
        self: Arc<Self>,
        repo_path: PathBuf,
        branch: Option<Arc<str>>,
    ) -> Result<Arc<OpenRepository>> {
        let repo = repo_path.clone();
        let repo = self
            .open_repositories
            .try_get_with_by_ref(&repo_path, async move {
                tokio::task::spawn_blocking(move || {
                    ThreadSafeRepository::open_opts(
                        &repo,
                        gix::open::Options::isolated().open_path_as_is(true),
                    )
                })
                .await
                .context("Failed to join Tokio task")
                .map_err(|e| std::io::Error::new(ErrorKind::Other, e))?
                .map_err(|err| {
                    error!("{}", err);
                    std::io::Error::new(ErrorKind::Other, "Failed to open repository")
                })
            })
            .await?;

        Ok(Arc::new(OpenRepository {
            git: self,
            cache_key: repo_path,
            repo,
            branch,
        }))
    }
}

/// A submodule, as a directory lists it.
#[derive(Debug, PartialEq, Eq)]
pub struct Submodule {
    /// The URL that the root directory's `.gitmodules` gives for the submodule. For a git or SSH
    /// URL, this is instead the HTTPS URL with the same host and path, which is a guess at where
    /// a web page for the submodule is. `None` if `.gitmodules` doesn't give a URL that is safe
    /// to link to.
    pub url: Option<String>,
    /// The commit of the submodule's repository that the directory pins.
    pub oid: ObjectId,
}

/// What an entry of a directory is.
#[derive(Debug, PartialEq, Eq)]
pub enum TreeEntryKind {
    Directory,
    /// A regular file, an executable file, or a symbolic link.
    File,
    Submodule(Submodule),
}

/// An entry of a directory.
#[derive(Debug, PartialEq, Eq)]
pub struct TreeEntry {
    /// The entry's name within its directory.
    pub name: String,
    /// The entry's mode as git stores it, for example `0o100644`.
    pub mode: u16,
    pub kind: TreeEntryKind,
}

/// The directories that a path passes through, from a root directory down.
#[derive(Debug)]
pub struct TreePath {
    /// The entries of the root directory, then the entries of each directory that the path names,
    /// from the outermost inwards. Each directory's entries are in git's order. Never empty.
    pub levels: Vec<Vec<TreeEntry>>,
    /// Whether the path ends at a file. If it doesn't, the path ends at the directory whose
    /// entries are last in `levels`.
    pub is_file: bool,
}

/// Returns the URL to link a submodule to, or `None` if `modules` doesn't give the submodule a
/// URL that is safe to link to.
///
/// `modules` is a parsed `.gitmodules`, and `path` is the submodule's path from the directory
/// that holds that `.gitmodules`.
fn submodule_url(modules: &gix::submodule::File, path: &BStr) -> Option<String> {
    let name = modules.name_by_path(path).ok()??;
    let mut url = modules.url(name).ok()?;
    if matches!(url.scheme, Scheme::Git | Scheme::Ssh) {
        // The user and the port are those of the other protocol, and the path of an
        // scp-like `host:path` URL lacks the slash that separates it from the host.
        url.scheme = Scheme::Https;
        url.user = None;
        url.password = None;
        url.port = None;
        if !url.path.starts_with(b"/") {
            url.path.insert(0, b'/');
        }
    }

    let url = url.to_string();
    has_link_scheme(&url).then_some(url)
}

/// Returns the entries of the directory `tree`, in git's order.
///
/// `directory` is the path of `tree` from the root directory, with a `/` after each component, so
/// it is empty for the root directory itself. `modules` is the root directory's `.gitmodules`, if
/// it has a valid one; it gives the submodules their URLs.
fn tree_entries(
    tree: &gix::Tree<'_>,
    directory: &BStr,
    modules: Option<&gix::submodule::File>,
) -> Result<Vec<TreeEntry>> {
    let mut entries = Vec::new();

    for entry in tree.iter() {
        let entry = entry?;
        let kind = match entry.mode().kind() {
            EntryKind::Tree => TreeEntryKind::Directory,
            EntryKind::Blob | EntryKind::BlobExecutable | EntryKind::Link => TreeEntryKind::File,
            EntryKind::Commit => {
                let mut url = None;
                if let Some(modules) = modules {
                    let mut path = directory.to_owned();
                    path.push_str(entry.filename());
                    url = submodule_url(modules, path.as_ref());
                }

                TreeEntryKind::Submodule(Submodule {
                    url,
                    oid: entry.object_id(),
                })
            }
        };

        entries.push(TreeEntry {
            name: entry.filename().to_string(),
            mode: entry.mode().value(),
            kind,
        });
    }

    Ok(entries)
}

/// Follows `path` down from the directory `root`, and lists each directory on the way.
///
/// `path` is relative to `root`, and the empty path is `root` itself. Returns `None` if `path`
/// doesn't lead to a file or to a directory in this repository (a submodule's directory isn't).
fn tree_path(root: gix::Tree<'_>, path: &Path) -> Result<Option<TreePath>> {
    let repo = root.repo();

    let mut modules = None;
    if let Some(entry) = root.find_entry(".gitmodules") {
        // A .gitmodules that is unreadable or invalid only costs the submodules their links.
        if let Ok(blob) = entry.object() {
            let config = gix::config::File::default();
            modules = gix::submodule::File::from_bytes(&blob.data, None, &config).ok();
        }
    }

    let mut tree = root;
    let mut directory = BString::default();
    let mut levels = vec![tree_entries(&tree, directory.as_ref(), modules.as_ref())?];
    let mut is_file = false;

    for component in path.components() {
        let Component::Normal(name) = component else {
            return Ok(None);
        };
        if is_file {
            return Ok(None);
        }

        let name = name.as_encoded_bytes();
        let Some(entry) = tree.find_entry(name) else {
            return Ok(None);
        };
        let kind = entry.mode().kind();
        let oid = entry.object_id();

        match kind {
            EntryKind::Tree => {
                tree = repo.find_tree(oid)?;
                directory.push_str(name);
                directory.push(b'/');
                levels.push(tree_entries(&tree, directory.as_ref(), modules.as_ref())?);
            }
            EntryKind::Blob | EntryKind::BlobExecutable | EntryKind::Link => is_file = true,
            EntryKind::Commit => return Ok(None),
        }
    }

    Ok(Some(TreePath { levels, is_file }))
}

pub struct OpenRepository {
    git: Arc<Git>,
    cache_key: PathBuf,
    repo: ThreadSafeRepository,
    branch: Option<Arc<str>>,
}

impl OpenRepository {
    /// Returns the tree in `repo` (this repository) that has the id `tree_id`. Without a
    /// `tree_id`, returns the tree of the reference that this repository was opened with, or the
    /// tree of the default branch if it was opened without a reference.
    ///
    /// These pick the same reference as the log page does: a branch comes before a tag of the
    /// same name, and the default branch is the first that exists of HEAD and `DEFAULT_BRANCHES`.
    fn root_tree<'repo>(
        &self,
        repo: &'repo gix::Repository,
        tree_id: Option<ObjectId>,
    ) -> Result<gix::Tree<'repo>> {
        if let Some(tree_id) = tree_id {
            return repo
                .find_tree(tree_id)
                .context("Couldn't find tree with given id");
        }

        if let Some(branch) = &self.branch {
            let mut reference = match repo.try_find_reference(&format!("refs/heads/{branch}"))? {
                Some(reference) => reference,
                None => repo.find_reference(branch.as_ref())?,
            };
            return reference
                .peel_to_tree()
                .context("Couldn't find tree for reference");
        }

        // The HEAD of a bare repository can name a branch that doesn't exist.
        for name in ["HEAD"].into_iter().chain(DEFAULT_BRANCHES) {
            if let Some(mut reference) = repo.try_find_reference(name)? {
                if let Ok(tree) = reference.peel_to_tree() {
                    return Ok(tree);
                }
            }
        }
        anyhow::bail!("Couldn't find the tree of a default branch")
    }

    /// Follows `path` down from a root directory, and lists each directory on the way.
    ///
    /// The root directory is the tree with the hex id `tree_id`, or the one that `root_tree`
    /// returns without an id. `path` is relative to the root directory, and `None` is the root
    /// directory itself. Returns `None` if `path` doesn't lead to a file or to a directory.
    pub async fn tree_path(
        self: Arc<Self>,
        path: Option<PathBuf>,
        tree_id: Option<&str>,
    ) -> Result<Option<TreePath>> {
        let tree_id = tree_id
            .map(ObjectId::from_str)
            .transpose()
            .context("Failed to parse tree hash")?;

        tokio::task::spawn_blocking(move || {
            let repo = self.repo.to_thread_local();
            let root = self.root_tree(&repo, tree_id)?;
            tree_path(root, path.as_deref().unwrap_or(Path::new("")))
        })
        .await
        .context("Failed to join Tokio task")?
    }

    #[allow(clippy::too_many_lines)]
    pub async fn path(
        self: Arc<Self>,
        path: Option<PathBuf>,
        tree_id: Option<&str>,
        formatted: bool,
    ) -> Result<FileWithContent> {
        let tree_id = tree_id
            .map(ObjectId::from_str)
            .transpose()
            .context("Failed to parse tree hash")?;

        tokio::task::spawn_blocking(move || {
            let repo = self.repo.to_thread_local();
            let mut tree = self.root_tree(&repo, tree_id)?;

            if let Some(path) = path.as_ref() {
                let item = tree
                    .peel_to_entry_by_path(path)?
                    .context("Path doesn't exist in tree")?;
                let object = item.object().context("Path in tree isn't an object")?;

                match object.kind {
                    Kind::Blob => {
                        let mut blob = object.into_blob();

                        let content = match (formatted, simdutf8::basic::from_utf8(&blob.data)) {
                            (true, Err(_)) => Content::Binary(vec![]),
                            (true, Ok(data)) => Content::Text(Cow::Owned(format_file(
                                data,
                                FileIdentifier::Path(path.as_path()),
                            )?)),
                            (false, Err(_)) => Content::Binary(blob.take_data()),
                            (false, Ok(_data)) => Content::Text(Cow::Owned(unsafe {
                                String::from_utf8_unchecked(blob.take_data())
                            })),
                        };

                        return Ok(FileWithContent { content });
                    }
                    _ => anyhow::bail!("bad object of type {:?}", object.kind),
                }
            }

            anyhow::bail!("bad object");
        })
        .await
        .context("Failed to join Tokio task")?
    }

    #[instrument(skip(self))]
    pub async fn tag_info(self: Arc<Self>) -> Result<Yoke<DetailedTag<'static>, Vec<u8>>> {
        tokio::task::spawn_blocking(move || {
            let tag_name = self.branch.clone().context("no tag given")?;
            let repo = self.repo.to_thread_local();
            let ref_name = format!("refs/tags/{tag_name}");

            let tag = match repo
                .find_reference(&ref_name)
                .context("Given tag does not exist in repository")?
                .peel_to_tag()
            {
                Ok(tag) => tag.detach().data,
                Err(error) => lightweight_tag_object_data(&repo, &ref_name, &tag_name)
                    .with_context(|| {
                        format!("Couldn't get to a tag from the given reference: {error}")
                    })?,
            };

            let object_hash = repo.object_hash();
            Yoke::try_attach_to_cart(tag, move |tag| {
                let tag = TagRef::from_bytes(tag, object_hash)?;

                let tagged_object = match tag.target_kind {
                    Kind::Commit => Some(TaggedObject::Commit(tag.target)),
                    Kind::Tree => Some(TaggedObject::Tree(tag.target)),
                    _ => None,
                };

                Ok::<_, anyhow::Error>(DetailedTag {
                    name: tag_name,
                    tagger: tag.tagger()?.map(TryInto::try_into).transpose()?,
                    tagged_object,
                    message: tag.message,
                })
            })
        })
        .await
        .context("Failed to join Tokio task")?
    }

    #[instrument(skip(self))]
    pub async fn readme(
        self: Arc<Self>,
    ) -> Result<Option<(ReadmeFormat, Arc<str>)>, Arc<anyhow::Error>> {
        const README_FILES: &[&str] = &["README.md", "README", "README.txt", "ReadMe.md"];

        let git = self.git.clone();

        git.readme_cache
            .try_get_with((self.cache_key.clone(), self.branch.clone()), async move {
                tokio::task::spawn_blocking(move || {
                    let repo = self.repo.to_thread_local();

                    let mut head = if let Some(reference) = &self.branch {
                        repo.find_reference(reference.as_ref())?
                    } else {
                        repo.find_reference("HEAD")
                            .context("Couldn't find HEAD of repository")?
                    };

                    let commit = head.peel_to_commit().context(
                        "Couldn't find the commit that the HEAD of the repository refers to",
                    )?;
                    let mut tree = commit
                        .tree()
                        .context("Couldn't get the tree that the HEAD refers to")?;

                    for name in README_FILES {
                        let Some(tree_entry) = tree.peel_to_entry_by_path(name)? else {
                            continue;
                        };

                        let Some(blob) = tree_entry
                            .object()
                            .ok()
                            .and_then(|v| v.try_into_blob().ok())
                        else {
                            continue;
                        };

                        let Ok(content) = simdutf8::basic::from_utf8(&blob.data) else {
                            continue;
                        };

                        if Path::new(name).extension().and_then(OsStr::to_str) == Some("md") {
                            let value = parse_and_transform_markdown(content);
                            return Ok(Some((ReadmeFormat::Markdown, Arc::from(value))));
                        }

                        return Ok(Some((ReadmeFormat::Plaintext, Arc::from(content))));
                    }

                    Ok(None)
                })
                .await
                .context("Failed to join Tokio task")?
            })
            .await
    }

    pub async fn default_branch(self: Arc<Self>) -> Result<Option<String>> {
        tokio::task::spawn_blocking(move || {
            let repo = self.repo.to_thread_local();
            let head = repo.head().context("Couldn't find HEAD of repository")?;
            Ok(head.referent_name().map(|v| v.shorten().to_string()))
        })
        .await
        .context("Failed to join Tokio task")?
    }

    #[instrument(skip(self))]
    pub async fn latest_commit(self: Arc<Self>, highlighted: bool) -> Result<Commit> {
        tokio::task::spawn_blocking(move || {
            let repo = self.repo.to_thread_local();

            let mut head = if let Some(reference) = &self.branch {
                repo.find_reference(reference.as_ref())?
            } else {
                repo.find_reference("HEAD")
                    .context("Couldn't find HEAD of repository")?
            };

            let commit = head
                .peel_to_commit()
                .context("Couldn't find commit HEAD of repository refers to")?;
            let (diff_output, diff_stats) = fetch_diff_and_stats(&repo, &commit, highlighted)?;

            let oid = take_oid(commit.id)?;
            let object_hash = commit.id.kind();
            let inner = Yoke::try_attach_to_cart(commit.detach().data, |commit| {
                CommitInner::new(CommitRef::from_bytes(commit, object_hash)?, oid)
            })?;

            Ok(Commit {
                inner,
                diff_stats,
                diff: diff_output,
            })
        })
        .await
        .context("Failed to join Tokio task")?
    }

    #[instrument(skip_all)]
    pub async fn archive(
        self: Arc<Self>,
        res: tokio::sync::mpsc::Sender<Result<Bytes, anyhow::Error>>,
        cont: tokio::sync::oneshot::Sender<()>,
        commit: Option<&str>,
    ) -> Result<(), anyhow::Error> {
        let commit = commit
            .map(ObjectId::from_str)
            .transpose()
            .context("failed to build oid")?;

        tokio::task::spawn_blocking(move || {
            let repo = self.repo.to_thread_local();

            let tree = if let Some(commit) = commit {
                repo.find_commit(commit)?.tree()?
            } else if let Some(reference) = &self.branch {
                repo.find_reference(reference.as_ref())?.peel_to_tree()?
            } else {
                repo.find_reference("HEAD")
                    .context("Couldn't find HEAD of repository")?
                    .peel_to_tree()?
            };

            // tell the web server it can send response headers to the requester
            if cont.send(()).is_err() {
                return Err(anyhow!("requester gone"));
            }

            let buffer = BytesMut::with_capacity(BUFFER_CAP + 1024);
            let mut visitor = PathVisitor::new(ArchivalVisitor {
                repository: &repo,
                res,
                archive: Builder::new(GzEncoder::new(buffer.writer(), flate2::Compression::fast())),
            });

            tree.traverse().breadthfirst(&mut visitor)?;

            let visitor = visitor.into_inner();

            visitor.res.blocking_send(Ok(visitor
                .archive
                .into_inner()?
                .finish()?
                .into_inner()
                .freeze()))?;

            Ok::<_, anyhow::Error>(())
        })
        .await??;

        Ok(())
    }

    #[instrument(skip(self))]
    pub async fn commit(
        self: Arc<Self>,
        commit: &str,
        highlighted: bool,
    ) -> Result<Arc<Commit>, Arc<anyhow::Error>> {
        let is_full_hash = commit.len() == gix::hash::Kind::Sha1.len_in_hex();
        let commit = commit.to_string();

        let git = self.git.clone();

        let commit_id = {
            let self_clone = self.clone();
            tokio::task::spawn_blocking(move || {
                let repo = self_clone.repo.to_thread_local();
                resolve_commit_id(&repo, &commit, is_full_hash)
            })
            .await
            .context("Failed to join Tokio task")?
            .map_err(Arc::new)?
        };

        git.commits
            .try_get_with((commit_id, highlighted), async move {
                tokio::task::spawn_blocking(move || {
                    let repo = self.repo.to_thread_local();

                    let commit = repo.find_commit(commit_id)?;

                    let (diff_output, diff_stats) =
                        fetch_diff_and_stats(&repo, &commit, highlighted)?;

                    let oid = take_oid(commit.id)?;
                    let object_hash = commit.id.kind();

                    let inner = Yoke::try_attach_to_cart(commit.detach().data, |commit| {
                        CommitInner::new(CommitRef::from_bytes(commit, object_hash)?, oid)
                    })?;

                    Ok(Arc::new(Commit {
                        inner,
                        diff_stats,
                        diff: diff_output,
                    }))
                })
                .await
                .context("Failed to join Tokio task")?
            })
            .await
    }
}

fn lightweight_tag_object_data(
    repo: &gix::Repository,
    reference_name: &str,
    tag_name: &str,
) -> Result<Vec<u8>> {
    let mut reference = repo
        .find_reference(reference_name)
        .context("Failed to reopen tag reference")?;
    let target = reference
        .follow_to_object()
        .context("Failed to resolve lightweight tag target")?;
    let target_kind = target.header()?.kind();

    if target_kind == Kind::Tag {
        anyhow::bail!("reference resolves to an annotated tag object");
    }

    Ok(format!("object {target}\ntype {target_kind}\ntag {tag_name}\n\n").into_bytes())
}

fn resolve_commit_id(
    repo: &gix::Repository,
    commit: &str,
    is_full_hash: bool,
) -> Result<ObjectId> {
    if is_full_hash {
        return ObjectId::from_str(commit).context("Invalid commit hash");
    }

    anyhow::ensure!(
        commit.len() >= 6,
        "Commit hashes must be at least 6 characters long"
    );

    let prefix = gix::hash::Prefix::from_hex(commit).context("Invalid commit hash")?;

    match repo.objects.lookup_prefix(prefix, None) {
        Ok(Some(Ok(oid))) => Ok(oid),
        Ok(Some(Err(()))) => Err(anyhow!(
            "Commit hash '{commit}' is ambiguous, please specify more characters"
        )),
        Ok(None) => Err(anyhow!("Couldn't find commit with hash '{commit}'")),
        Err(err) => Err(anyhow!("Failed to resolve commit hash '{commit}': {err}")),
    }
}

fn take_oid(v: ObjectId) -> Result<[u8; 20]> {
    v.as_slice()
        .try_into()
        .map_err(|_| anyhow!("SHA-256 object IDs are not yet supported"))
}

const BUFFER_CAP: usize = 512 * 1024;

pub trait PathVisitorHandler {
    fn visit(&mut self, entry: &EntryRef<'_>, path: &BStr) -> Action;
}

struct ArchivalVisitor<'a> {
    repository: &'a gix::Repository,
    res: tokio::sync::mpsc::Sender<Result<Bytes, anyhow::Error>>,
    archive: Builder<GzEncoder<Writer<BytesMut>>>,
}

impl PathVisitorHandler for ArchivalVisitor<'_> {
    fn visit(&mut self, entry: &EntryRef<'_>, path: &BStr) -> Action {
        let entry = entry.attach(self.repository);

        let Ok(object) = entry.object() else {
            return Action::Continue(true);
        };

        if object.kind != Kind::Blob {
            return Action::Continue(true);
        }

        let blob = object.into_blob();

        let mut header = tar::Header::new_gnu();
        if let Err(error) = header.set_path(path.to_path_lossy()) {
            warn!(%error, "Attempted to write invalid path to archive");
            return Action::Continue(true);
        }
        header.set_size(blob.data.len() as u64);
        #[allow(clippy::cast_sign_loss)]
        header.set_mode(entry.mode().value().into());
        header.set_cksum();

        if let Err(error) = self.archive.append(&header, blob.data.as_slice()) {
            warn!(%error, "Failed to append to archive");
            return Action::Break(());
        }

        if self.archive.get_ref().get_ref().get_ref().len() >= BUFFER_CAP {
            let b = self.archive.get_mut().get_mut().get_mut().split().freeze();

            if self.res.blocking_send(Ok(b)).is_err() {
                return Action::Break(());
            }
        }

        Action::Continue(true)
    }
}

pub struct PathVisitor<T> {
    path_deque: VecDeque<BString>,
    path: BString,
    inner: T,
}

impl<T> PathVisitor<T> {
    pub fn new(inner: T) -> Self {
        Self {
            path_deque: VecDeque::new(),
            path: BString::default(),
            inner,
        }
    }

    pub fn into_inner(self) -> T {
        self.inner
    }

    fn pop_element(&mut self) {
        if let Some(pos) = memchr::memrchr(b'/', &self.path) {
            self.path.resize(pos, 0);
        } else {
            self.path.clear();
        }
    }

    fn push_element(&mut self, name: &BStr) {
        if name.is_empty() {
            return;
        }
        if !self.path.is_empty() {
            self.path.push(b'/');
        }
        self.path.push_str(name);
    }
}

impl<T: PathVisitorHandler> gix::traverse::tree::Visit for PathVisitor<T> {
    fn pop_front_tracked_path_and_set_current(&mut self) {
        self.path = self
            .path_deque
            .pop_front()
            .expect("every call is matched with push_tracked_path_component");
    }

    fn pop_back_tracked_path_and_set_current(&mut self) {
        self.path = self.path_deque.pop_back().unwrap_or_default();
    }

    fn push_back_tracked_path_component(&mut self, component: &BStr) {
        self.push_element(component);
        self.path_deque.push_back(self.path.clone());
    }

    fn push_path_component(&mut self, component: &BStr) {
        self.push_element(component);
    }

    fn pop_path_component(&mut self) {
        self.pop_element();
    }

    fn visit_tree(&mut self, entry: &EntryRef<'_>) -> Action {
        self.inner.visit(entry, self.path.as_ref())
    }

    fn visit_nontree(&mut self, entry: &EntryRef<'_>) -> Action {
        self.inner.visit(entry, self.path.as_ref())
    }
}

fn parse_and_transform_markdown(s: &str) -> String {
    let mut plugins = Plugins::default();

    plugins.render.codefence_syntax_highlighter = Some(&ComrakHighlightAdapter);

    // enable gfm extensions
    // https://github.github.com/gfm/
    let mut options = Options::default();
    options.extension.autolink = true;
    options.extension.footnotes = true;
    options.extension.strikethrough = true;
    options.extension.table = true;
    options.extension.tasklist = true;

    comrak::markdown_to_html_with_plugins(s, &options, &plugins)
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ReadmeFormat {
    Markdown,
    Plaintext,
}

#[derive(Debug)]
#[allow(unused)]
pub struct FileWithContent {
    pub content: Content,
}

#[derive(Debug)]
pub enum Content {
    Text(Cow<'static, str>),
    Binary(Vec<u8>),
}

impl IntoResponse for Content {
    fn into_response(self) -> axum::response::Response {
        use axum::http;

        match self {
            Self::Text(t) => {
                let headers = [(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("text/plain; charset=UTF-8"),
                )];

                (headers, t).into_response()
            }
            Self::Binary(b) => {
                let headers = [(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/octet-stream"),
                )];

                (headers, b).into_response()
            }
        }
    }
}

#[derive(Debug)]
pub enum TaggedObject<'a> {
    Commit(&'a BStr),
    Tree(&'a BStr),
}

#[derive(Debug, Yokeable)]
pub struct DetailedTag<'a> {
    pub name: Arc<str>,
    pub tagger: Option<CommitUser<'a>>,
    pub message: &'a BStr,
    pub tagged_object: Option<TaggedObject<'a>>,
}

#[derive(Debug)]
pub struct CommitUser<'a> {
    name: &'a BStr,
    email: &'a BStr,
    time: (i64, i32),
}

impl<'a> TryFrom<SignatureRef<'a>> for CommitUser<'a> {
    type Error = anyhow::Error;

    fn try_from(v: SignatureRef<'a>) -> Result<Self> {
        Ok(CommitUser {
            name: v.name,
            email: v.email,
            time: (v.time()?.seconds, v.time()?.offset),
            // time: OffsetDateTime::from_unix_timestamp(v.time.seconds)?
            //     .to_offset(UtcOffset::from_whole_seconds(v.time.offset)?),
        })
    }
}

impl CommitUser<'_> {
    pub fn name(&self) -> &BStr {
        self.name
    }

    pub fn email(&self) -> &BStr {
        self.email
    }

    pub fn time(&self) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(self.time.0)
            .unwrap()
            .to_offset(UtcOffset::from_whole_seconds(self.time.1).unwrap())
    }
}

#[derive(Debug)]
pub struct Commit {
    inner: yoke::Yoke<CommitInner<'static>, Vec<u8>>,
    pub diff_stats: String,
    pub diff: String,
}

impl Commit {
    pub fn get(&self) -> &CommitInner<'_> {
        self.inner.get()
    }
}

#[derive(Debug, Yokeable)]
pub struct CommitInner<'a> {
    author: CommitUser<'a>,
    committer: CommitUser<'a>,
    oid: [u8; 20],
    tree: &'a BStr,
    parents: SmallVec<&'a BStr>,
    summary: Cow<'a, BStr>,
    body: &'a BStr,
}

#[derive(Debug)]
enum SmallVec<T> {
    None,
    One(T),
    Many(Vec<T>),
}

impl<T: Copy> SmallVec<T> {
    #[allow(clippy::type_complexity)]
    fn iter(
        &self,
    ) -> Either<std::iter::Empty<T>, Either<std::iter::Once<T>, Copied<std::slice::Iter<T>>>> {
        match self {
            Self::None => Either::Left(std::iter::empty()),
            Self::One(v) => Either::Right(Either::Left(std::iter::once(*v))),
            Self::Many(v) => Either::Right(Either::Right(v.iter().copied())),
        }
    }
}

impl<'a> CommitInner<'a> {
    pub fn new(commit: gix::worktree::object::CommitRef<'a>, oid: [u8; 20]) -> Result<Self> {
        let message = commit.message();
        Ok(CommitInner {
            author: CommitUser::try_from(commit.author()?)?,
            committer: CommitUser::try_from(commit.committer()?)?,
            oid,
            tree: commit.tree,
            parents: commit.parents.into_inner().map_or_else(
                |inner| {
                    if inner.is_empty() {
                        SmallVec::None
                    } else {
                        SmallVec::Many(inner.into_vec())
                    }
                },
                |[v]| SmallVec::One(v),
            ),

            summary: message.summary(),
            body: message.body.unwrap_or_else(|| BStr::new("")),
        })
    }
}

impl CommitInner<'_> {
    pub fn author(&self) -> &CommitUser<'_> {
        &self.author
    }

    pub fn committer(&self) -> &CommitUser<'_> {
        &self.committer
    }

    pub fn oid(&self) -> DisplayHexBuffer<20> {
        let mut buf = const_hex::Buffer::new();
        buf.format(&self.oid);
        DisplayHexBuffer(buf)
    }

    pub fn tree(&self) -> &BStr {
        self.tree
    }

    pub fn parents(&self) -> impl Iterator<Item = &BStr> {
        self.parents.iter()
    }

    pub fn summary(&self) -> &BStr {
        &self.summary
    }

    pub fn body(&self) -> &BStr {
        self.body
    }

    pub fn body_html_links(&self) -> BString {
        linkify(self.body)
    }
}

#[instrument(skip(repo, commit))]
fn fetch_diff_and_stats(
    repo: &gix::Repository,
    commit: &gix::Commit<'_>,
    highlight: bool,
) -> Result<(String, String)> {
    const WIDTH: usize = 80;

    let current_tree = commit.tree().context("Couldn't get tree for the commit")?;
    let parent_tree = commit
        .ancestors()
        .first_parent_only()
        .all()?
        .nth(1)
        .transpose()?
        .map(|v| v.object())
        .transpose()?
        .map(|v| v.tree())
        .transpose()?
        .unwrap_or_else(|| repo.empty_tree());

    let mut diffs = Vec::new();
    let mut diff_output = String::new();

    let mut resource_cache = repo.diff_resource_cache_for_tree_diff()?;

    let mut changes = parent_tree.changes()?;
    changes.options(|opts| {
        opts.track_path().track_rewrites(None);
    });
    changes.for_each_to_obtain_tree_with_cache(
        &current_tree,
        &mut repo.diff_resource_cache_for_tree_diff()?,
        |change| {
            let action = if highlight {
                DiffBuilder {
                    output: &mut diff_output,
                    object_hash: repo.object_hash(),
                    resource_cache: &mut resource_cache,
                    diffs: &mut diffs,
                    formatter: SyntaxHighlightedDiffFormatter::new(
                        change.location().to_path().unwrap(),
                    ),
                }
                .handle(change)
            } else {
                DiffBuilder {
                    output: &mut diff_output,
                    object_hash: repo.object_hash(),
                    resource_cache: &mut resource_cache,
                    diffs: &mut diffs,
                    formatter: PlainDiffFormatter,
                }
                .handle(change)
            };
            action.map_err(|error| gix::Error::from_boxed(error.into()))
        },
    )?;

    let (max_file_name_length, max_change_length, files_changed, insertions, deletions) =
        diffs.iter().fold(
            (0, 0, 0, 0, 0),
            |(max_file_name_length, max_change_length, files_changed, insertions, deletions),
             stats| {
                (
                    max_file_name_length.max(stats.path.len()),
                    max_change_length
                        .max(((stats.insertions + stats.deletions + 1).ilog10() + 1) as usize),
                    files_changed + 1,
                    insertions + stats.insertions,
                    deletions + stats.deletions,
                )
            },
        );

    let mut diff_stats = String::new();

    let total_changes = insertions + deletions;

    for diff in &diffs {
        let local_changes = diff.insertions + diff.deletions;
        let width = WIDTH.min(local_changes);

        // Calculate proportions of `+` and `-` within the total width.
        // A change with no insertions or deletions (e.g. a mode-only change)
        // makes the total 0, in which case both widths are 0.
        let addition_width = (width * diff.insertions).checked_div(total_changes).unwrap_or(0);
        let deletion_width = (width * diff.deletions).checked_div(total_changes).unwrap_or(0);
        let remaining_width = width - (addition_width + deletion_width);
        let adjusted_addition_width = addition_width + remaining_width.min(diff.insertions);
        let adjusted_deletion_width =
            deletion_width + (remaining_width - remaining_width.min(diff.insertions));

        // Generate the string representation
        let plus_str = "+".repeat(adjusted_addition_width);
        let minus_str = "-".repeat(adjusted_deletion_width);

        let file = diff.path.as_str();
        writeln!(diff_stats, " {file:max_file_name_length$} | {local_changes:max_change_length$} {plus_str}{minus_str}").unwrap();
    }

    for (i, (singular_desc, plural_desc, amount)) in [
        ("file changed", "files changed", files_changed),
        ("insertion(+)", "insertions(+)", insertions),
        ("deletion(-)", "deletions(-)", deletions),
    ]
    .into_iter()
    .enumerate()
    {
        if amount == 0 {
            continue;
        }

        let prefix = if i == 0 { "" } else { "," };

        let desc = if amount == 1 {
            singular_desc
        } else {
            plural_desc
        };

        write!(diff_stats, "{prefix} {amount} {desc}")?;
    }

    // TODO: emit 'create mode 100644 pure-black-background-f82588d3.jpg' here

    writeln!(diff_stats)?;

    Ok((diff_output, diff_stats))
}

#[derive(Default, Debug)]
struct FileDiff {
    path: String,
    insertions: usize,
    deletions: usize,
}

/// Writes a diff to a `String`, as plain text or as HTML.
///
/// Every text argument is plain text, and file paths in it come from the repository, so an HTML
/// formatter must escape them.
trait DiffFormatter {
    /// Writes one line of a file's header (e.g. `--- a/src/main.rs`) to `output`.
    fn file_header(&self, output: &mut String, data: fmt::Arguments<'_>);

    /// Writes a notice that the binary files `left` and `right` (paths, or `/dev/null`) differ.
    fn binary(
        &self,
        output: &mut String,
        left: &str,
        right: &str,
        left_content: &[u8],
        right_content: &[u8],
    );

    /// Prepares to write the hunks of a text file, before the first one.
    ///
    /// `old_source`, `new_source`: the whole file before and after the change (empty for a side
    /// that doesn't exist)
    fn begin_hunks(&mut self, old_source: &str, new_source: &str);

    /// Writes one line of a hunk to `output`.
    ///
    /// `kind`: whether the line is context, or was added or removed.
    /// `data`: the line, including its line terminator (if any).
    fn line(&self, output: &mut String, kind: DiffLineKind, data: &str);
}

/// A [`ConsumeHunk`] that writes each hunk of a blob diff to `output` with `formatter`.
struct HunkWriter<'a, F> {
    output: &'a mut String,
    formatter: &'a F,
}

impl<F: DiffFormatter> ConsumeHunk for HunkWriter<'_, F> {
    type Out = ();

    fn consume_hunk(
        &mut self,
        header: HunkHeader,
        lines: &[(DiffLineKind, &[u8])],
    ) -> io::Result<()> {
        writeln!(self.output, "{header}").unwrap();
        for &(kind, line) in lines {
            // The diffed blobs were valid UTF-8, and splitting them at line ends keeps it so.
            let line = std::str::from_utf8(line).map_err(io::Error::other)?;
            self.formatter.line(self.output, kind, line);
        }
        Ok(())
    }

    fn finish(self) -> Self::Out {}
}

struct DiffBuilder<'a, F> {
    output: &'a mut String,
    /// The repository's hash kind, whose null id stands for a missing side of a change.
    object_hash: gix::hash::Kind,
    resource_cache: &'a mut gix::diff::blob::Platform,
    diffs: &'a mut Vec<FileDiff>,
    formatter: F,
}

impl<F: DiffFormatter> DiffBuilder<'_, F> {
    #[allow(clippy::too_many_lines)]
    fn handle(
        &mut self,
        change: gix::object::tree::diff::Change<'_, '_, '_>,
    ) -> Result<gix::object::tree::diff::Action> {
        if !change.entry_mode().is_blob_or_symlink() {
            return Ok(gix::object::tree::diff::Action::Continue(()));
        }

        let mut diff = FileDiff {
            path: change.location().to_string(),
            insertions: 0,
            deletions: 0,
        };
        let change = change.diff(self.resource_cache)?;

        let prep = change
            .resource_cache
            .prepare_diff()
            .map_err(gix::Exn::into_error)?;
        let null_id = self.object_hash.null_ref();
        let old_id = prep.old.id.unwrap_or(null_id);
        let new_id = prep.new.id.unwrap_or(null_id);

        self.formatter.file_header(
            self.output,
            format_args!(
                "diff --git a/{} b/{}",
                prep.old.rela_path, prep.new.rela_path
            ),
        );

        if old_id.is_null() {
            self.formatter.file_header(
                self.output,
                format_args!("new file mode {}", prep.new.mode.as_octal_str()),
            );
        } else if new_id.is_null() {
            self.formatter.file_header(
                self.output,
                format_args!("deleted file mode {}", prep.old.mode.as_octal_str()),
            );
        } else if prep.new.mode != prep.old.mode {
            self.formatter.file_header(
                self.output,
                format_args!("old mode {}", prep.old.mode.as_octal_str()),
            );
            self.formatter.file_header(
                self.output,
                format_args!("new mode {}", prep.new.mode.as_octal_str()),
            );
        }

        // copy from
        // copy to
        // rename old
        // rename new
        // rename from
        // rename to
        // similarity index
        // dissimilarity index

        let (index_suffix_sep, index_suffix) = if prep.old.mode == prep.new.mode {
            (" ", prep.new.mode.as_octal_str())
        } else {
            ("", BStr::new(&[]))
        };

        let old_path = if old_id.is_null() {
            Cow::Borrowed("/dev/null")
        } else {
            Cow::Owned(format!("a/{}", prep.old.rela_path))
        };

        let new_path = if new_id.is_null() {
            Cow::Borrowed("/dev/null")
        } else {
            Cow::Owned(format!("b/{}", prep.new.rela_path))
        };

        match prep.operation {
            Operation::InternalDiff {
                algorithm,
                change: text_change,
            } => {
                self.formatter.file_header(
                    self.output,
                    format_args!(
                        "index {}..{}{index_suffix_sep}{index_suffix}",
                        old_id.to_hex_with_len(7),
                        new_id.to_hex_with_len(7)
                    ),
                );
                self.formatter
                    .file_header(self.output, format_args!("--- {old_path}"));
                self.formatter
                    .file_header(self.output, format_args!("+++ {new_path}"));

                let (old_data, new_data) = text_change.patch_data();
                let old_source = simdutf8::basic::from_utf8(old_data)?;
                let new_source = simdutf8::basic::from_utf8(new_data)?;
                self.formatter.begin_hunks(old_source, new_source);
                let input = InternedInput::new(old_source, new_source);
                let blob_diff = diff_with_slider_heuristics(algorithm, &input);
                let hunk_writer = HunkWriter {
                    output: &mut *self.output,
                    formatter: &self.formatter,
                };
                UnifiedDiff::new(&blob_diff, &input, hunk_writer, ContextSize::symmetrical(3))
                    .consume()?;

                diff.deletions += blob_diff.count_removals() as usize;
                diff.insertions += blob_diff.count_additions() as usize;
            }
            Operation::ExternalCommand { .. } | Operation::NeitherExists => {}
            Operation::SourceOrDestinationIsBinary => {
                self.formatter.file_header(
                    self.output,
                    format_args!("index {old_id}..{new_id}{index_suffix_sep}{index_suffix}"),
                );

                self.formatter.binary(
                    self.output,
                    old_path.as_ref(),
                    new_path.as_ref(),
                    prep.old.data.as_slice().unwrap_or_default(),
                    prep.new.data.as_slice().unwrap_or_default(),
                );
            }
        }

        self.diffs.push(diff);

        self.resource_cache.clear_resource_cache_keep_allocation();
        Ok(gix::object::tree::diff::Action::Continue(()))
    }
}

struct PlainDiffFormatter;

impl DiffFormatter for PlainDiffFormatter {
    fn file_header(&self, output: &mut String, data: fmt::Arguments<'_>) {
        writeln!(output, "{data}").unwrap();
    }

    fn binary(
        &self,
        output: &mut String,
        left: &str,
        right: &str,
        _left_content: &[u8],
        _right_content: &[u8],
    ) {
        // todo: actually perform the diff and write a `GIT binary patch` out
        writeln!(output, "Binary files {left} and {right} differ").unwrap();
    }

    fn begin_hunks(&mut self, _old_source: &str, _new_source: &str) {}

    fn line(&self, output: &mut String, kind: DiffLineKind, data: &str) {
        write!(output, "{}{data}", kind.to_prefix()).unwrap();
    }
}

struct SyntaxHighlightedDiffFormatter<'a> {
    /// The file's path in the repository's tree
    path: &'a Path,
    /// The highlighter for the file's lines, which `begin_hunks` picks from the whole file
    config: Option<&'static HighlightConfiguration>,
}

impl<'a> SyntaxHighlightedDiffFormatter<'a> {
    fn new(path: &'a Path) -> Self {
        Self { path, config: None }
    }

    fn write(&self, output: &mut String, class: &str, data: &str) {
        write!(output, r#"<span class="diff-{class}">"#).unwrap();
        if let Err(error) = format_file_inner(output, data, self.config, false) {
            tracing::warn!(?error, "Syntax highlighting failed for diff line, falling back to plain text");
            v_htmlescape::escape_string(data, output);
        }
        output.push_str("</span>");
    }
}

impl DiffFormatter for SyntaxHighlightedDiffFormatter<'_> {
    fn file_header(&self, output: &mut String, data: Arguments<'_>) {
        output.push_str(r#"<span class="diff-file-header">"#);
        v_htmlescape::escape_string(&data.to_string(), output);
        output.push_str("</span>\n");
    }

    fn binary(
        &self,
        output: &mut String,
        left: &str,
        right: &str,
        _left_content: &[u8],
        _right_content: &[u8],
    ) {
        let left = v_htmlescape::escape_fmt(left);
        let right = v_htmlescape::escape_fmt(right);
        write!(output, "Binary files {left} and {right} differ").unwrap();
    }

    fn begin_hunks(&mut self, old_source: &str, new_source: &str) {
        let source = if new_source.is_empty() {
            old_source
        } else {
            new_source
        };
        self.config = fetch_highlighter_config(self.path, source);
    }

    fn line(&self, output: &mut String, kind: DiffLineKind, data: &str) {
        let class = match kind {
            DiffLineKind::Add => "add-line",
            DiffLineKind::Remove => "remove-line",
            DiffLineKind::Context => "context",
        };
        self.write(output, class, data);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Git, OpenRepository, TreeEntry, TreeEntryKind, TreePath, fetch_diff_and_stats,
        lightweight_tag_object_data, linkify, tree_path,
    };
    use crate::syntax_highlight::{fetch_highlighter_config, format_file_inner};
    use gix::{
        bstr::{BStr, ByteSlice},
        object::Kind,
        objs::TagRef,
    };
    use std::{
        fs,
        path::{Path, PathBuf},
        process::Command,
        sync::Arc,
    };
    use uuid::Uuid;

    struct TempRepo {
        path: PathBuf,
    }

    impl TempRepo {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("gitore-tag-test-{}", Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();

            git(&path, &["init"]);
            git(&path, &["config", "user.name", "gitore-test"]);
            git(&path, &["config", "user.email", "gitore@example.com"]);
            git(&path, &["config", "commit.gpgsign", "false"]);
            git(&path, &["config", "tag.gpgsign", "false"]);

            fs::write(path.join("README.md"), "hello\n").unwrap();
            git(&path, &["add", "README.md"]);
            git(&path, &["commit", "-m", "initial"]);

            Self { path }
        }
    }

    impl Drop for TempRepo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn git(repo: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(repo)
            .status()
            .unwrap();
        assert!(status.success(), "git {:?} failed", args);
    }

    /// Returns the tree of HEAD in `repo`.
    fn head_tree(repo: &gix::Repository) -> gix::Tree<'_> {
        repo.head_commit().unwrap().tree().unwrap()
    }

    /// Returns what `tree_path` finds at `path` in HEAD's tree.
    fn head_path(repo: &gix::Repository, path: &str) -> Option<TreePath> {
        tree_path(head_tree(repo), Path::new(path)).unwrap()
    }

    /// Returns each entry's name with `/` after a directory and `@` after a submodule.
    fn names(entries: &[TreeEntry]) -> Vec<String> {
        entries
            .iter()
            .map(|entry| match entry.kind {
                TreeEntryKind::Directory => format!("{}/", entry.name),
                TreeEntryKind::File => entry.name.clone(),
                TreeEntryKind::Submodule(_) => format!("{}@", entry.name),
            })
            .collect()
    }

    /// Returns the names of the root directory's entries of `repo_dir`, as a page for the
    /// reference `branch` lists them.
    fn root_names(repo_dir: &TempRepo, branch: Option<&str>) -> Vec<String> {
        let open = OpenRepository {
            git: Arc::new(Git::new()),
            cache_key: repo_dir.path.clone(),
            repo: gix::open(&repo_dir.path).unwrap().into_sync(),
            branch: branch.map(Arc::from),
        };
        let repo = open.repo.to_thread_local();
        let root = open.root_tree(&repo, None).unwrap();
        names(&tree_path(root, Path::new("")).unwrap().unwrap().levels[0])
    }

    #[test]
    fn root_tree_prefers_a_branch_to_a_tag_of_the_same_name() {
        let repo_dir = TempRepo::new();
        git(&repo_dir.path, &["tag", "same"]);
        git(&repo_dir.path, &["tag", "only-a-tag"]);
        git(&repo_dir.path, &["checkout", "-q", "-b", "same"]);
        fs::write(repo_dir.path.join("on-branch.txt"), "x\n").unwrap();
        git(&repo_dir.path, &["add", "."]);
        git(&repo_dir.path, &["commit", "-m", "branch"]);

        assert_eq!(
            root_names(&repo_dir, Some("same")),
            ["README.md", "on-branch.txt"]
        );
        assert_eq!(root_names(&repo_dir, Some("only-a-tag")), ["README.md"]);
    }

    #[test]
    fn root_tree_falls_back_when_head_names_a_missing_branch() {
        let repo_dir = TempRepo::new();
        git(&repo_dir.path, &["branch", "-m", "main"]);
        git(&repo_dir.path, &["symbolic-ref", "HEAD", "refs/heads/missing"]);

        assert_eq!(root_names(&repo_dir, None), ["README.md"]);
    }

    #[test]
    fn tree_path_lists_each_directory_on_the_way() {
        let repo_dir = TempRepo::new();
        fs::create_dir_all(repo_dir.path.join("a/b")).unwrap();
        fs::write(repo_dir.path.join("a/b/deep.txt"), "deep\n").unwrap();
        fs::write(repo_dir.path.join("a/side.txt"), "side\n").unwrap();
        fs::create_dir_all(repo_dir.path.join("z")).unwrap();
        fs::write(repo_dir.path.join("z/unvisited.txt"), "z\n").unwrap();
        git(&repo_dir.path, &["add", "."]);
        git(&repo_dir.path, &["commit", "-m", "directories"]);
        let repo = gix::open(&repo_dir.path).unwrap();

        let root = head_path(&repo, "").unwrap();
        assert!(!root.is_file);
        assert_eq!(root.levels.len(), 1);
        assert_eq!(names(&root.levels[0]), ["README.md", "a/", "z/"]);
        assert_eq!(root.levels[0][0].mode, 0o100_644);
        assert_eq!(root.levels[0][1].mode, 0o040_000);

        let directory = head_path(&repo, "a/b").unwrap();
        assert!(!directory.is_file);
        assert_eq!(directory.levels.len(), 3);
        assert_eq!(names(&directory.levels[1]), ["b/", "side.txt"]);
        assert_eq!(names(&directory.levels[2]), ["deep.txt"]);

        let file = head_path(&repo, "a/b/deep.txt").unwrap();
        assert!(file.is_file);
        assert_eq!(file.levels.len(), 3);
        assert_eq!(names(&file.levels[2]), ["deep.txt"]);
    }

    #[test]
    fn tree_path_rejects_paths_that_lead_nowhere() {
        let repo_dir = TempRepo::new();
        let repo = gix::open(&repo_dir.path).unwrap();

        for path in ["missing", "README.md/below", "..", "/README.md"] {
            assert!(head_path(&repo, path).is_none(), "{path} should not exist");
        }
    }

    #[test]
    fn tree_path_gives_submodules_their_url_from_gitmodules() {
        let repo_dir = TempRepo::new();
        let pinned = "1111111111111111111111111111111111111111";
        fs::write(
            repo_dir.path.join(".gitmodules"),
            concat!(
                "[submodule \"ssh\"]\n\tpath = vendor/ssh\n\turl = ssh://git@example.com:2222/ssh.git\n",
                "[submodule \"scp\"]\n\tpath = vendor/scp\n\turl = git@example.com:team/scp.git\n",
                "[submodule \"https\"]\n\tpath = vendor/https\n\turl = https://example.com/https.git\n",
                "[submodule \"file\"]\n\tpath = vendor/file\n\turl = file:///srv/file.git\n",
            ),
        )
        .unwrap();
        git(&repo_dir.path, &["add", ".gitmodules"]);
        for path in ["ssh", "scp", "https", "file", "unlisted"] {
            let path = format!("vendor/{path}");
            let cacheinfo = format!("160000,{pinned},{path}");
            git(
                &repo_dir.path,
                &["update-index", "--add", "--cacheinfo", &cacheinfo],
            );
        }
        git(&repo_dir.path, &["commit", "-m", "submodules"]);
        let repo = gix::open(&repo_dir.path).unwrap();

        let vendor = head_path(&repo, "vendor").unwrap();
        let urls: Vec<_> = vendor.levels[1]
            .iter()
            .map(|entry| match &entry.kind {
                TreeEntryKind::Submodule(submodule) => {
                    assert_eq!(submodule.oid.to_string(), pinned);
                    (entry.name.as_str(), submodule.url.as_deref())
                }
                kind => panic!("{} is {kind:?}", entry.name),
            })
            .collect();
        assert_eq!(
            urls,
            [
                ("file", None),
                ("https", Some("https://example.com/https.git")),
                ("scp", Some("https://example.com/team/scp.git")),
                ("ssh", Some("https://example.com/ssh.git")),
                ("unlisted", None),
            ]
        );

        assert!(head_path(&repo, "vendor/ssh").is_none());
    }

    #[test]
    fn lightweight_tag_object_data_synthesizes_a_parseable_tag() {
        let repo_dir = TempRepo::new();
        git(&repo_dir.path, &["tag", "lw"]);

        let repo = gix::open(&repo_dir.path).unwrap();
        let bytes = lightweight_tag_object_data(&repo, "refs/tags/lw", "lw").unwrap();
        let tag = TagRef::from_bytes(&bytes, repo.object_hash()).unwrap();

        assert_eq!(tag.target_kind, Kind::Commit);
        assert_eq!(
            tag.target.as_bstr(),
            repo.head()
                .unwrap()
                .id()
                .unwrap()
                .to_string()
                .as_bytes()
                .as_bstr()
        );
        assert!(tag.tagger.is_none());
        assert!(tag.message.trim().is_empty());
    }

    #[test]
    fn lightweight_tag_object_data_rejects_annotated_tags() {
        let repo_dir = TempRepo::new();
        git(&repo_dir.path, &["tag", "-a", "ann", "-m", "annotated"]);

        let repo = gix::open(&repo_dir.path).unwrap();

        assert!(lightweight_tag_object_data(&repo, "refs/tags/ann", "ann").is_err());
    }

    #[test]
    fn mode_only_change_does_not_panic() {
        let repo_dir = TempRepo::new();

        // flip the blob mode in the index without touching the working tree
        git(&repo_dir.path, &["update-index", "--chmod=+x", "README.md"]);
        git(&repo_dir.path, &["commit", "-m", "chmod"]);

        let repo = gix::open(&repo_dir.path).unwrap();
        let mut head = repo.head().unwrap();
        let commit = head.peel_to_commit().unwrap();

        let (diff_output, diff_stats) = fetch_diff_and_stats(&repo, &commit, false).unwrap();

        assert!(diff_output.contains("diff --git a/README.md b/README.md"));
        assert!(diff_stats.contains("README.md | 0"));
        assert!(diff_stats.contains("1 file changed"));
    }

    #[test]
    fn linkify_links_only_safe_schemes() {
        let text = "see https://a.example/?x=1&y and javascript://b/%0Aalert(1)";
        let html = linkify(BStr::new(text));

        assert_eq!(
            html,
            concat!(
                r#"see <a href="https://a.example/?x=1&amp;y" target="_blank">"#,
                "https://a.example/?x=1&amp;y</a> and javascript://b/%0Aalert(1)",
            )
        );
    }

    #[test]
    fn highlighted_diff_escapes_file_paths() {
        let repo_dir = TempRepo::new();
        fs::write(repo_dir.path.join("<i>text"), "a\n").unwrap();
        fs::write(repo_dir.path.join("<i>binary"), b"\0\x01").unwrap();
        git(&repo_dir.path, &["add", "."]);
        git(&repo_dir.path, &["commit", "-m", "add"]);

        let repo = gix::open(&repo_dir.path).unwrap();
        let commit = repo.head().unwrap().peel_to_commit().unwrap();
        let (diff_output, _) = fetch_diff_and_stats(&repo, &commit, true).unwrap();

        assert!(!diff_output.contains("<i>"), "{diff_output}");
        assert!(diff_output.contains("diff --git a&#x2f;&lt;i&gt;text"));
        assert!(diff_output.contains("&#x2f;dev&#x2f;null and b&#x2f;&lt;i&gt;binary differ"));
    }

    #[test]
    fn highlighted_diff_picks_the_language_from_the_whole_file() {
        let repo_dir = TempRepo::new();
        let source = ":- module(family, []).\nparent(tom, bob).\n";
        fs::write(repo_dir.path.join("family.pl"), source).unwrap();
        git(&repo_dir.path, &["add", "."]);
        git(&repo_dir.path, &["commit", "-m", "add"]);

        let repo = gix::open(&repo_dir.path).unwrap();
        let commit = repo.head().unwrap().peel_to_commit().unwrap();
        let (diff_output, _) = fetch_diff_and_stats(&repo, &commit, true).unwrap();

        // By itself, the fact would be taken for Perl
        let path = Path::new("family.pl");
        let fact = "parent(tom, bob).\n";
        let highlight = |config| {
            let mut out = String::new();
            format_file_inner(&mut out, fact, config, false).unwrap();
            out
        };
        let as_prolog = highlight(fetch_highlighter_config(path, source));
        let as_perl = highlight(fetch_highlighter_config(path, fact));
        assert_ne!(as_prolog, as_perl);
        assert!(diff_output.contains(&as_prolog), "{diff_output}");
    }
}
