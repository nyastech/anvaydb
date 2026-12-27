//! Stands in for S3, with as much of it as is used. It knows who asks, but checks no
//! signature.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write;
use std::sync::{Arc, Mutex};

use anvay_backup::{Keys, Places, Urls};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use tokio::net::TcpListener;

#[derive(Default)]
struct Objects {
    /// By bucket and key.
    stored: BTreeMap<(String, String), Bytes>,
    parts: HashMap<String, BTreeMap<u32, Bytes>>,
    uploads: usize,
    /// Which key asked for which bucket.
    asked: Vec<(String, String)>,
    down: bool,
    refuse_parts: bool,
    /// Fail the next writes under this name although they work.
    lose: Option<String>,
    /// Leave keys with this end out of the next list.
    leave_out: Option<String>,
}

#[derive(Clone, Default)]
pub struct Bucket(Arc<Mutex<Objects>>);

impl Bucket {
    /// Starts it, and returns its address.
    pub async fn start(&self) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route("/{bucket}", any(answer))
            .route("/{bucket}/{*key}", any(answer))
            .with_state(self.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        address
    }

    /// Fails every request from now on, or none.
    pub fn set_down(&self, down: bool) {
        self.0.lock().unwrap().down = down;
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
pub fn places(at: &str, data_dir: &std::path::Path) -> Arc<Places> {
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
    }
}

async fn answer(
    State(Bucket(objects)): State<Bucket>, method: Method, Path(path): Path<Vec<String>>,
    Query(query): Query<HashMap<String, String>>, headers: HeaderMap, body: Bytes,
) -> Response {
    let bucket = path[0].clone();
    let place = (bucket.clone(), path.get(1).cloned().unwrap_or_default());
    let mut objects = objects.lock().unwrap();
    let signed = headers["authorization"].to_str().unwrap();
    let id = signed.split("Credential=").nth(1).unwrap().split('/').next().unwrap().to_owned();
    objects.asked.push((id, bucket));
    if objects.down {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if let Some(upload) = query.get("uploadId") {
        return part(&mut objects, &method, place, upload, &query, body);
    }
    match method {
        Method::POST => begin(&mut objects, &place),
        Method::PUT => {
            if headers.contains_key("if-none-match") && objects.stored.contains_key(&place) {
                return StatusCode::PRECONDITION_FAILED.into_response();
            }
            put(&mut objects, place, body)
        }
        Method::DELETE => {
            objects.stored.remove(&place);
            StatusCode::NO_CONTENT.into_response()
        }
        _ if place.1.is_empty() => list(&mut objects, &place.0, &query),
        _ => objects.stored.get(&place).map_or_else(
            || StatusCode::NOT_FOUND.into_response(),
            |bytes| {
                let headers =
                    [("etag", "\"tag\""), ("last-modified", "Sat, 26 Dec 2026 10:00:00 GMT")];
                (headers, bytes.clone()).into_response()
            },
        ),
    }
}

fn put(objects: &mut Objects, place: (String, String), body: Bytes) -> Response {
    let lost = objects.lose.take_if(|bucket| *bucket == place.0).is_some();
    objects.stored.insert(place, body);
    if lost {
        // Like this, it is not sent again. The text has a key in it, as some have.
        return (StatusCode::BAD_REQUEST, "lost for mark-key").into_response();
    }
    [("etag", "\"tag\"")].into_response()
}

fn begin(objects: &mut Objects, (bucket, key): &(String, String)) -> Response {
    objects.uploads += 1;
    let id = format!("upload-{}", objects.uploads);
    objects.parts.insert(id.clone(), BTreeMap::new());
    format!(
        "<InitiateMultipartUploadResult><Bucket>{bucket}</Bucket><Key>{key}</Key>\
         <UploadId>{id}</UploadId></InitiateMultipartUploadResult>"
    )
    .into_response()
}

fn part(
    objects: &mut Objects, method: &Method, place: (String, String), upload: &str,
    query: &HashMap<String, String>, body: Bytes,
) -> Response {
    if *method == Method::PUT {
        if objects.refuse_parts {
            return StatusCode::BAD_REQUEST.into_response();
        }
        let number = query["partNumber"].parse().unwrap();
        objects.parts.get_mut(upload).unwrap().insert(number, body);
        return [("etag", "\"part\"")].into_response();
    }
    let parts = objects.parts.remove(upload).unwrap();
    if *method == Method::DELETE {
        return StatusCode::NO_CONTENT.into_response();
    }
    let whole: Vec<u8> = parts.into_values().flatten().collect();
    let (bucket, key) = place.clone();
    objects.stored.insert(place, whole.into());
    format!(
        "<CompleteMultipartUploadResult><Location>x</Location><Bucket>{bucket}</Bucket>\
         <Key>{key}</Key><ETag>\"tag\"</ETag></CompleteMultipartUploadResult>"
    )
    .into_response()
}

fn list(objects: &mut Objects, bucket: &str, query: &HashMap<String, String>) -> Response {
    let (prefix, after) = (query.get("prefix"), query.get("start-after"));
    let keys: Vec<_> = objects.stored.keys().filter(|(within, _)| within == bucket).collect();
    let is_there = |end: &mut String| keys.iter().any(|(_, key)| key.ends_with(end.as_str()));
    let left_out = objects.leave_out.take_if(is_there);
    let fits = |key: &String| {
        left_out.as_ref().is_none_or(|end| !key.ends_with(end))
            && prefix.is_none_or(|prefix| key.starts_with(prefix))
            && after.is_none_or(|after| key > after)
    };
    let mut text = "<ListBucketResult><IsTruncated>false</IsTruncated>".to_owned();
    for ((within, key), bytes) in &objects.stored {
        if within == bucket && fits(key) {
            let size = bytes.len();
            write!(
                text,
                "<Contents><Key>{key}</Key><Size>{size}</Size><ETag>\"tag\"</ETag>\
                 <LastModified>2026-12-26T10:00:00.000Z</LastModified></Contents>"
            )
            .unwrap();
        }
    }
    (text + "</ListBucketResult>").into_response()
}
