//! Conformance of the S3 / R2 driver, run against a local object store that speaks the part
//! of the S3 REST API the OpenDAL adapter exercises: ListObjectsV2, HEAD, GET with `Range`,
//! PUT, CopyObject, DeleteObject(s) and multipart uploads.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::Router;
use bytes::Bytes;
use md5::{Digest, Md5};
use opendal::services::S3;
use opendal::Operator;
use tokio::sync::Mutex;
use x_disk_core::conformance::run_conformance_suite;
use x_disk_core::{StorageDriver, VfsPath};
use x_disk_spec::{DriverCapabilities, DriverKind, EntryKind, VfsError};

use crate::opendal_adapter::OpenDalDriver;

/// Last modification time reported for every object, as S3 XML and as an HTTP date.
const LAST_MODIFIED_XML: &str = "2023-11-14T22:10:00.000Z";
const LAST_MODIFIED_HTTP: &str = "Tue, 14 Nov 2023 22:10:00 GMT";

/// The target key of a multipart upload and the parts received so far.
type S3Upload = (String, BTreeMap<usize, Bytes>);

/// An S3 bucket: object keys mapped to their content, and the multipart uploads in progress.
#[derive(Clone, Default)]
struct MockS3 {
    objects: Arc<Mutex<BTreeMap<String, Bytes>>>,
    /// Upload id -> (target key, part number -> content).
    uploads: Arc<Mutex<HashMap<String, S3Upload>>>,
    next_upload: Arc<AtomicUsize>,
}

impl MockS3 {
    fn router(self) -> Router {
        Router::new()
            .route("/bucket", get(Self::list_objects))
            .route("/bucket/", post(Self::batch_delete))
            .route("/bucket/{*key}", any(Self::object))
            .with_state(self)
    }

    /// The object at `key`, or `404 NoSuchKey`.
    async fn object_at(&self, key: &str) -> Result<Bytes, Response> {
        self.objects
            .lock()
            .await
            .get(key)
            .cloned()
            .ok_or_else(|| not_found(key))
    }

