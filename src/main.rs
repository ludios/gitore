#![deny(clippy::pedantic)]

use std::{
    borrow::Cow,
    fmt::{Display, Formatter},
    future::IntoFuture,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    str::FromStr,
    sync::{
        Arc, Mutex, OnceLock,
        mpsc::{RecvTimeoutError, TrySendError},
    },
    time::Duration,
};

use anyhow::Context;
use askama::Template;
use axum::{
    Extension, Router,
    body::Body,
    http,
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use clap::Parser;
use const_format::formatcp;
use database::schema::SCHEMA_VERSION;
use rocksdb::{Options, SliceTransform};
use serde::Serialize;
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
    sync::oneshot,
};
use tower_http::{cors::CorsLayer, timeout::TimeoutLayer};
use tower_layer::layer_fn;
use tracing::{error, info, instrument, level_filters::LevelFilter, warn};
use tracing_subscriber::{
    EnvFilter, fmt::format::FmtSpan, layer::SubscriberExt, util::SubscriberInitExt,
};
use xxhash_rust::const_xxh3;

use crate::{
    database::schema::prefixes::{
        COMMIT_COUNT_FAMILY, COMMIT_FAMILY, REFERENCE_FAMILY, REPOSITORY_FAMILY, TAG_FAMILY,
    },
    git::Git,
    layers::logger::LoggingMiddleware,
    syntax_highlight::prime_highlighters,
    theme::Theme,
};

mod database;
mod git;
mod layers;
mod methods;
mod syntax_highlight;
mod theme;

const CRATE_VERSION: &str = clap::crate_version!();

const GLOBAL_CSS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/statics/css/style.css"));
const GLOBAL_CSS_HASH: &str = const_hex::Buffer::<16, false>::new()
    .const_format(&const_xxh3::xxh3_128(GLOBAL_CSS).to_be_bytes())
    .as_str();

static HIGHLIGHT_CSS_HASH: OnceLock<Box<str>> = OnceLock::new();
static DARK_HIGHLIGHT_CSS_HASH: OnceLock<Box<str>> = OnceLock::new();

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct ScanProgressSnapshot {
    pub in_progress: bool,
    pub phase: &'static str,
    pub repositories_total: u64,
    pub repositories_completed: u64,
    pub current_repository: Option<String>,
    pub current_reference: Option<String>,
    pub current_reference_commits_total: Option<u64>,
    pub current_reference_commits_processed: Option<u64>,
    pub current_reference_commits_written: Option<u64>,
}

impl Default for ScanProgressSnapshot {
    fn default() -> Self {
        Self {
            in_progress: false,
            phase: "idle",
            repositories_total: 0,
            repositories_completed: 0,
            current_repository: None,
            current_reference: None,
            current_reference_commits_total: None,
            current_reference_commits_processed: None,
            current_reference_commits_written: None,
        }
    }
}

#[derive(Debug, Default)]
pub struct IndexStatus {
    progress: Mutex<ScanProgressSnapshot>,
}

impl IndexStatus {
    pub fn snapshot(&self) -> ScanProgressSnapshot {
        self.lock().clone()
    }

    pub fn start_run(&self) {
        self.update(|progress| {
            *progress = ScanProgressSnapshot {
                in_progress: true,
                phase: "starting",
                ..ScanProgressSnapshot::default()
            };
        });
    }

    pub fn finish_run(&self) {
        self.update(|progress| *progress = ScanProgressSnapshot::default());
    }

    pub fn begin_phase(&self, phase: &'static str, repositories_total: u64) {
        self.update(|progress| {
            progress.in_progress = true;
            progress.phase = phase;
            progress.repositories_total = repositories_total;
            progress.repositories_completed = 0;
            progress.current_repository = None;
            progress.current_reference = None;
            progress.current_reference_commits_total = None;
            progress.current_reference_commits_processed = None;
            progress.current_reference_commits_written = None;
        });
    }

