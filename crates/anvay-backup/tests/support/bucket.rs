//! Stands in for S3, with as much of it as is used. It knows who asks, but checks no
//! signature. Each bucket is a folder with a file for each object, so that a test can change
//! them in the same way as those of a place that is a folder.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write;
use std::fs;
use std::path::{Path as FilePath, PathBuf};
use std::sync::{Arc, Mutex};

use anvay_backup::{Keys, Places, Urls};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use super::files;

#[derive(Default)]
struct Objects {
    /// Has a folder for each bucket.
    root: PathBuf,
    parts: HashMap<String, BTreeMap<u32, Bytes>>,
    uploads: usize,
    /// Which key asked for which bucket.
    asked: Vec<(String, String)>,
    /// The only keys and tokens that a bucket takes, and how often others were refused.
    only: HashMap<String, Vec<(String, String)>>,
    refused: usize,
    down: bool,
    refuse_parts: bool,
    /// Fail the next writes under this name although they work.
    lose: Option<String>,
    /// Leave keys with this end out of the next list.
    leave_out: Option<String>,
}

#[derive(Clone)]
pub struct Bucket(Arc<Mutex<Objects>>);

/// The address of one that runs until this is dropped.
pub struct Running {
    pub address: String,
    _end: oneshot::Sender<()>,
}

impl Bucket {
    pub fn new(root: &FilePath) -> Self {
        Self(Arc::new(Mutex::new(Objects { root: root.to_owned(), ..Objects::default() })))
    }

    /// Starts it on a thread of its own, as if on another machine.
    pub fn start(&self) -> Running {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/{bucket}", any(answer))
            .route("/{bucket}/{*key}", any(answer))
            .layer(DefaultBodyLimit::disable())
            .with_state(self.clone());
        let (end, ended) = oneshot::channel::<()>();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        std::thread::spawn(move || {
            runtime.block_on(async {
                let listener = TcpListener::from_std(listener).unwrap();
                tokio::select! {
                    served = async { axum::serve(listener, app).await } => served.unwrap(),
                    _ = ended => {}
                }
            });
        });
        Running { address, _end: end }
    }

    /// Fails every request from now on, or none.
    pub fn set_down(&self, down: bool) {
        self.0.lock().unwrap().down = down;
    }

    /// Takes only these keys with their tokens from now on, like a service once others have ended.
    pub fn take_only(&self, bucket: &str, keys: &[(String, String)]) {
        self.0.lock().unwrap().only.insert(bucket.to_owned(), keys.to_vec());
    }

    /// How many requests had other keys.
    pub fn refused(&self) -> usize {
        self.0.lock().unwrap().refused
    }

    /// Refuses every part of an upload from now on, or none.
    pub fn refuse_parts(&self, refuse: bool) {
        self.0.lock().unwrap().refuse_parts = refuse;
    }

    /// How many uploads were neither completed nor given up.
    pub fn unfinished(&self) -> usize {
        self.0.lock().unwrap().parts.len()
    }

    /// The next write to this bucket works, but its answer is lost.
    pub fn lose_answer(&self, bucket: &str) {
        self.0.lock().unwrap().lose = Some(bucket.to_owned());
    }

    /// The next list has no keys with this end, as if they came right after it.
    pub fn leave_out(&self, end: &str) {
        self.0.lock().unwrap().leave_out = Some(end.to_owned());
    }

    pub fn asked(&self) -> Vec<(String, String)> {
        self.0.lock().unwrap().asked.clone()
    }
}

/// Three buckets there, each with a key of its own.
pub fn places(at: &str, data_dir: &FilePath) -> Arc<Places> {
    let place = |name: &str| Some((format!("s3://{name}/shop"), keys(&format!("{name}-key"), at)));
    let (backup, ledger, mark) = (place("checkpoints"), place("ledger"), place("mark"));
    Arc::new(Places::new(Urls { backup, ledger, mark }, data_dir).unwrap().unwrap())
}

pub fn keys(id: &str, endpoint: &str) -> Keys {
    Keys {
        id: Some(id.to_owned()),
        secret: Some("synthetic".to_owned()),
        region: Some("eu-test-1".to_owned()),
        endpoint: Some(endpoint.to_owned()),
        token: None,
        file: None,
    }
}