    /// `GET /bucket`: ListObjectsV2 with an optional delimiter and continuation token.
    async fn list_objects(
        State(store): State<MockS3>,
        Query(q): Query<HashMap<String, String>>,
    ) -> Response {
        let prefix = q.get("prefix").cloned().unwrap_or_default();
        let delimiter = q.get("delimiter").cloned().unwrap_or_default();
        let max_keys: usize = q
            .get("max-keys")
            .and_then(|value| value.parse().ok())
            .unwrap_or(1000);
        let after = q.get("continuation-token").cloned().unwrap_or_default();

        // Key-ordered like S3, with the objects below a delimiter rolled up into one prefix.
        let objects = store.objects.lock().await;
        let mut items: BTreeMap<String, Option<u64>> = BTreeMap::new();
        for (key, data) in objects.iter() {
            let Some(rest) = key.strip_prefix(prefix.as_str()) else {
                continue;
            };
            let rolled_up = (!delimiter.is_empty())
                .then(|| rest.find(delimiter.as_str()))
                .flatten()
                .map(|at| format!("{prefix}{}", &rest[..at + delimiter.len()]));
            match rolled_up {
                Some(common) => {
                    items.entry(common).or_insert(None);
                }
                None => {
                    items.insert(key.clone(), Some(data.len() as u64));
                }
            }
        }

        let truncated = following(&items, &after).nth(max_keys).is_some();
        let mut xml = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult><Name>bucket</Name><Prefix>"#,
        );
        xml.push_str(&xml_escape(&prefix));
        xml.push_str(&format!(
            "</Prefix><MaxKeys>{max_keys}</MaxKeys><IsTruncated>{truncated}</IsTruncated>"
        ));
        let mut last_key = None;
        for (key, size) in following(&items, &after).take(max_keys) {
            last_key = Some(key.clone());
            match size {
                Some(size) => xml.push_str(&format!(
                    "<Contents><Key>{}</Key><Size>{size}</Size><ETag>{}</ETag>\
                     <LastModified>{LAST_MODIFIED_XML}</LastModified></Contents>",
                    xml_escape(key),
                    xml_escape(&etag_of(&objects[key]))
                )),
                None => xml.push_str(&format!(
                    "<CommonPrefixes><Prefix>{}</Prefix></CommonPrefixes>",
                    xml_escape(key)
                )),
            }
        }
        if truncated {
            let token = last_key.unwrap_or_default();
            xml.push_str(&format!(
                "<NextContinuationToken>{}</NextContinuationToken>",
                xml_escape(&token)
            ));
        }
        xml.push_str("</ListBucketResult>");
        ([(header::CONTENT_TYPE, "application/xml")], xml).into_response()
    }

    /// `POST /bucket/?delete`: removes every listed key.
    async fn batch_delete(State(store): State<MockS3>, body: Bytes) -> Response {
        let text = String::from_utf8_lossy(&body);
        let mut xml = String::from("<DeleteResult>");
        let mut objects = store.objects.lock().await;
        let mut rest = text.as_ref();
        while let Some((_, tail)) = rest.split_once("<Key>") {
            let Some((key, tail)) = tail.split_once("</Key>") else {
                break;
            };
            objects.remove(key);
            xml.push_str(&format!(
                "<Deleted><Key>{}</Key></Deleted>",
                xml_escape(key)
            ));
            rest = tail;
        }
        xml.push_str("</DeleteResult>");
        ([(header::CONTENT_TYPE, "application/xml")], xml).into_response()
    }

    /// Every `/bucket/{key}` request, dispatched on the method and the query.
    async fn object(
        State(store): State<MockS3>,
        Path(key): Path<String>,
        Query(q): Query<HashMap<String, String>>,
        req: Request,
    ) -> Response {
        let method = req.method().clone();
        let headers = req.headers().clone();
        let body = req.into_body();
        match method {
            Method::HEAD => store.head(&key).await,
            Method::GET => store.get(&key, &headers).await,
            Method::DELETE => match q.get("uploadId") {
                Some(id) => store.abort_upload(&key, id).await,
                None => store.delete(&key).await,
            },
            Method::POST => match q.get("uploadId") {
                Some(id) => store.complete_upload(&key, id, body).await,
                None if q.contains_key("uploads") => store.initiate_upload(&key).await,
                None => StatusCode::BAD_REQUEST.into_response(),
            },
            Method::PUT => {
                if headers.contains_key("x-amz-copy-source") {
                    return store.copy(&key, &headers).await;
                }
                let part = q.get("partNumber").and_then(|value| value.parse().ok());
                match (part, q.get("uploadId")) {
                    (Some(part), Some(id)) => store.upload_part(&key, id, part, body).await,
                    _ => store.put(&key, body).await,
                }
            }
            _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        }
    }

    /// `HEAD /bucket/{key}`.
    async fn head(&self, key: &str) -> Response {
        match self.object_at(key).await {
            Ok(data) => Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_LENGTH, data.len())
                .header(header::ETAG, etag_of(&data))
                .header(header::LAST_MODIFIED, LAST_MODIFIED_HTTP)
                .body(Body::empty())
                .expect("valid head response"),
            Err(response) => response,
        }
    }

    /// `GET /bucket/{key}`, honouring a single `Range: bytes=start-end`.
    async fn get(&self, key: &str, headers: &HeaderMap) -> Response {
        let data = match self.object_at(key).await {
            Ok(data) => data,
            Err(response) => return response,
        };
        let range = headers
            .get(header::RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_range);
        let (start, end) = match range {
            None => (0, data.len()),
            Some((start, _)) if start >= data.len() => {
                return (
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    [(header::CONTENT_RANGE, format!("bytes */{}", data.len()))],
                )
                    .into_response();
            }
            Some((start, end)) => (
                start,
                end.map_or(data.len(), |end| end.saturating_add(1).min(data.len())),
            ),
        };
        // Without a range header this is the whole object, answered as `200`.
        let status = if range.is_some() {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        };
        let mut response = (
            status,
            [(header::CONTENT_TYPE, "application/octet-stream")],
            data.slice(start..end),
        )
            .into_response();
        if range.is_some() {
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                format!("bytes {start}-{}/{}", end - 1, data.len())
                    .parse()
                    .expect("valid content range"),
            );
        }
        response
    }

    /// `PUT /bucket/{key}`: stores the body as the object.
    async fn put(&self, key: &str, body: Body) -> Response {
        let Ok(data) = to_bytes(body, usize::MAX).await else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let etag = etag_of(&data);
        self.objects.lock().await.insert(key.to_string(), data);
        (StatusCode::OK, [(header::ETAG, etag)]).into_response()
    }

    /// `PUT /bucket/{key}` with `x-amz-copy-source`: a server-side copy.
    async fn copy(&self, key: &str, headers: &HeaderMap) -> Response {
        let source = headers
            .get("x-amz-copy-source")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("bucket/"))
            .map(percent_decode)
            .unwrap_or_default();
        let data = match self.object_at(&source).await {
            Ok(data) => data,
            Err(response) => return response,
        };
        self.objects
            .lock()
            .await
            .insert(key.to_string(), data.clone());
        (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/xml")],
            format!(
                "<CopyObjectResult><LastModified>{LAST_MODIFIED_XML}</LastModified>\
                 <ETag>{}</ETag></CopyObjectResult>",
                xml_escape(&etag_of(&data))
            ),
        )
            .into_response()
    }

    /// `DELETE /bucket/{key}`.
    async fn delete(&self, key: &str) -> Response {
        self.objects.lock().await.remove(key);
        StatusCode::NO_CONTENT.into_response()
    }

    /// `POST /bucket/{key}?uploads`.
    async fn initiate_upload(&self, key: &str) -> Response {
        let id = format!(
            "upload-{}",
            self.next_upload.fetch_add(1, Ordering::SeqCst) + 1
        );
        self.uploads
            .lock()
            .await
            .insert(id.clone(), (key.to_string(), BTreeMap::new()));
        (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/xml")],
            format!(
                "<InitiateMultipartUploadResult><Bucket>bucket</Bucket><Key>{}</Key>\
                 <UploadId>{id}</UploadId></InitiateMultipartUploadResult>",
                xml_escape(key)
            ),
        )
            .into_response()
    }

    /// `PUT /bucket/{key}?partNumber=N&uploadId=X`.
    async fn upload_part(&self, key: &str, id: &str, part: usize, body: Body) -> Response {
        let Ok(data) = to_bytes(body, usize::MAX).await else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let mut uploads = self.uploads.lock().await;
        let Some((target, parts)) = uploads.get_mut(id) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if target != key {
            return StatusCode::NOT_FOUND.into_response();
        }
        let etag = etag_of(&data);
        parts.insert(part, data);
        (StatusCode::OK, [(header::ETAG, etag)]).into_response()
    }

    /// `POST /bucket/{key}?uploadId=X`: assembles the listed parts into the object.
    async fn complete_upload(&self, key: &str, id: &str, body: Body) -> Response {
        let Ok(body) = to_bytes(body, usize::MAX).await else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let listed: Vec<String> = String::from_utf8_lossy(&body)
            .split("<Part>")
            .filter_map(|part| part.split_once("<ETag>"))
            .filter_map(|(_, rest)| rest.split_once("</ETag>"))
            .map(|(etag, _)| xml_unescape(etag))
            .collect();
        let Some((target, parts)) = self.uploads.lock().await.remove(id) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if target != key {
            return StatusCode::NOT_FOUND.into_response();
        }
        let mut content = Vec::new();
        for etag in &listed {
            let Some((_, data)) = parts.iter().find(|(_, data)| &etag_of(data) == etag) else {
                return StatusCode::BAD_REQUEST.into_response();
            };
            content.extend_from_slice(data);
        }
        self.objects
            .lock()
            .await
            .insert(key.to_string(), Bytes::from(content));
        (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/xml")],
            format!(
                "<CompleteMultipartUploadResult><Bucket>bucket</Bucket><Key>{}</Key>\
                 <Location>http://bucket/{}</Location><ETag>\"assembled\"</ETag>\
                 </CompleteMultipartUploadResult>",
                xml_escape(key),
                xml_escape(key)
            ),
        )
            .into_response()
    }

    /// `DELETE /bucket/{key}?uploadId=X`.
    async fn abort_upload(&self, _key: &str, id: &str) -> Response {
        self.uploads.lock().await.remove(id);
        StatusCode::NO_CONTENT.into_response()
    }
}