    pub fn begin_repository(&self, repository: &str) {
        self.update(|progress| {
            progress.current_repository = Some(repository.to_string());
            progress.current_reference = None;
            progress.current_reference_commits_total = None;
            progress.current_reference_commits_processed = None;
            progress.current_reference_commits_written = None;
        });
    }

    pub fn finish_repository(&self) {
        self.update(|progress| {
            progress.repositories_completed += 1;
            progress.current_repository = None;
            progress.current_reference = None;
            progress.current_reference_commits_total = None;
            progress.current_reference_commits_processed = None;
            progress.current_reference_commits_written = None;
        });
    }

    pub fn begin_reference(&self, reference: &str, total_commits: u64) {
        self.update(|progress| {
            progress.current_reference = Some(reference.to_string());
            progress.current_reference_commits_total = Some(total_commits);
            progress.current_reference_commits_processed = Some(0);
            progress.current_reference_commits_written = Some(0);
        });
    }

    pub fn update_reference_progress(&self, processed_commits: u64, written_commits: u64) {
        self.update(|progress| {
            progress.current_reference_commits_processed = Some(processed_commits);
            progress.current_reference_commits_written = Some(written_commits);
        });
    }

    pub fn clear_reference(&self) {
        self.update(|progress| {
            progress.current_reference = None;
            progress.current_reference_commits_total = None;
            progress.current_reference_commits_processed = None;
            progress.current_reference_commits_written = None;
        });
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ScanProgressSnapshot> {
        self.progress
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn update(&self, update: impl FnOnce(&mut ScanProgressSnapshot)) {
        update(&mut self.lock());
    }
}

#[derive(Parser, Debug)]
#[clap(author, version, about)]
pub struct Args {
    /// The path in which your bare Git repositories reside (will be scanned recursively)
    #[clap(short, long, env = "SCAN_PATH", value_parser)]
    scan_path: PathBuf,
    /// The socket address to bind to (eg. 0.0.0.0:3333)
    #[clap(short, long, env="BIND_ADDRESS", default_value_t = SocketAddr::new(IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 1)), 8080), value_parser)]
    bind_address: SocketAddr,
    /// Path to a directory in which the `RocksDB` database should be stored, will be created if it doesn't already exist
    /// The `RocksDB` database is very quick to generate, so this can be pointed to temporary storage
    #[clap(short, long, env = "DB_STORE", value_parser)]
    db_store: PathBuf,
    /// Optional path (relative to cwd) to a plain text file containing a list of repositories relative to the `scan_path`
    /// that are allowed to be exposed by gitore.
    #[clap(long, env = "REPOSITORY_LIST")]
    repository_list: Option<PathBuf>,
    /// How long the indexer waits after it finishes a pass before it starts the next one (eg.
    /// "60s"), or "never" to index only at startup and on SIGHUP
    #[clap(long, env="REFRESH_INTERVAL", default_value_t = RefreshInterval::Duration(Duration::from_secs(300)))]
    refresh_interval: RefreshInterval,
    /// Configures the request timeout.
    #[clap(long, env="REQUEST_TIMEOUT", default_value_t = Duration::from_secs(10).into())]
    request_timeout: humantime::Duration,
    /// Configure an optional bug tracker prefix URL to link ticket numbers to (#XYZ)
    #[clap(long, env = "BUG_TRACKER_PREFIX")]
    bug_tracker_prefix: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub enum RefreshInterval {
    Never,
    Duration(Duration),
}

impl Display for RefreshInterval {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Never => write!(f, "never"),
            Self::Duration(s) => write!(f, "{}", humantime::format_duration(*s)),
        }
    }
}

impl FromStr for RefreshInterval {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s == "never" {
            Ok(Self::Never)
        } else if let Ok(v) = humantime::parse_duration(s) {
            Ok(Self::Duration(v))
        } else {
            Err("must be seconds, a human readable duration (eg. '10m') or 'never'")
        }
    }
}

