mod about;
mod commit;
mod diff;
mod log;
mod refs;
mod smart_git;
mod snapshot;
mod summary;
mod tag;
mod tree;

use std::{
    collections::BTreeMap,
    ops::Deref,
    path::{Path, PathBuf},
    sync::Arc,
};

use axum::{
    body::Body,
    handler::Handler,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use percent_encoding::percent_decode_str;

use self::{
    about::handle as handle_about,
    commit::handle as handle_commit,
    diff::{handle as handle_diff, handle_plain as handle_patch},
    log::handle as handle_log,
    refs::handle as handle_refs,
    smart_git::handle as handle_smart_git,
    snapshot::handle as handle_snapshot,
    summary::handle as handle_summary,
    tag::handle as handle_tag,
    tree::handle as handle_tree,
};
use crate::database::schema::{
    commit::YokedCommit,
    tag::{YokedString, YokedTag},
};

pub const DEFAULT_BRANCHES: [&str; 2] = ["refs/heads/master", "refs/heads/main"];

/// The longest path, in bytes, that Linux opens (`PATH_MAX`). The indexer opens a repository by
/// its full path, so no indexed repository has a longer path relative to the scan path.
const MAX_PATH_LENGTH: usize = 4096;

/// Splits a request's path at its slashes and percent-decodes each segment, leaving out empty
/// segments and ".".
///
/// Returns `None` if a segment doesn't decode to UTF-8, or decodes to ".." or to a name with a
/// slash: a repository or a tree entry can't have such a name.
fn path_segments(path: &str) -> Option<Vec<String>> {
    let mut segments = Vec::new();
    for segment in path.split('/') {
        let segment = percent_decode_str(segment).decode_utf8().ok()?;
        if segment == ".." || segment.contains('/') {
            return None;
        }
        if !segment.is_empty() && segment != "." {
            segments.push(segment.into_owned());
        }
    }
    Some(segments)
}

/// Returns the page that `page` (the segments of a request's path after the repository's path)
/// names, and for the tree page, the path inside the tree (`None` for the root directory).
/// Returns `None` if `page` doesn't name a page.
fn parse_page(page: &[String]) -> Option<(HandlerAction, Option<PathBuf>)> {
    let action = match page {
        [] => HandlerAction::Summary,
        [tree, child @ ..] if tree == "tree" => {
            let child_path = (!child.is_empty()).then(|| child.iter().collect());
            return Some((HandlerAction::Tree, child_path));
        }
        [info, refs] if info == "info" && refs == "refs" => HandlerAction::SmartGit("/info/refs"),
        [name] => match name.as_str() {
            "about" => HandlerAction::About,
            "git-upload-pack" => HandlerAction::SmartGit("/git-upload-pack"),
            "refs" => HandlerAction::Refs,
            "log" => HandlerAction::Log,
            "commit" => HandlerAction::Commit,
            "diff" => HandlerAction::Diff,
            "patch" => HandlerAction::Patch,
            "tag" => HandlerAction::Tag,
            "snapshot" => HandlerAction::Snapshot,
            "summary" => HandlerAction::Summary,
            _ => return None,
        },
        _ => return None,
    };
    Some((action, None))
}

/// Finds the repository and the page that a request's path names.
///
/// Tries each run of leading `segments`, shortest first, as the path of a repository that
/// `is_repository` accepts (it takes a path relative to the scan path), and the segments after
/// the run as the name of a page. A shorter run that is a repository's path can be left in the
/// index by a repository that was removed, so a longer run gets its turn when the rest doesn't
/// name a page.
///
/// Returns the repository's path, the page, and for the tree page the path inside the tree
/// (`None` for the root directory). Returns `None` if the path doesn't name a page of any
/// repository.
fn find_page(
    segments: &[String],
    is_repository: impl Fn(&Path) -> bool,
) -> Option<(PathBuf, HandlerAction, Option<PathBuf>)> {
    let mut repository = PathBuf::new();
    for (count, segment) in segments.iter().enumerate() {
        repository.push(segment);
        // This also bounds the lookups for a long path.
        if repository.as_os_str().len() > MAX_PATH_LENGTH {
            break;
        }
        if !is_repository(&repository) {
            continue;
        }
        if let Some((action, child_path)) = parse_page(&segments[count + 1..]) {
            return Some((repository, action, child_path));
        }
    }
    None
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum HandlerAction {
    About,
    /// `git http-backend`, with the path that it takes as `PATH_INFO`.
    SmartGit(&'static str),
    Refs,
    Log,
    Tree,
    Commit,
    Diff,
    Patch,
    Tag,
    Snapshot,
    Summary,
}

/// Answers a request for a page of a repository, or for `git http-backend` during a clone.
///
/// `request` carries the scan path (`Arc<PathBuf>`) and the index (`Arc<rocksdb::DB>`) as
/// extensions. The response is 404 if the path doesn't decode, or doesn't name a page of an
/// indexed repository.
// this is some wicked, wicked abuse of axum right here...
#[allow(clippy::trait_duplication_in_bounds)] // clippy seems a bit.. lost
pub async fn service(mut request: Request<Body>) -> Response {
    let scan_path = request
        .extensions()
        .get::<Arc<PathBuf>>()
        .expect("scan_path missing");
    let db = request
        .extensions()
        .get::<Arc<rocksdb::DB>>()
        .expect("db extension missing");

    let Some(segments) = path_segments(request.uri().path()) else {
        return InvalidRequest.into_response();
    };
    let is_repository = |path: &Path| {
        crate::database::schema::repository::Repository::exists(db, path).unwrap_or_default()
    };
    let Some((repository, action, child_path)) = find_page(&segments, is_repository) else {
        return RepositoryNotFound.into_response();
    };
    let path = scan_path.join(&repository);

    request.extensions_mut().insert(ChildPath(child_path));
    request.extensions_mut().insert(Repository(repository));
    request.extensions_mut().insert(RepositoryPath(path));

    match action {
        HandlerAction::About => handle_about.call(request, None::<()>).await,
        HandlerAction::SmartGit(path_info) => {
            request.extensions_mut().insert(SmartGitPath(path_info));
            handle_smart_git.call(request, None::<()>).await
        }
        HandlerAction::Refs => handle_refs.call(request, None::<()>).await,
        HandlerAction::Log => handle_log.call(request, None::<()>).await,
        HandlerAction::Tree => handle_tree.call(request, None::<()>).await,
        HandlerAction::Commit => handle_commit.call(request, None::<()>).await,
        HandlerAction::Diff => handle_diff.call(request, None::<()>).await,
        HandlerAction::Patch => handle_patch.call(request, None::<()>).await,
        HandlerAction::Tag => handle_tag.call(request, None::<()>).await,
        HandlerAction::Snapshot => handle_snapshot.call(request, None::<()>).await,
        HandlerAction::Summary => handle_summary.call(request, None::<()>).await,
    }
}

#[derive(Clone)]
pub struct Repository(pub PathBuf);

impl Deref for Repository {
    type Target = Path;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Clone)]
pub struct RepositoryPath(pub PathBuf);

#[derive(Clone)]
pub struct ChildPath(pub Option<PathBuf>);

/// The path that `git http-backend` takes as `PATH_INFO`, such as "/info/refs".
#[derive(Clone)]
pub struct SmartGitPath(pub &'static str);

impl Deref for RepositoryPath {
    type Target = Path;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

pub struct CommitWithTags {
    pub commit: YokedCommit,
    pub tags: Vec<String>,
}

pub fn attach_tags_to_commit(
    commit: YokedCommit,
    commit_tags: &std::collections::BTreeMap<[u8; 20], Vec<String>>,
) -> CommitWithTags {
    let tags = commit_tags
        .get(&commit.get().hash)
        .cloned()
        .unwrap_or_default();

    CommitWithTags { commit, tags }
}

pub struct InvalidRequest;

impl IntoResponse for InvalidRequest {
    fn into_response(self) -> Response {
        (StatusCode::NOT_FOUND, "Invalid request").into_response()
    }
}

pub struct RepositoryNotFound;

impl IntoResponse for RepositoryNotFound {
    fn into_response(self) -> Response {
        (StatusCode::NOT_FOUND, "Repository not found").into_response()
    }
}

pub struct Error(anyhow::Error);

impl From<Arc<anyhow::Error>> for Error {
    fn from(e: Arc<anyhow::Error>) -> Self {
        Self(anyhow::Error::msg(format!("{e:?}")))
    }
}

impl From<anyhow::Error> for Error {
    fn from(e: anyhow::Error) -> Self {
        Self(e)
    }
}

impl From<Error> for anyhow::Error {
    fn from(value: Error) -> Self {
        value.0
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (StatusCode::INTERNAL_SERVER_ERROR, format!("{:?}", self.0)).into_response()
    }
}

pub struct Refs {
    heads: BTreeMap<String, CommitWithTags>,
    tags: Vec<(YokedString, YokedTag)>,
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        path::{Path, PathBuf},
    };

    use super::{
        HandlerAction::{self, *},
        MAX_PATH_LENGTH, find_page, path_segments,
    };

    /// Returns the repository, the page and the path inside the tree that the request's path
    /// `path` names, given the repositories `repositories`.
    fn parse(
        path: &str,
        repositories: &[&str],
    ) -> Option<(PathBuf, HandlerAction, Option<PathBuf>)> {
        let segments = path_segments(path)?;
        let is_repository = |path: &Path| repositories.iter().any(|r| Path::new(r) == path);
        find_page(&segments, is_repository)
    }

    #[test]
    fn finds_each_page() {
        let cases = [
            ("/repo.git", Summary),
            ("/repo.git/", Summary),
            ("/repo.git/summary", Summary),
            ("/repo.git/about", About),
            ("/repo.git/refs", Refs),
            ("/repo.git/log/", Log),
            ("/repo.git/tree", Tree),
            ("/repo.git/commit", Commit),
            ("/repo.git/diff", Diff),
            ("/repo.git/patch", Patch),
            ("/repo.git/tag", Tag),
            ("/repo.git/snapshot", Snapshot),
            ("/repo.git/info/refs", SmartGit("/info/refs")),
            ("/repo.git/git-upload-pack", SmartGit("/git-upload-pack")),
        ];
        for (path, action) in cases {
            let expected = Some((PathBuf::from("repo.git"), action, None));
            assert_eq!(parse(path, &["repo.git"]), expected, "{path}");
        }
        assert_eq!(parse("/repo.git/nope", &["repo.git"]), None);
        assert_eq!(parse("/repo.git/info", &["repo.git"]), None);
    }

    #[test]
    fn takes_a_page_name_inside_the_tree_as_a_path() {
        for child in ["src/log", "info/refs", "a/tree/b"] {
            let path = format!("/repo.git/tree/{child}");
            let expected = Some((PathBuf::from("repo.git"), Tree, Some(PathBuf::from(child))));
            assert_eq!(parse(&path, &["repo.git"]), expected);
        }
    }

    #[test]
    fn finds_a_repository_whose_path_has_a_page_name() {
        let repositories = ["g/tree/r.git", "g/log"];
        let cases = [
            ("/g/tree/r.git", "g/tree/r.git", Summary, None),
            ("/g/tree/r.git/log", "g/tree/r.git", Log, None),
            ("/g/tree/r.git/tree/x", "g/tree/r.git", Tree, Some("x")),
            ("/g/log", "g/log", Summary, None),
            ("/g/log/log", "g/log", Log, None),
        ];
        for (path, repository, action, child) in cases {
            let expected = Some((repository.into(), action, child.map(PathBuf::from)));
            assert_eq!(parse(path, &repositories), expected, "{path}");
        }
        assert_eq!(parse("/g", &repositories), None);
    }

    #[test]
    fn decodes_each_segment() {
        let repositories = ["my repo.git", "rate%20limit.git"];
        let expected = Some(("my repo.git".into(), Tree, Some("a b/ü.txt".into())));
        let path = "/my%20repo.git/tree/a%20b/%C3%BC.txt";
        assert_eq!(parse(path, &repositories), expected);
        let expected = Some(("rate%20limit.git".into(), Summary, None));
        assert_eq!(parse("/rate%2520limit.git", &repositories), expected);
        let expected = Some(("my repo.git".into(), Tree, Some("a/b".into())));
        let path = "/my%20repo.git/tree//a/./b/";
        assert_eq!(parse(path, &repositories), expected);
    }

    #[test]
    fn rejects_a_segment_that_escapes_or_isnt_a_name() {
        for path in ["/%2E%2E/etc", "/r/../x", "/a%2Fb", "/r/%FF"] {
            assert_eq!(path_segments(path), None, "{path}");
        }
    }

    #[test]
    fn finds_a_repository_below_another_repositorys_path() {
        let repositories = ["g", "g/r.git"];
        let expected = Some(("g/r.git".into(), Log, None));
        assert_eq!(parse("/g/r.git/log", &repositories), expected);
        let expected = Some(("g".into(), Log, None));
        assert_eq!(parse("/g/log", &repositories), expected);
    }

    #[test]
    fn finds_a_deep_repository_but_bounds_the_lookups() {
        let deep = vec!["d"; 100].join("/");
        let expected = Some((deep.clone().into(), Summary, None));
        assert_eq!(parse(&format!("/{deep}"), &[&deep]), expected);

        let lookups = Cell::new(0);
        let segments = vec!["a".to_string(); 10_000];
        let is_repository = |_: &Path| {
            lookups.set(lookups.get() + 1);
            false
        };
        assert_eq!(find_page(&segments, is_repository), None);
        // The path of n segments "a" is 2n - 1 bytes long.
        assert_eq!(lookups.get(), MAX_PATH_LENGTH / 2);
    }
}