/// The listing items that sort after `token`, the key the previous page ended with.
fn following<'a>(
    items: &'a BTreeMap<String, Option<u64>>,
    token: &'a str,
) -> impl Iterator<Item = (&'a String, &'a Option<u64>)> + 'a {
    items.iter().filter(move |(key, _)| key.as_str() > token)
}

fn not_found(key: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, "application/xml")],
        format!(
            "<Error><Code>NoSuchKey</Code><Message>missing</Message><Resource>{}</Resource></Error>",
            xml_escape(key)
        ),
    )
        .into_response()
}

fn etag_of(data: &[u8]) -> String {
    format!("\"{:x}\"", Md5::digest(data))
}

/// `Range: bytes=start-end` / `bytes=start-`.
fn parse_range(value: &str) -> Option<(usize, Option<usize>)> {
    let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
    Some((start.parse().ok()?, end.parse().ok()))
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn xml_unescape(text: &str) -> String {
    text.replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Decodes the `%XX` sequences OpenDAL leaves in header values.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
            if let Some(byte) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn s3_driver_against(store: MockS3) -> OpenDalDriver {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock s3");
    let addr = listener.local_addr().unwrap();
    let app = store.router();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let builder = S3::default()
        .endpoint(&format!("http://{addr}"))
        .bucket("bucket")
        .region("auto")
        .access_key_id("test-ak")
        .secret_access_key("test-sk")
        .disable_config_load();
    let op = Operator::new(builder).expect("valid s3 config").finish();
    OpenDalDriver::new(
        "s3-conformance",
        DriverKind::S3,
        op,
        DriverCapabilities {
            supports_direct_link: false,
            supports_write: true,
            supports_range_read: true,
            case_insensitive: false,
        },
    )
}

#[tokio::test]
async fn s3_driver_passes_vfs_conformance() {
    let store = MockS3::default();
    let driver = s3_driver_against(store.clone()).await;
    run_conformance_suite(&driver).await;

    // Buckets written by other tools hold prefixes without a marker object; they are
    // directories all the same.
    store.objects.lock().await.insert(
        "implied/inside.txt".to_string(),
        Bytes::from_static(b"inside"),
    );
    let implied = VfsPath::parse("/implied").unwrap();
    let meta = driver.stat(&implied).await.unwrap();
    assert_eq!((meta.kind, meta.size), (EntryKind::Directory, 0));
    let inside = VfsPath::parse("/implied/inside.txt").unwrap();
    assert_eq!(driver.stat(&inside).await.unwrap().size, 6);
    let entries = driver.list(&implied).await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "inside.txt");

    driver.delete(&implied).await.unwrap();
    assert!(matches!(
        driver.stat(&inside).await,
        Err(VfsError::NotFound(_))
    ));
    assert!(store.objects.lock().await.is_empty());
}