#[tokio::main]
#[allow(clippy::too_many_lines)]
async fn main() -> Result<(), anyhow::Error> {
    let args: Args = Args::parse();

    let logger_layer = tracing_subscriber::fmt::layer().with_span_events(FmtSpan::CLOSE);
    let env_filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env()?;

    tracing_subscriber::registry()
        .with(env_filter)
        .with(logger_layer)
        .init();

    let db = open_db(&args.db_store)?;
    let index_status = Arc::new(IndexStatus::default());

    let indexer_stopped = run_indexer(
        db.clone(),
        args.scan_path.clone(),
        args.repository_list.clone(),
        args.refresh_interval,
        index_status.clone(),
    );

    let css = {
        let theme = basic_toml::from_str::<Theme>(include_str!("../themes/github_light.toml"))
            .unwrap()
            .build_css();
        let css = Box::leak(
            format!("@media (prefers-color-scheme: light){{{theme}}}")
                .into_boxed_str()
                .into_boxed_bytes(),
        );
        HIGHLIGHT_CSS_HASH.set(build_asset_hash(css)).unwrap();
        css
    };

    let dark_css = {
        let theme = basic_toml::from_str::<Theme>(include_str!("../themes/onedark.toml"))
            .unwrap()
            .build_css();
        let css = Box::leak(
            format!("@media (prefers-color-scheme: dark){{{theme}}}")
                .into_boxed_str()
                .into_boxed_bytes(),
        );
        DARK_HIGHLIGHT_CSS_HASH.set(build_asset_hash(css)).unwrap();
        css
    };

    let static_favicon = |content: &'static [u8]| {
        move || async move {
            let mut resp = Response::new(Body::from(content));
            resp.headers_mut().insert(
                http::header::CONTENT_TYPE,
                HeaderValue::from_static("image/x-icon"),
            );
            resp
        }
    };

    let static_css = |content: &'static [u8]| {
        move || async move {
            let mut resp = Response::new(Body::from(content));
            resp.headers_mut().insert(
                http::header::CONTENT_TYPE,
                HeaderValue::from_static("text/css"),
            );
            resp
        }
    };

    info!("Priming highlighters...");
    prime_highlighters();
    info!("Server starting up...");

    let app = Router::new()
        .route("/", get(methods::index::handle))
        .route(
            formatcp!("/style-{}.css", GLOBAL_CSS_HASH),
            get(static_css(GLOBAL_CSS)),
        )
        .route(
            &format!("/highlight-{}.css", HIGHLIGHT_CSS_HASH.get().unwrap()),
            get(static_css(css)),
        )
        .route(
            &format!(
                "/highlight-dark-{}.css",
                DARK_HIGHLIGHT_CSS_HASH.get().unwrap()
            ),
            get(static_css(dark_css)),
        )
        .route(
            "/favicon.ico",
            get(static_favicon(include_bytes!("../statics/favicon.ico"))),
        )
        .route(
            "/robots.txt",
            get(format!(
                "User-agent: *\nContent-Usage: ai=n\nDisallow: /\nDisallowAITraining: /\n"
            )),
        )
        .route("/api/scan-status", get(methods::api::scan_status))
        .fallback(methods::repo::service)
        .layer(TimeoutLayer::with_status_code(
            StatusCode::SERVICE_UNAVAILABLE,
            args.request_timeout.into(),
        ))
        .layer(layer_fn(LoggingMiddleware))
        .layer(Extension(index_status))
        .layer(Extension(Arc::new(Git::new())))
        .layer(Extension(db))
        .layer(Extension(Arc::new(args.scan_path)))
        .layer(CorsLayer::new());

    let listener = TcpListener::bind(&args.bind_address).await?;
    let app = app.into_make_service_with_connect_info::<SocketAddr>();
    let server = axum::serve(listener, app).into_future();

    tokio::select! {
        res = server => res.context("failed to run server"),
        () = indexer_stopped => Err(anyhow::anyhow!("the indexing thread has stopped")),
        _ = tokio::signal::ctrl_c() => {
            info!("Received ctrl-c, shutting down");
            Ok(())
        }
    }
}