async fn answer(
    State(Bucket(objects)): State<Bucket>, method: Method, Path(path): Path<Vec<String>>,
    Query(query): Query<HashMap<String, String>>, headers: HeaderMap, body: Bytes,
) -> Response {
    let mut objects = objects.lock().unwrap();
    let signed = headers["authorization"].to_str().unwrap();
    let id = signed.split("Credential=").nth(1).unwrap().split('/').next().unwrap().to_owned();
    let token = headers.get("x-amz-security-token").map_or("", |token| token.to_str().unwrap());
    let only = objects.only.get(&path[0]);
    if only.is_some_and(|only| !only.contains(&(id.clone(), token.to_owned()))) {
        objects.refused += 1;
        // With both in it, as some services do.
        return (StatusCode::FORBIDDEN, format!("ExpiredToken {id} {token}")).into_response();
    }
    objects.asked.push((id, path[0].clone()));
    if objects.down {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let refused = |_| StatusCode::FORBIDDEN.into_response();
    objects.answer(&method, &path, &query, &headers, body).unwrap_or_else(refused)
}

impl Objects {
    fn answer(
        &mut self, method: &Method, path: &[String], query: &HashMap<String, String>,
        headers: &HeaderMap, body: Bytes,
    ) -> std::io::Result<Response> {
        let bucket = self.root.join(&path[0]);
        if !bucket.try_exists()? {
            return Ok((StatusCode::NOT_FOUND, "NoSuchBucket").into_response());
        }
        fs::read_dir(&bucket)?;
        let Some(key) = path.get(1) else { return self.list(&bucket, query) };
        let file = bucket.join(key);
        if let Some(upload) = query.get("uploadId") {
            return self.part(method, &file, upload, query, body);
        }
        match *method {
            Method::POST => Ok(self.begin()),
            Method::PUT if headers.contains_key("if-none-match") && file.is_file() => {
                Ok(StatusCode::PRECONDITION_FAILED.into_response())
            }
            Method::PUT => self.put(&path[0], &file, &body),
            Method::DELETE => delete(&bucket, &file),
            _ if !file.try_exists()? => Ok(StatusCode::NOT_FOUND.into_response()),
            _ => {
                let headers =
                    [("etag", "\"tag\""), ("last-modified", "Sat, 26 Dec 2026 10:00:00 GMT")];
                Ok((headers, fs::read(file)?).into_response())
            }
        }
    }

    fn put(&mut self, bucket: &str, file: &FilePath, body: &[u8]) -> std::io::Result<Response> {
        store(file, body)?;
        if self.lose.take_if(|lose| *lose == bucket).is_some() {
            // Like this, it is not sent again. The text has a key in it, as some have.
            return Ok((StatusCode::BAD_REQUEST, "lost for mark-key").into_response());
        }
        Ok([("etag", "\"tag\"")].into_response())
    }

    fn begin(&mut self) -> Response {
        self.uploads += 1;
        let id = format!("upload-{}", self.uploads);
        self.parts.insert(id.clone(), BTreeMap::new());
        format!(
            "<InitiateMultipartUploadResult><Bucket>x</Bucket><Key>x</Key>\
             <UploadId>{id}</UploadId></InitiateMultipartUploadResult>"
        )
        .into_response()
    }

    fn part(
        &mut self, method: &Method, file: &FilePath, upload: &str, query: &HashMap<String, String>,
        body: Bytes,
    ) -> std::io::Result<Response> {
        if *method == Method::PUT {
            if self.refuse_parts {
                return Ok(StatusCode::BAD_REQUEST.into_response());
            }
            let number = query["partNumber"].parse().unwrap();
            self.parts.get_mut(upload).unwrap().insert(number, body);
            return Ok([("etag", "\"part\"")].into_response());
        }
        let parts = self.parts.remove(upload).unwrap();
        if *method == Method::DELETE {
            return Ok(StatusCode::NO_CONTENT.into_response());
        }
        let whole: Vec<u8> = parts.into_values().flatten().collect();
        store(file, &whole)?;
        let done = "<CompleteMultipartUploadResult><Location>x</Location><Bucket>x</Bucket>\
                    <Key>x</Key><ETag>\"tag\"</ETag></CompleteMultipartUploadResult>";
        Ok(done.into_response())
    }

    fn list(
        &mut self, bucket: &FilePath, query: &HashMap<String, String>,
    ) -> std::io::Result<Response> {
        let prefix = query.get("prefix").map_or("", String::as_str);
        // Only what is there, and in the order of the keys, not of the folders.
        let within = bucket.join(prefix);
        let found = if within.try_exists()? { files(&within) } else { Vec::new() };
        let key = |file: &PathBuf| file.strip_prefix(bucket).unwrap().to_str().unwrap().to_owned();
        let mut found: Vec<_> = found.iter().map(|file| (key(file), file)).collect();
        found.sort_unstable();
        let is_there = |end: &mut String| found.iter().any(|(key, _)| key.ends_with(end.as_str()));
        if let Some(end) = self.leave_out.take_if(is_there) {
            found.retain(|(key, _)| !key.ends_with(&end));
        }
        if let Some(after) = query.get("start-after") {
            found.retain(|(key, _)| key > after);
        }
        let mut text = "<ListBucketResult><IsTruncated>false</IsTruncated>".to_owned();
        for (key, file) in found {
            let size = fs::metadata(file)?.len();
            write!(
                text,
                "<Contents><Key>{key}</Key><Size>{size}</Size><ETag>\"tag\"</ETag>\
                 <LastModified>2026-12-26T10:00:00.000Z</LastModified></Contents>"
            )
            .unwrap();
        }
        Ok((text + "</ListBucketResult>").into_response())
    }
}

fn store(file: &FilePath, bytes: &[u8]) -> std::io::Result<()> {
    fs::create_dir_all(file.parent().unwrap())?;
    fs::write(file, bytes)
}

/// Also takes away the folders that are empty then, since a bucket has none.
fn delete(bucket: &FilePath, file: &FilePath) -> std::io::Result<Response> {
    if file.try_exists()? {
        fs::remove_file(file)?;
        let above = file.ancestors().skip(1).take_while(|folder| *folder != bucket);
        above.into_iter().take_while(|folder| fs::remove_dir(folder).is_ok()).for_each(drop);
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}
