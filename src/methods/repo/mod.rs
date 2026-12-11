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
    sync::{Arc, LazyLock},
};

use axum::{
    body::Body,
    handler::Handler,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use path_clean::PathClean;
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

// this is some wicked, wicked abuse of axum right here...
#[allow(clippy::trait_duplication_in_bounds)] // clippy seems a bit.. lost
pub async fn service(mut request: Request<Body>) -> Response {
    let scan_path = request
        .extensions()
        .get::<Arc<PathBuf>>()
        .expect("scan_path missing");

    // Decode before cleaning, so that an encoded ".." can't escape scan_path.
    let Ok(decoded) = percent_decode_str(request.uri().path()).decode_utf8() else {
        return InvalidRequest.into_response();
    };
    let ParsedUri {
        uri,
        child_path,
        action,
    } = parse_uri(decoded.trim_matches('/'));

    let uri = Path::new(uri).clean();

    // Reject paths that escape scan_path via parent directory components.
    // path_clean resolves embedded ".." (e.g., "foo/../bar" -> "bar"),
    // so any remaining ParentDir components are unresolvable upward traversal.
    if uri
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return RepositoryNotFound.into_response();
    }

    let path = scan_path.join(&uri);

    let db = request
        .extensions()
        .get::<Arc<rocksdb::DB>>()
        .expect("db extension missing");
    if path.as_os_str().is_empty()
        || !crate::database::schema::repository::Repository::exists(db, &uri).unwrap_or_default()
    {
        return RepositoryNotFound.into_response();
    }

    request.extensions_mut().insert(ChildPath(child_path));
    request.extensions_mut().insert(Repository(uri));
    request.extensions_mut().insert(RepositoryPath(path));

    match action {
        HandlerAction::About => handle_about.call(request, None::<()>).await,
        HandlerAction::SmartGit => handle_smart_git.call(request, None::<()>).await,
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

#[derive(Debug, PartialEq, Eq)]
struct ParsedUri<'a> {
    action: HandlerAction,
    uri: &'a str,
    child_path: Option<PathBuf>,
}

/// Splits a request's path into the repository's path, the page, and the path inside the tree.
///
/// `uri` is the decoded path, without its leading and trailing slashes. A path that names
/// neither a page nor the tree is a repository's summary page.
fn parse_uri(uri: &str) -> ParsedUri<'_> {
    static TREE_FINDER: LazyLock<memchr::memmem::Finder> =
        LazyLock::new(|| memchr::memmem::Finder::new(b"/tree/"));

    // Look for the tree first, because a path inside the tree can end in a page's name.
    if let Some(idx) = TREE_FINDER.find(uri.as_bytes()) {
        return ParsedUri {
            action: HandlerAction::Tree,
            uri: &uri[..idx],
            child_path: Some(Path::new(&uri[idx + "/tree/".len()..]).clean()),
        };
    }

    let Some((repository, page)) = uri.rsplit_once('/') else {
        return ParsedUri {
            action: HandlerAction::Summary,
            uri,
            child_path: None,
        };
    };
    let (repository, action) = match page {
        "about" => (repository, HandlerAction::About),
        "git-upload-pack" => (repository, HandlerAction::SmartGit),
        "refs" => {
            if let Some(repository) = repository.strip_suffix("/info") {
                (repository, HandlerAction::SmartGit)
            } else {
                (repository, HandlerAction::Refs)
            }
        }
        "log" => (repository, HandlerAction::Log),
        "tree" => (repository, HandlerAction::Tree),
        "commit" => (repository, HandlerAction::Commit),
        "diff" => (repository, HandlerAction::Diff),
        "patch" => (repository, HandlerAction::Patch),
        "tag" => (repository, HandlerAction::Tag),
        "snapshot" => (repository, HandlerAction::Snapshot),
        "summary" => (repository, HandlerAction::Summary),
        _ => (uri, HandlerAction::Summary),
    };

    ParsedUri {
        action,
        uri: repository,
        child_path: None,
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum HandlerAction {
    About,
    SmartGit,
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
    use std::path::PathBuf;

    use super::{
        HandlerAction::{self, Log, Refs, SmartGit, Summary, Tree},
        ParsedUri, parse_uri,
    };

    /// Returns a `ParsedUri` for the page `action` of the repository `uri`, with the path
    /// `child_path` inside the tree.
    fn parsed<'a>(action: HandlerAction, uri: &'a str, child_path: Option<&str>) -> ParsedUri<'a> {
        ParsedUri {
            action,
            uri,
            child_path: child_path.map(PathBuf::from),
        }
    }

    #[test]
    fn parse_uri_finds_the_page() {
        let cases = [
            ("repo.git", Summary, "repo.git"),
            ("group/repo.git", Summary, "group/repo.git"),
            ("group/repo.git/log", Log, "group/repo.git"),
            ("repo.git/refs", Refs, "repo.git"),
            ("repo.git/info/refs", SmartGit, "repo.git"),
            ("repo.git/tree", Tree, "repo.git"),
        ];
        for (uri, action, repository) in cases {
            assert_eq!(parse_uri(uri), parsed(action, repository, None), "{uri}");
        }
    }

    #[test]
    fn parse_uri_takes_a_page_name_inside_the_tree_as_a_path() {
        for path in ["src/log", "info/refs", "a/tree/b"] {
            let uri = format!("repo.git/tree/{path}");
            assert_eq!(parse_uri(&uri), parsed(Tree, "repo.git", Some(path)));
        }
    }
}