/// The size of `RocksDB`'s cache of open SST files. `RocksDB` holds more files open than this only
/// while iterators and compactions are using them. Without a limit, it keeps every SST file of
/// the database open, and a process that systemd starts may have only 1024 open files unless
/// its unit says otherwise. A flush that can't open the SST file that it has just written leaves
/// `RocksDB` failing every write.
const MAX_OPEN_SST_FILES: i32 = 256;

/// Opens the database in the directory `path`, creating it if it doesn't exist. If the database
/// was written with another schema version, deletes all of its contents first.
fn open_db(path: &Path) -> Result<Arc<rocksdb::DB>, anyhow::Error> {
    loop {
        let mut db_options = Options::default();
        db_options.create_missing_column_families(true);
        db_options.create_if_missing(true);
        db_options.set_max_open_files(MAX_OPEN_SST_FILES);
        // The indexer writes without a write-ahead log. This makes a flush write all the column
        // families or none, so that after a crash a branch's commit count still matches its
        // commits.
        db_options.set_atomic_flush(true);

        let mut commit_family_options = Options::default();
        commit_family_options.set_prefix_extractor(SliceTransform::create(
            "commit_prefix",
            |input| memchr::memchr(b'\0', input).map_or(input, |idx| &input[..idx]),
            None,
        ));

        let mut tag_family_options = Options::default();
        tag_family_options.set_prefix_extractor(SliceTransform::create_fixed_prefix(
            std::mem::size_of::<u64>(),
        )); // repository id prefix

        let mut families = vec![
            (COMMIT_FAMILY.to_string(), commit_family_options),
            (REPOSITORY_FAMILY.to_string(), Options::default()),
            (TAG_FAMILY.to_string(), tag_family_options),
            (REFERENCE_FAMILY.to_string(), Options::default()),
            (COMMIT_COUNT_FAMILY.to_string(), Options::default()),
        ];

        // RocksDB opens a database for writing only if every one of its column families is
        // named, and a database with an older schema can have column families that this schema
        // lacks. `list_cf` fails if the database doesn't exist yet, and then there aren't any.
        for name in rocksdb::DB::list_cf(&db_options, path).unwrap_or_default() {
            if !families.iter().any(|(known, _)| *known == name) {
                families.push((name, Options::default()));
            }
        }

        let db = rocksdb::DB::open_cf_with_opts(&db_options, path, families)?;

        let needs_schema_regen = match db.get("schema_version")? {
            Some(v) if v.as_slice() != SCHEMA_VERSION.as_bytes() => Some(Some(v)),
            Some(_) => None,
            None => {
                db.put("schema_version", SCHEMA_VERSION)?;
                None
            }
        };

        if let Some(version) = needs_schema_regen {
            let old_version = version
                .as_deref()
                .map_or(Cow::Borrowed("unknown"), String::from_utf8_lossy);

            warn!("Clearing outdated database ({old_version} != {SCHEMA_VERSION})");

            drop(db);
            rocksdb::DB::destroy(&Options::default(), path)?;
        } else {
            break Ok(Arc::new(db));
        }
    }
}

