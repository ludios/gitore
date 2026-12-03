use std::{collections::BTreeMap, sync::Arc};

use anyhow::Context;
use askama::Template;
use axum::{
    Extension,
    http::{
        HeaderMap, StatusCode, Uri,
        header::{FORWARDED, HOST, HeaderName},
    },
    response::IntoResponse,
};
use rkyv::string::ArchivedString;

use crate::{
    database::schema::{commit::YokedCommit, repository::YokedRepository},
    into_response,
    methods::{
        filters,
        repo::{CommitWithTags, DEFAULT_BRANCHES, Refs, Repository, Result, attach_tags_to_commit},
    },
};

#[derive(Template)]
#[template(path = "repo/summary.html")]
pub struct View {
    repo: Repository,
    refs: Refs,
    commit_list: Vec<CommitWithTags>,
    branch: Option<Arc<str>>,
    exported: bool,
    host: String,
}

/// Returns the host that the client used to reach gitore, or `None` if the request doesn't name
/// one.
///
/// This copies axum-extra's deprecated `Host` extractor: the result is the first of the `host`
/// parameter in the first element of `Forwarded`, `X-Forwarded-Host`, `Host`, and the authority of
/// the request URI. A client can set each of these to anything.
fn request_host(headers: &HeaderMap, uri: &Uri) -> Option<String> {
    let header = |name: HeaderName| headers.get(name).and_then(|value| value.to_str().ok());
    let forwarded_host = || {
        let first_element = header(FORWARDED)?.split(',').next()?;
        first_element.split(';').find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            let is_host = key.trim().eq_ignore_ascii_case("host");
            is_host.then(|| value.trim().trim_matches('"'))
        })
    };
    let host = forwarded_host()
        .or_else(|| header(HeaderName::from_static("x-forwarded-host")))
        .or_else(|| header(HOST))
        // An authority can start with `userinfo@`.
        .or_else(|| uri.authority()?.as_str().rsplit('@').next())?;
    Some(host.to_owned())
}

pub async fn handle(
    Extension(repo): Extension<Repository>,
    Extension(db): Extension<Arc<rocksdb::DB>>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<impl IntoResponse> {
    let Some(host) = request_host(&headers, &uri) else {
        return Ok((StatusCode::BAD_REQUEST, "No host found in request").into_response());
    };

    let view = tokio::task::spawn_blocking(move || -> Result<View> {
        let repository = crate::database::schema::repository::Repository::open(&db, &*repo)?
            .context("Repository does not exist")?;
        let commits = get_default_branch_commits(&repository, &db)?;
        let tag_tree = repository.get().tag_tree(db.clone());
        let tags = tag_tree.fetch_all()?;
        let commit_tags = tag_tree.fetch_commit_tags()?;

        let mut heads = BTreeMap::new();
        if let Some(heads_db) = repository.get().heads(&db)? {
            for head in heads_db
                .get()
                .0
                .as_slice()
                .iter()
                .map(ArchivedString::as_str)
            {
                let commit_tree = repository.get().commit_tree(db.clone(), head);
                let name = head.strip_prefix("refs/heads/");

                if let (Some(name), Some(commit)) = (name, commit_tree.fetch_latest_one()?) {
                    heads.insert(
                        name.to_string(),
                        attach_tags_to_commit(commit, &commit_tags),
                    );
                }
            }
        }

        let commit_list = commits
            .into_iter()
            .map(|commit| attach_tags_to_commit(commit, &commit_tags))
            .collect();

        Ok(View {
            repo,
            refs: Refs { heads, tags },
            commit_list,
            branch: None,
            exported: repository.get().exported,
            host,
        })
    })
    .await
    .context("Failed to attach to tokio task")??;

    Ok(into_response(view).into_response())
}

pub fn get_default_branch_commits(
    repository: &YokedRepository,
    database: &Arc<rocksdb::DB>,
) -> Result<Vec<YokedCommit>> {
    for branch in repository
        .get()
        .default_branch
        .as_deref()
        .into_iter()
        .chain(DEFAULT_BRANCHES.into_iter())
    {
        let commit_tree = repository.get().commit_tree(database.clone(), branch);
        let commits = commit_tree.fetch_latest(11, 0)?;

        if !commits.is_empty() {
            return Ok(commits);
        }
    }

    Ok(vec![])
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, Uri};

    use super::request_host;

    /// Returns what `request_host` makes of a request for `uri` with the given `headers`.
    fn host(headers: &[(&'static str, &str)], uri: &str) -> Option<String> {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.insert(*name, value.parse().unwrap());
        }
        request_host(&map, &uri.parse::<Uri>().unwrap())
    }

    #[test]
    fn host_sources_take_precedence_in_order() {
        let forwarded = ("forwarded", r#"for=x;Host="a.example", host=b.example"#);
        let forwarded_host = ("x-forwarded-host", "c.example");
        let host_header = ("host", "d.example");
        let uri = "http://user@e.example/repo.git";
        let all = [forwarded, forwarded_host, host_header];

        assert_eq!(host(&all, uri).as_deref(), Some("a.example"));
        assert_eq!(host(&all[1..], uri).as_deref(), Some("c.example"));
        assert_eq!(host(&all[2..], uri).as_deref(), Some("d.example"));
        assert_eq!(host(&[], uri).as_deref(), Some("e.example"));
        assert_eq!(host(&[], "/repo.git"), None);
    }
}
