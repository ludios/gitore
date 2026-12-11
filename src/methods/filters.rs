// sorry clippy, we don't have a choice. askama forces this on us
#![allow(clippy::unnecessary_wraps, clippy::trivially_copy_pass_by_ref)]

use std::{
    borrow::Borrow,
    fmt::Display,
    sync::{Arc, LazyLock},
};

use arc_swap::ArcSwap;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use rkyv::{
    rend::{i32_le, i64_le},
    tuple::ArchivedTuple2,
};
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};

// pub fn format_time(s: impl Borrow<time::OffsetDateTime>) -> Result<String, askama::Error> {
#[askama::filter_fn]
pub fn format_time(s: impl Into<Timestamp>, _: &dyn askama::Values) -> askama::Result<String> {
    let s = s.into().0;

    (*s.borrow())
        .format(&Rfc3339)
        .map_err(Box::from)
        .map_err(askama::Error::Custom)
}

/// The bytes that a link percent-encodes in a query's value: the same bytes as askama's
/// `urlencode` filter, so that a value is spelled the same in every link.
const QUERY_VALUE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b'/');

/// Returns `value` (for example a branch's name) percent-encoded for a query string, so that
/// `&`, `#` and `+` in it don't end or change the value.
pub fn query_value(value: &str) -> impl Display + '_ {
    utf8_percent_encode(value, QUERY_VALUE)
}

pub fn branch_query(branch: Option<&str>) -> String {
    if let Some(b) = branch {
        format!("?h={}", query_value(b))
    } else {
        String::new()
    }
}

#[askama::filter_fn]
pub fn timeago(s: impl Into<Timestamp>, _: &dyn askama::Values) -> askama::Result<String> {
    let timestamp = s.into();
    let now = OffsetDateTime::now_utc();
    let duration = (now - timestamp.0)
        .try_into()
        .unwrap_or_else(|_| std::time::Duration::from_secs(0));

    Ok(::timeago::Formatter::new().convert(duration))
}

#[askama::filter_fn]
pub fn file_perms(s: u16, _: &dyn askama::Values) -> askama::Result<String> {
    Ok(unix_mode::to_string(u32::from(s)))
}

#[askama::filter_fn]
pub fn truncate_commit_summary(summary: &str, _: &dyn askama::Values) -> askama::Result<String> {
    const MAX_LEN: usize = 80;
    const SUFFIX: &str = "...";

    let len = summary.chars().count();
    if len <= MAX_LEN {
        return Ok(summary.to_string());
    }

    let truncated = summary
        .chars()
        .take(MAX_LEN.saturating_sub(SUFFIX.len()))
        .collect::<String>();
    Ok(format!("{truncated}{SUFFIX}"))
}

pub struct DisplayHexBuffer<const N: usize>(pub const_hex::Buffer<N>);

impl<const N: usize> Display for DisplayHexBuffer<N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0.as_str())
    }
}

#[askama::filter_fn]
pub fn hex(s: &[u8; 20], _: &dyn askama::Values) -> askama::Result<DisplayHexBuffer<20>> {
    let mut buf = const_hex::Buffer::new();
    buf.format(s);
    Ok(DisplayHexBuffer(buf))
}

#[askama::filter_fn]
pub fn gravatar(email: &str, _: &dyn askama::Values) -> askama::Result<&'static str> {
    static CACHE: LazyLock<ArcSwap<hashbrown::HashMap<&'static str, &'static str>>> =
        LazyLock::new(|| ArcSwap::new(Arc::new(hashbrown::HashMap::new())));

    if let Some(res) = CACHE.load().get(email).copied() {
        return Ok(res);
    }

    let url = format!(
        "https://www.gravatar.com/avatar/{}",
        const_hex::encode(md5::compute(email).0)
    );
    let key = Box::leak(Box::from(email));
    let url = url.leak();

    CACHE.rcu(|curr| {
        let mut r = (**curr).clone();
        r.insert(key, url);
        r
    });

    Ok(url)
}

pub struct Timestamp(OffsetDateTime);

impl From<&ArchivedTuple2<i64_le, i32_le>> for Timestamp {
    fn from(value: &ArchivedTuple2<i64_le, i32_le>) -> Self {
        Self(
            OffsetDateTime::from_unix_timestamp(value.0.to_native())
                .unwrap()
                .to_offset(UtcOffset::from_whole_seconds(value.1.to_native()).unwrap()),
        )
    }
}

impl From<&&ArchivedTuple2<i64_le, i32_le>> for Timestamp {
    fn from(value: &&ArchivedTuple2<i64_le, i32_le>) -> Self {
        Self::from(*value)
    }
}

impl From<&&&ArchivedTuple2<i64_le, i32_le>> for Timestamp {
    fn from(value: &&&ArchivedTuple2<i64_le, i32_le>) -> Self {
        Self::from(**value)
    }
}

impl From<(i64, i32)> for Timestamp {
    fn from(value: (i64, i32)) -> Self {
        Self(
            OffsetDateTime::from_unix_timestamp(value.0)
                .unwrap()
                .to_offset(UtcOffset::from_whole_seconds(value.1).unwrap()),
        )
    }
}

impl From<&(i64, i32)> for Timestamp {
    fn from(value: &(i64, i32)) -> Self {
        Self(
            OffsetDateTime::from_unix_timestamp(value.0)
                .unwrap()
                .to_offset(UtcOffset::from_whole_seconds(value.1).unwrap()),
        )
    }
}

impl From<OffsetDateTime> for Timestamp {
    fn from(value: OffsetDateTime) -> Self {
        Self(value)
    }
}

#[cfg(test)]
mod tests {
    use super::truncate_commit_summary;

    /// Runs the `truncate_commit_summary` filter on `summary`.
    fn truncate(summary: &str) -> String {
        truncate_commit_summary::default()
            .execute(summary, &())
            .unwrap()
    }

    #[test]
    fn short_summary_is_unchanged() {
        assert_eq!(truncate("short"), "short");
    }

    #[test]
    fn long_summary_is_truncated_with_ascii_ellipsis() {
        let input = "a".repeat(81);
        let output = truncate(&input);

        assert_eq!(output.len(), 80);
        assert!(output.ends_with("..."));
    }
}