/// Runs the indexer in a thread of its own: one pass now, and then one pass each time that a
/// SIGHUP arrives or, unless `refresh_interval` is `Never`, `refresh_interval` passes with the
/// indexer idle. SIGHUPs that arrive during a pass start only one more pass.
///
/// `scan_path`, `repository_list` and `index_status` are what `indexer::run` takes, and `db` is
/// the database that it fills.
///
/// Returns once the indexing thread has stopped, which only a panic in it causes.
async fn run_indexer(
    db: Arc<rocksdb::DB>,
    scan_path: PathBuf,
    repository_list: Option<PathBuf>,
    refresh_interval: RefreshInterval,
    index_status: Arc<IndexStatus>,
) {
    let (sighup_send, sighup_recv) = std::sync::mpsc::sync_channel::<()>(1);
    let (stopped_send, stopped_recv) = oneshot::channel::<()>();

    std::thread::spawn(move || {
        struct IndexGuard<'a>(&'a IndexStatus);

        impl Drop for IndexGuard<'_> {
            fn drop(&mut self) {
                self.0.finish_run();
            }
        }

        // Dropped when this thread stops, which wakes `stopped_recv`.
        let _stopped_send = stopped_send;

        loop {
            info!("Running periodic index");
            {
                index_status.start_run();
                let _guard = IndexGuard(&index_status);
                let result = crate::database::indexer::run(
                    &scan_path,
                    repository_list.as_deref(),
                    &db,
                    &index_status,
                );
                match result {
                    Ok(()) => info!("Finished periodic index"),
                    Err(error) => error!("The index update ended early: {error:#}"),
                }
            }

            // The interval starts when a pass ends. If it started when a pass starts, passes that
            // take longer than the interval would run back to back.
            let woken = match refresh_interval {
                RefreshInterval::Never => sighup_recv.recv().map_err(RecvTimeoutError::from),
                RefreshInterval::Duration(interval) => sighup_recv.recv_timeout(interval),
            };
            if woken == Err(RecvTimeoutError::Disconnected) {
                // The runtime is shutting down.
                break;
            }
        }
    });

    tokio::spawn(async move {
        let mut sighup = signal(SignalKind::hangup()).expect("could not subscribe to sighup");
        while sighup.recv().await.is_some() {
            // A full channel already holds the wake-up for the pass that this SIGHUP asks for.
            if let Err(TrySendError::Disconnected(())) = sighup_send.try_send(()) {
                break;
            }
        }
    });

    let _ = stopped_recv.await;
}

#[must_use]
pub fn build_asset_hash(v: &[u8]) -> Box<str> {
    let hasher = const_xxh3::xxh3_128(v);
    let out = const_hex::encode(hasher.to_be_bytes());
    Box::from(out)
}

pub struct TemplateResponse<T> {
    template: T,
}

impl<T: Template> IntoResponse for TemplateResponse<T> {
    #[instrument(skip_all)]
    fn into_response(self) -> Response {
        match self.template.render() {
            Ok(body) => {
                let headers = [(
                    http::header::CONTENT_TYPE,
                    HeaderValue::from_static("text/html; charset=utf-8"),
                )];

                (headers, body).into_response()
            }
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    }
}

pub fn into_response<T: Template>(template: T) -> impl IntoResponse {
    TemplateResponse { template }
}

pub enum ResponseEither<A, B> {
    Left(A),
    Right(B),
}

impl<A: IntoResponse, B: IntoResponse> IntoResponse for ResponseEither<A, B> {
    fn into_response(self) -> Response {
        match self {
            Self::Left(a) => a.into_response(),
            Self::Right(b) => b.into_response(),
        }
    }
}

#[cfg(test)]
mod test {
    use rocksdb::Options;

    use super::{SCHEMA_VERSION, open_db};

    #[test]
    fn open_db_clears_a_database_with_another_schema() {
        let path = std::env::temp_dir().join(format!("gitore-db-test-{}", uuid::Uuid::new_v4()));

        // An older schema's database, with a column family that this schema lacks.
        let mut options = Options::default();
        options.create_if_missing(true);
        options.create_missing_column_families(true);
        let old = rocksdb::DB::open_cf(&options, &path, ["tree_item"]).unwrap();
        old.put("schema_version", "0").unwrap();
        old.put("leftover", "x").unwrap();
        drop(old);

        let db = open_db(&path).unwrap();
        assert_eq!(
            db.get("schema_version").unwrap().as_deref(),
            Some(SCHEMA_VERSION.as_bytes())
        );
        assert_eq!(db.get("leftover").unwrap(), None);
        assert!(db.cf_handle("tree_item").is_none());
        db.put("kept", "x").unwrap();
        drop(db);

        // The same schema's database is opened as it is.
        let db = open_db(&path).unwrap();
        assert_eq!(db.get("kept").unwrap().as_deref(), Some(b"x".as_slice()));
        drop(db);

        std::fs::remove_dir_all(&path).unwrap();
    }
}
