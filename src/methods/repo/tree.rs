use askama::Template;
use axum::{
    Extension,
    extract::Query,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use itertools::Itertools;
use serde::Deserialize;
use std::path::PathBuf;
use std::{
    fmt::{Display, Formatter},
    path::Path,
    sync::Arc,
};

use crate::{
    Git,
    git::{FileWithContent, TreeEntry, TreeEntryKind},
    into_response,
    methods::{
        filters,
        repo::{ChildPath, Repository, RepositoryPath, Result},
    },
};

#[derive(Deserialize)]
pub struct UriQuery {
    id: Option<String>,
    #[serde(default)]
    raw: bool,
    #[serde(rename = "h")]
    branch: Option<Arc<str>>,
    /// Whether the page starts with the sidebar open. The links inside the sidebar ask for this,
    /// so that the sidebar stays open while the reader moves through it.
    #[serde(default)]
    sidebar: bool,
}

impl Display for UriQuery {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let mut prefix = "?";

        if let Some(id) = self.id.as_deref() {
            write!(f, "{prefix}id={id}")?;
            prefix = "&";
        }

        if let Some(branch) = self.branch.as_deref() {
            // Encoded as the templates' `urlencode` encodes, so that `&`, `#` and `+` in the
            // branch's name don't end or change the value.
            let Ok(branch) = askama::filters::urlencode(branch);
            write!(f, "{prefix}h={branch}")?;
        }

        Ok(())
    }
}

impl UriQuery {
    /// Returns this query with `parameter` (such as `raw=true`) added.
    pub fn with(&self, parameter: &str) -> String {
        let query = self.to_string();
        let separator = if query.is_empty() { '?' } else { '&' };
        format!("{query}{separator}{parameter}")
    }
}

/// The sidebar's listing of one directory. A subdirectory that the page's path passes through is
/// listed in turn, inside it.
#[derive(Template)]
#[template(path = "partials/file_tree.html")]
pub struct FileTree<'a> {
    /// The entries of this directory, then the entries of each directory below it that the
    /// page's path names, from the outermost inwards. Never empty.
    pub levels: &'a [Vec<TreeEntry>],
    pub base: &'a Repository,
    /// This directory's path from the root directory, with a `/` before each component.
    pub path_stack: String,
    pub query: &'a UriQuery,
    /// The page's path, relative to this directory.
    pub repo_path: &'a Path,
}

impl<'a> FileTree<'a> {
    pub fn new(
        levels: &'a [Vec<TreeEntry>],
        base: &'a Repository,
        path_stack: String,
        query: &'a UriQuery,
        repo_path: &'a Path,
    ) -> Self {
        assert!(
            !levels.is_empty(),
            "a FileTree lists at least one directory"
        );

        Self {
            levels,
            base,
            path_stack,
            query,
            repo_path,
        }
    }

    /// Returns whether the page's path passes through, or ends at, this directory's entry `name`.
    pub fn is_on_path(&self, name: &str) -> bool {
        self.repo_path.starts_with(name)
    }

    /// Returns the listing of this directory's subdirectory `name`, or `None` if the page's path
    /// doesn't pass through that subdirectory.
    pub fn child(&self, name: &str) -> Option<FileTree<'a>> {
        let repo_path = self.repo_path.strip_prefix(name).ok()?;
        let levels = &self.levels[1..];
        if levels.is_empty() {
            return None;
        }

        Some(FileTree::new(
            levels,
            self.base,
            format!("{}/{}", self.path_stack, name),
            self.query,
            repo_path,
        ))
    }
}

#[derive(Template)]
#[template(path = "repo/tree.html")]
#[allow(clippy::module_name_repetitions)]
pub struct TreeView {
    pub repo: Repository,
    /// The entries of the root directory, then the entries of each directory that `repo_path`
    /// names, from the outermost inwards. Never empty.
    pub levels: Vec<Vec<TreeEntry>>,
    pub query: UriQuery,
    /// The path of the directory that the page shows, from the root directory.
    pub repo_path: PathBuf,
    pub branch: Option<Arc<str>>,
}

impl TreeView {
    /// Returns the entries of the directory that the page shows.
    pub fn entries(&self) -> &[TreeEntry] {
        self.levels.last().expect("levels is never empty")
    }

    /// Returns the path, from the root directory, of the shown directory's entry `name`.
    pub fn entry_path(&self, name: &str) -> String {
        self.repo_path.join(name).display().to_string()
    }
}

#[derive(Template)]
#[template(path = "repo/file.html")]
pub struct FileView {
    pub repo: Repository,
    /// The path of the file that the page shows, from the root directory.
    pub repo_path: PathBuf,
    pub query: UriQuery,
    pub file: FileWithContent,
    pub branch: Option<Arc<str>>,
    /// The entries of the root directory, then the entries of each directory that `repo_path`
    /// names, from the outermost inwards. Never empty.
    pub levels: Vec<Vec<TreeEntry>>,
}

pub async fn handle(
    Extension(repo): Extension<Repository>,
    Extension(RepositoryPath(repository_path)): Extension<RepositoryPath>,
    Extension(ChildPath(child_path)): Extension<ChildPath>,
    Extension(git): Extension<Arc<Git>>,
    Query(query): Query<UriQuery>,
) -> Result<Response> {
    let open_repo = git.repo(repository_path, query.branch.clone()).await?;
    let Some(tree_path) = open_repo
        .clone()
        .tree_path(child_path.clone(), query.id.as_deref())
        .await?
    else {
        return Ok((StatusCode::NOT_FOUND, "Path not found").into_response());
    };
    let repo_path = child_path.clone().unwrap_or_default();

    if !tree_path.is_file {
        let view = TreeView {
            repo,
            levels: tree_path.levels,
            branch: query.branch.clone(),
            query,
            repo_path,
        };
        return Ok(into_response(view).into_response());
    }

    let file = open_repo
        .path(child_path, query.id.as_deref(), !query.raw)
        .await?;
    if query.raw {
        return Ok(file.content.into_response());
    }

    let view = FileView {
        repo,
        file,
        branch: query.branch.clone(),
        repo_path,
        levels: tree_path.levels,
        query,
    };
    Ok(into_response(view).into_response())
}

#[cfg(test)]
mod tests {
    use axum::{extract::Query, http::Uri};

    use super::UriQuery;

    #[test]
    fn query_keeps_a_branch_name_with_reserved_characters() {
        let branch = "v1.0+build1&x=y#z%20/é";
        let query = UriQuery {
            id: Some("abc".to_string()),
            raw: false,
            branch: Some(branch.into()),
            sidebar: false,
        };
        let uri: Uri = format!("/repo.git/tree{}", query.with("raw=true"))
            .parse()
            .unwrap();
        let Query(parsed) = Query::<UriQuery>::try_from_uri(&uri).unwrap();
        assert_eq!(parsed.branch.as_deref(), Some(branch));
        assert_eq!(parsed.id.as_deref(), Some("abc"));
        assert!(parsed.raw);
    }
}
