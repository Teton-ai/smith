use crate::{
    State,
    config::Config,
    handlers::AuthedDevice,
    storage::{Storage, UploadPart},
    upload_token::{TokenError, UploadClaims},
};
use axum::{
    Extension, Json,
    extract::Path,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::sync::{
    Arc,
    atomic::{AtomicU8, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
use utoipa::ToSchema;

pub const PART_SIZE: i64 = 5 * 1024 * 1024;
const MAX_SIZE: i64 = 512_000_000;
const TOKEN_TTL_SECONDS: i64 = 24 * 60 * 60;
/// Retry-After value, in seconds, for every upload capacity 503.
pub const RETRY_AFTER_SECONDS: &str = "30";
/// Devices ask for fresh part URLs before this runs out.
const PART_URL_TTL_SECONDS: u32 = 60 * 60;
/// Max wait for the next body chunk from a device before aborting the transfer
/// and releasing the upload permit. Exceeds the slowest 16 KiB paced interval (16 s at 1 KiB/s).
const PART_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const CRC64NVME_BYTES: usize = 8;

pub struct UploadError(StatusCode, &'static str);

impl From<StatusCode> for UploadError {
    fn from(status: StatusCode) -> Self {
        Self(status, "UploadRejected")
    }
}

impl IntoResponse for UploadError {
    fn into_response(self) -> Response {
        let mut response = (self.0, Json(serde_json::json!({"code":self.1}))).into_response();
        if self.0 == StatusCode::SERVICE_UNAVAILABLE {
            response.headers_mut().insert(
                header::RETRY_AFTER,
                HeaderValue::from_static(RETRY_AFTER_SECONDS),
            );
        }
        response
    }
}

impl UploadError {
    /// The legacy upload route has no body, as device proxies take any JSON body as success.
    pub fn into_empty_response(self) -> Response {
        if self.0 == StatusCode::SERVICE_UNAVAILABLE {
            return (self.0, [(header::RETRY_AFTER, RETRY_AFTER_SECONDS)]).into_response();
        }
        self.0.into_response()
    }
}

fn storage_error(error: anyhow::Error) -> UploadError {
    if crate::storage::is_bad_digest(&error) {
        return UploadError(StatusCode::UNPROCESSABLE_ENTITY, "ChecksumMismatch");
    }
    if crate::storage::is_missing_upload(&error) {
        return UploadError(StatusCode::GONE, "NoSuchUpload");
    }
    tracing::error!(
        error = crate::storage::redacted(&error),
        "Multipart storage operation failed"
    );
    UploadError(StatusCode::BAD_GATEWAY, "StorageUnavailable")
}

#[derive(Deserialize, ToSchema)]
pub struct OpenUpload {
    key: String,
    size_bytes: i64,
    checksum: String,
    #[serde(default)]
    sensitive: bool,
    #[serde(default)]
    crc64nvme: Option<String>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct OpenedUpload {
    upload_id: String,
    token: String,
    part_size: i64,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct UploadPlan {
    confirmed_parts: Vec<UploadPart>,
    missing_parts: Vec<i32>,
    url: Option<String>,
    /// A CDN URL per missing part. The device PUTs the part bytes there and
    /// uses `PUT parts/{number}` on this API when the CDN URL fails.
    #[serde(default)]
    part_urls: Vec<PartUrl>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub struct PartUrl {
    part_number: i32,
    url: String,
}

fn validate(request: &OpenUpload) -> Result<(), StatusCode> {
    if request.size_bytes <= 0
        || request.size_bytes > MAX_SIZE
        || request.key.is_empty()
        || request.key.len() > 1024
        || request.key.chars().any(char::is_control)
        || request.key.contains('\\')
        || request
            .key
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == "..")
        || request.checksum.len() != 64
        || !request
            .checksum
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    if let Some(crc64nvme) = &request.crc64nvme
        && !STANDARD
            .decode(crc64nvme)
            .is_ok_and(|bytes| bytes.len() == CRC64NVME_BYTES)
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(())
}

fn part_count(size: i64) -> i32 {
    ((size + PART_SIZE - 1) / PART_SIZE) as i32
}

fn part_length(size: i64, number: i32) -> Result<i64, UploadError> {
    if number < 1 || number > part_count(size) {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    Ok((size - i64::from(number - 1) * PART_SIZE).min(PART_SIZE))
}

fn claims(
    device: &AuthedDevice,
    state: &State,
    headers: &HeaderMap,
) -> Result<UploadClaims, UploadError> {
    let token = headers
        .get("x-upload-token")
        .and_then(|v| v.to_str().ok())
        .ok_or(UploadError(StatusCode::FORBIDDEN, "InvalidUploadToken"))?;
    state
        .config
        .upload_token_key
        .verify(token, device.id, chrono::Utc::now().timestamp())
        .map_err(|e| match e {
            TokenError::Invalid => UploadError(StatusCode::FORBIDDEN, "InvalidUploadToken"),
            TokenError::Expired => UploadError(StatusCode::GONE, "UploadTokenExpired"),
        })
}

fn object_url(claims: &UploadClaims) -> String {
    format!("s3://{}/{}", claims.bucket, claims.key)
}

async fn matches_object(claims: &UploadClaims) -> Result<bool, UploadError> {
    let matched = match &claims.crc64nvme {
        Some(crc64nvme) => {
            Storage::matches_crc_object(&claims.bucket, &claims.key, claims.size_bytes, crc64nvme)
                .await
        }
        None => {
            Storage::matches_object(
                &claims.bucket,
                &claims.key,
                claims.size_bytes,
                &claims.checksum,
            )
            .await
        }
    };
    matched.map_err(storage_error)
}

async fn plan(claims: &UploadClaims) -> Result<UploadPlan, UploadError> {
    if matches_object(claims).await? {
        return Ok(UploadPlan {
            confirmed_parts: vec![],
            missing_parts: vec![],
            url: Some(object_url(claims)),
            part_urls: vec![],
        });
    }
    let listed = Storage::list_upload_parts(&claims.bucket, &claims.key, &claims.upload_id)
        .await
        .map_err(storage_error)?;
    let (confirmed_parts, missing_parts) = sort_parts(claims.size_bytes, listed)?;
    Ok(UploadPlan {
        confirmed_parts,
        missing_parts,
        url: None,
        part_urls: vec![],
    })
}

/// Splits the parts S3 lists into confirmed parts and missing part numbers.
/// A CDN part PUT has no length check, so a part with the wrong size counts
/// as missing and the device sends it again.
fn sort_parts(
    size: i64,
    mut parts: Vec<UploadPart>,
) -> Result<(Vec<UploadPart>, Vec<i32>), UploadError> {
    parts.sort_by_key(|p| p.part_number);
    if parts
        .windows(2)
        .any(|pair| pair[0].part_number == pair[1].part_number)
    {
        return Err(UploadError(StatusCode::CONFLICT, "InvalidParts"));
    }
    let mut confirmed = Vec::with_capacity(parts.len());
    for part in parts {
        if part.etag.is_empty() {
            return Err(UploadError(StatusCode::CONFLICT, "InvalidParts"));
        }
        if part.size_bytes == part_length(size, part.part_number)? {
            confirmed.push(part);
        }
    }
    let missing = (1..=part_count(size))
        .filter(|n| !confirmed.iter().any(|part| part.part_number == *n))
        .collect();
    Ok((confirmed, missing))
}

/// Presigned S3 `UploadPart` URLs moved onto the CDN. The CDN path forwards
/// the query string to the bucket's regional host, so S3 checks the
/// signature, the upload id and the part number. An error gives no URLs and
/// the device uses the API route.
async fn part_urls(state: &State, claims: &UploadClaims, parts: &[i32]) -> Vec<PartUrl> {
    let Some(cdn) = &state.config.device_upload_cdn_url else {
        return vec![];
    };
    if parts.is_empty() {
        return vec![];
    }
    let prefix = bucket_label(state.config, &claims.bucket);
    let parts: Result<Vec<(i32, u64)>, _> = parts
        .iter()
        .map(|number| {
            part_length(claims.size_bytes, *number).map(|length| (*number, length as u64))
        })
        .collect();
    let Ok(parts) = parts else {
        return vec![];
    };
    let urls: anyhow::Result<Vec<PartUrl>> = Storage::presign_regional_upload_parts(
        &claims.bucket,
        &claims.key,
        &claims.upload_id,
        &parts,
        PART_URL_TTL_SECONDS,
    )
    .await
    .and_then(|urls| {
        urls.into_iter()
            .map(|(part_number, url)| {
                Ok(PartUrl {
                    part_number,
                    url: cdn_url(cdn, &prefix, &url)?,
                })
            })
            .collect()
    });
    match urls {
        Ok(urls) => {
            metrics::counter!("smith_upload_part_urls_total", urls.len() as u64, "bucket" => prefix);
            urls
        }
        Err(error) => {
            tracing::error!("Failed to presign CDN upload parts: {error}");
            vec![]
        }
    }
}

/// `sensitive` for a data engine bucket, `assets` for the other buckets, after
/// the CDN prefix of a regional bucket. It is the CDN path prefix and the
/// counter label.
fn bucket_label(config: &Config, bucket: &str) -> String {
    match crate::config::regional_bucket(&config.upload_regions, bucket) {
        Some(found) => format!("{}/{}", found.region.cdn_prefix, found.kind.as_str()),
        None if bucket == config.data_engine_bucket_name => "sensitive".into(),
        None => "assets".into(),
    }
}

/// The bucket for a device's upload, picked by its `data_region` label.
pub async fn upload_bucket(
    state: &State,
    device_id: i32,
    sensitive: bool,
) -> Result<&'static str, UploadError> {
    let data_region = if state.config.upload_regions.is_empty() {
        None
    } else {
        sqlx::query_scalar!(
            r#"
            SELECT dl.value FROM device_label dl
            JOIN label l ON l.id = dl.label_id
            WHERE dl.device_id = $1 AND l.name = 'data_region'
            "#,
            device_id
        )
        .fetch_optional(&state.pg_pool)
        .await
        .map_err(|error| {
            tracing::error!(device_id, "Failed to read the device data region: {error}");
            UploadError(StatusCode::SERVICE_UNAVAILABLE, "DatabaseUnavailable")
        })?
    };
    let unknown = data_region
        .as_deref()
        .filter(|label| *label != "eu" && !state.config.upload_regions.contains_key(*label));
    if let Some(label) = unknown {
        tracing::warn!(
            device_id,
            label,
            "Unknown data_region label, uploading to EU"
        );
    }
    region_bucket(state.config, data_region.as_deref(), sensitive).ok_or_else(|| {
        tracing::warn!(
            device_id,
            data_region,
            "Refused a sensitive upload: the region has no sensitive bucket"
        );
        UploadError(StatusCode::UNPROCESSABLE_ENTITY, "NoSensitiveBucket")
    })
}

/// A missing or unknown region uploads to EU. `None` when the region has no
/// sensitive bucket, since sensitive data must stay in its region.
fn region_bucket<'config>(
    config: &'config Config,
    data_region: Option<&str>,
    sensitive: bool,
) -> Option<&'config str> {
    let Some(region) = data_region.and_then(|name| config.upload_regions.get(name)) else {
        return Some(if sensitive {
            &config.data_engine_bucket_name
        } else {
            &config.assets_bucket_name
        });
    };
    if sensitive {
        region.sensitive_bucket.as_deref()
    } else {
        Some(&region.assets_bucket)
    }
}

fn cdn_url(cdn: &str, prefix: &str, presigned: &str) -> anyhow::Result<String> {
    let url = reqwest::Url::parse(presigned)?;
    let query = url
        .query()
        .ok_or_else(|| anyhow::anyhow!("Presigned URL has no query"))?;
    Ok(format!("{cdn}/{prefix}{}?{query}", url.path()))
}

#[utoipa::path(post,path="/smith/upload-sessions",request_body=OpenUpload,
    responses((status=200,body=OpenedUpload),(status=400,description="Invalid upload"),
        (status=422,description="NoSensitiveBucket: the device's region has no sensitive bucket"),
        (status=503,description="Database busy, retry after the Retry-After delay")),security(("device_token"=[])))]
pub async fn open(
    device: AuthedDevice,
    Extension(state): Extension<State>,
    Json(request): Json<OpenUpload>,
) -> Result<Json<OpenedUpload>, UploadError> {
    validate(&request)?;
    let bucket = upload_bucket(&state, device.id, request.sensitive).await?;
    let upload_id = match &request.crc64nvme {
        Some(crc64nvme) => {
            Storage::initiate_crc_multipart(
                bucket,
                &request.key,
                "application/octet-stream",
                "attachment",
                crc64nvme,
            )
            .await
        }
        None => {
            Storage::initiate_multipart(
                bucket,
                &request.key,
                "application/octet-stream",
                "attachment",
            )
            .await
        }
    }
    .map_err(storage_error)?;
    let claims = UploadClaims {
        device_id: device.id,
        bucket: bucket.to_owned(),
        key: request.key,
        upload_id: upload_id.clone(),
        size_bytes: request.size_bytes,
        checksum: request.checksum,
        crc64nvme: request.crc64nvme,
        expires_at: chrono::Utc::now().timestamp() + TOKEN_TTL_SECONDS,
    };
    let token = state
        .config
        .upload_token_key
        .sign(&claims)
        .map_err(|_| UploadError(StatusCode::INTERNAL_SERVER_ERROR, "TokenSigningFailed"))?;
    Ok(Json(OpenedUpload {
        upload_id,
        token,
        part_size: PART_SIZE,
    }))
}

#[utoipa::path(get,path="/smith/upload-sessions/status",params(("x-upload-token"=String,Header)),
    responses((status=200,body=UploadPlan),(status=403,description="Invalid token or device"),(status=410,description="Upload no longer exists")),security(("device_token"=[])))]
pub async fn status(
    device: AuthedDevice,
    Extension(state): Extension<State>,
    headers: HeaderMap,
) -> Result<Json<UploadPlan>, UploadError> {
    let claims = claims(&device, &state, &headers)?;
    let mut plan = plan(&claims).await?;
    plan.part_urls = part_urls(&state, &claims, &plan.missing_parts).await;
    Ok(Json(plan))
}

#[utoipa::path(put,path="/smith/upload-sessions/parts/{number}",params(("number"=i32,Path),("x-upload-token"=String,Header)),
    request_body(content=Vec<u8>,content_type="application/octet-stream"),responses((status=200,body=UploadPart),(status=400,description="Invalid part length or ClientAborted"),(status=408,description="Device upload timed out"),(status=410,description="Upload no longer exists"),(status=503,description="Upload capacity reached, retry after the Retry-After delay")),security(("device_token"=[])))]
pub async fn put_part(
    device: AuthedDevice,
    Extension(state): Extension<State>,
    Path(number): Path<i32>,
    request: axum::extract::Request,
) -> Result<Json<UploadPart>, UploadError> {
    put_part_with(
        device,
        state,
        number,
        request,
        PART_IDLE_TIMEOUT,
        |claims, number, body, size| async move {
            Storage::upload_session_part(
                &claims.bucket,
                &claims.key,
                &claims.upload_id,
                number,
                body,
                size,
            )
            .await
        },
    )
    .await
}

async fn put_part_with<F, Fut>(
    device: AuthedDevice,
    state: State,
    number: i32,
    request: axum::extract::Request,
    idle_timeout: Duration,
    upload_part: F,
) -> Result<Json<UploadPart>, UploadError>
where
    F: FnOnce(UploadClaims, i32, reqwest::Body, u64) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<String>>,
{
    let claims = claims(&device, &state, request.headers())?;
    let size = part_length(claims.size_bytes, number)?;
    if request
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<i64>().ok())
        != Some(size)
    {
        return Err(UploadError(StatusCode::BAD_REQUEST, "InvalidPartLength"));
    }
    // Only part transfers hold a permit, because they last as long as the device link needs.
    let Ok(_permit) = state.upload_permits.try_acquire() else {
        return Err(UploadError(
            StatusCode::SERVICE_UNAVAILABLE,
            "UploadCapacity",
        ));
    };
    let progress = Arc::new(PartStreamState::default());
    let body = reqwest::Body::wrap_stream(idle_timeout_stream(
        request.into_body().into_data_stream(),
        idle_timeout,
        progress.clone(),
    ));
    let key = claims.key.clone();
    let bucket = bucket_label(state.config, &claims.bucket);
    let started = Instant::now();
    let etag = upload_part(claims, number, body, size as u64)
        .await
        .map_err(|error| {
            let elapsed_ms = started.elapsed().as_millis() as u64;
            part_upload_error(
                error,
                &device.serial_number,
                number,
                &key,
                elapsed_ms,
                &progress,
            )
        })?;
    metrics::increment_counter!("smith_upload_proxied_parts_total", "bucket" => bucket);
    Ok(Json(UploadPart {
        part_number: number,
        etag,
        size_bytes: size,
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamFailure {
    None,
    Aborted,
    TimedOut,
}

#[derive(Default)]
struct PartStreamState {
    bytes: AtomicU64,
    failure: AtomicU8,
}

impl PartStreamState {
    const NONE: u8 = 0;
    const ABORTED: u8 = 1;
    const TIMED_OUT: u8 = 2;

    fn add_bytes(&self, count: u64) {
        self.bytes.fetch_add(count, Ordering::Release);
    }

    fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Acquire)
    }

    fn set_failure(&self, failure: StreamFailure) {
        let value = match failure {
            StreamFailure::None => Self::NONE,
            StreamFailure::Aborted => Self::ABORTED,
            StreamFailure::TimedOut => Self::TIMED_OUT,
        };
        self.failure.store(value, Ordering::Release);
    }

    fn failure(&self) -> StreamFailure {
        match self.failure.load(Ordering::Acquire) {
            Self::ABORTED => StreamFailure::Aborted,
            Self::TIMED_OUT => StreamFailure::TimedOut,
            _ => StreamFailure::None,
        }
    }
}

/// Wraps a device upload body stream so an idle device fails with `TimedOut`
/// instead of holding an upload permit while stalled.
fn idle_timeout_stream<S, E>(
    stream: S,
    idle_timeout: Duration,
    progress: Arc<PartStreamState>,
) -> impl futures::Stream<Item = Result<axum::body::Bytes, std::io::Error>> + Send + 'static
where
    S: futures::Stream<Item = Result<axum::body::Bytes, E>> + Send + Unpin + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
    futures::stream::unfold(Some(stream), move |stream| {
        let progress = progress.clone();
        async move {
            let mut stream = stream?;
            // Empty chunks carry no payload and must not reset the idle timer.
            let next_chunk = async {
                loop {
                    match stream.next().await {
                        Some(Ok(chunk)) if chunk.is_empty() => continue,
                        other => return other,
                    }
                }
            };
            match tokio::time::timeout(idle_timeout, next_chunk).await {
                Ok(Some(Ok(chunk))) => {
                    progress.add_bytes(chunk.len() as u64);
                    Some((Ok(chunk), Some(stream)))
                }
                Ok(Some(Err(err))) => {
                    progress.set_failure(StreamFailure::Aborted);
                    Some((Err(std::io::Error::other(err)), None))
                }
                Ok(None) => None,
                Err(_) => {
                    progress.set_failure(StreamFailure::TimedOut);
                    Some((
                        Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "device upload body idle timeout",
                        )),
                        None,
                    ))
                }
            }
        }
    })
}

fn part_upload_error(
    error: anyhow::Error,
    serial: &str,
    part: i32,
    key: &str,
    elapsed_ms: u64,
    progress: &PartStreamState,
) -> UploadError {
    // Explicit S3 missing-upload responses must stay 410 so the device opens a new session.
    if crate::storage::is_missing_upload(&error) {
        return storage_error(error);
    }
    let failure = progress.failure();
    let bytes = progress.bytes();
    let client_outcome =
        if failure == StreamFailure::TimedOut || crate::storage::is_request_timeout(&error) {
            Some((
                "Device upload timed out",
                UploadError(StatusCode::REQUEST_TIMEOUT, "UploadTimeout"),
            ))
        } else if failure == StreamFailure::Aborted {
            Some((
                "Device upload aborted by client",
                UploadError(StatusCode::BAD_REQUEST, "ClientAborted"),
            ))
        } else {
            None
        };
    if let Some((message, response)) = client_outcome {
        tracing::warn!(
            serial,
            part,
            bytes,
            elapsed_ms,
            key,
            error = crate::storage::redacted(&error),
            "{message}"
        );
        return response;
    }
    storage_error(error.context(format!("part {part} of {serial} after {elapsed_ms} ms")))
}

#[utoipa::path(post,path="/smith/upload-sessions/complete",params(("x-upload-token"=String,Header)),
    responses((status=200,body=super::route::UploadResult),(status=409,description="Missing or invalid parts"),(status=410,description="Upload no longer exists")),security(("device_token"=[])))]
pub async fn complete(
    device: AuthedDevice,
    Extension(state): Extension<State>,
    headers: HeaderMap,
) -> Result<Json<super::route::UploadResult>, UploadError> {
    let claims = claims(&device, &state, &headers)?;
    let plan = plan(&claims).await?;
    if plan.url.is_none() {
        if !plan.missing_parts.is_empty() {
            return Err(UploadError(StatusCode::CONFLICT, "MissingParts"));
        }
        let parts = plan.confirmed_parts.len() as u64;
        let confirmed: Vec<s3::serde_types::Part> = plan
            .confirmed_parts
            .into_iter()
            .map(|part| s3::serde_types::Part {
                part_number: part.part_number as u32,
                etag: part.etag,
            })
            .collect();
        let result = match &claims.crc64nvme {
            Some(crc64nvme) => {
                Storage::complete_crc_multipart(
                    &claims.bucket,
                    &claims.key,
                    &claims.upload_id,
                    confirmed,
                    crc64nvme,
                )
                .await
            }
            None => {
                Storage::complete_multipart(
                    &claims.bucket,
                    &claims.key,
                    &claims.upload_id,
                    confirmed,
                )
                .await
            }
        };
        let verified = matches_object(&claims).await?;
        if let Err(error) = result
            && !verified
        {
            return Err(storage_error(error));
        }
        if !verified {
            return Err(UploadError(
                StatusCode::UNPROCESSABLE_ENTITY,
                "ChecksumMismatch",
            ));
        }
        metrics::counter!("smith_upload_completed_parts_total", parts, "bucket" => bucket_label(state.config, &claims.bucket));
    }
    Ok(Json(super::route::UploadResult {
        url: object_url(&claims),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_crc64nvme_as_eight_base64_bytes() {
        let mut request = OpenUpload {
            key: "clips/one.mp4".into(),
            size_bytes: 1,
            checksum: "a".repeat(64),
            sensitive: false,
            crc64nvme: Some("zM77/A2gEEE=".into()),
        };
        assert_eq!(validate(&request), Ok(()));
        for crc in [
            "",
            "zM77/A2gEEE",
            "zM77/A2gEEEA",
            "zM77/A2gEEE=\n",
            "AAAAAAAAAAAAAAAA",
        ] {
            request.crc64nvme = Some(crc.into());
            assert_eq!(validate(&request), Err(StatusCode::BAD_REQUEST), "{crc:?}");
        }
    }

    #[test]
    fn bad_digest_is_a_checksum_mismatch() {
        let body = "<Error><Code>BadDigest</Code></Error>";
        let error = anyhow::Error::from(s3::error::S3Error::HttpFailWithBody(400, body.into()));
        let UploadError(status, code) = storage_error(error);
        assert_eq!(
            (status, code),
            (StatusCode::UNPROCESSABLE_ENTITY, "ChecksumMismatch")
        );
    }

    #[test]
    fn validates_immutable_identity_and_ranges() {
        let mut request = OpenUpload {
            key: "clips/one.mp4".into(),
            size_bytes: PART_SIZE + 1,
            checksum: "a".repeat(64),
            sensitive: true,
            crc64nvme: None,
        };
        assert_eq!(validate(&request), Ok(()));
        assert_eq!(part_length(request.size_bytes, 1).ok(), Some(PART_SIZE));
        assert_eq!(part_length(request.size_bytes, 2).ok(), Some(1));
        assert!(part_length(request.size_bytes, 3).is_err());
        for key in ["", "/clip", "clips/../clip", "clips//clip", "clips/\\clip"] {
            request.key = key.into();
            assert_eq!(validate(&request), Err(StatusCode::BAD_REQUEST));
        }
        request.key = "clips/one.mp4".into();
        request.checksum = "G".repeat(64);
        assert_eq!(validate(&request), Err(StatusCode::BAD_REQUEST));
    }

    #[test]
    fn wrong_size_part_is_missing_again() -> anyhow::Result<()> {
        let part = |part_number, size_bytes| UploadPart {
            part_number,
            etag: "\"e\"".into(),
            size_bytes,
        };
        let sorted = sort_parts(PART_SIZE + 1, vec![part(2, 1), part(1, 7)]);
        let Ok((confirmed, missing)) = sorted else {
            anyhow::bail!("valid parts were rejected");
        };
        assert_eq!(
            confirmed.iter().map(|p| p.part_number).collect::<Vec<_>>(),
            [2]
        );
        assert_eq!(missing, [1]);
        assert!(sort_parts(PART_SIZE + 1, vec![part(1, PART_SIZE), part(1, PART_SIZE)]).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn legacy_route_errors_have_no_body() -> anyhow::Result<()> {
        let cases = [
            ("refused", StatusCode::UNPROCESSABLE_ENTITY, None),
            (
                "busy",
                StatusCode::SERVICE_UNAVAILABLE,
                Some(RETRY_AFTER_SECONDS),
            ),
        ];
        for (name, status, retry_after) in cases {
            let response = UploadError(status, "Code").into_empty_response();
            assert_eq!(response.status(), status, "{name}");
            let header = response.headers().get(header::RETRY_AFTER);
            assert_eq!(
                header.and_then(|value| value.to_str().ok()),
                retry_after,
                "{name}"
            );
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
            assert!(body.is_empty(), "{name}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn data_region_picks_bucket_and_cdn_prefix() -> anyhow::Result<()> {
        struct Case {
            name: &'static str,
            data_region: Option<&'static str>,
            sensitive: bool,
            bucket: Option<&'static str>,
            label: &'static str,
        }
        let regions = r#"{"us":{"aws_region":"us-east-2","assets_bucket":"us-assets","sensitive_bucket":null,"cdn_prefix":"us-east-2"}}"#;
        let regions = serde_json::from_str(regions)?;
        let pool = sqlx::PgPool::connect_lazy("postgres://localhost/unused")?;
        let state = State::test_state_with_config(pool, |config| config.upload_regions = regions)?;
        let config = state.config;
        let cases = [
            Case {
                name: "missing label",
                data_region: None,
                sensitive: false,
                bucket: Some("upload-assets"),
                label: "assets",
            },
            Case {
                name: "missing label sensitive",
                data_region: None,
                sensitive: true,
                bucket: Some("upload-sensitive"),
                label: "sensitive",
            },
            Case {
                name: "unknown value",
                data_region: Some("mars"),
                sensitive: true,
                bucket: Some("upload-sensitive"),
                label: "sensitive",
            },
            Case {
                name: "us",
                data_region: Some("us"),
                sensitive: false,
                bucket: Some("us-assets"),
                label: "us-east-2/assets",
            },
            Case {
                name: "us sensitive refused",
                data_region: Some("us"),
                sensitive: true,
                bucket: None,
                label: "",
            },
        ];
        for case in cases {
            let got = region_bucket(config, case.data_region, case.sensitive)
                .map(|bucket| (bucket, bucket_label(config, bucket)));
            let want = case.bucket.map(|bucket| (bucket, case.label.to_string()));
            assert_eq!(got, want, "{}", case.name);
        }
        Ok(())
    }

    #[test]
    fn cdn_url_keeps_signed_path_and_query() {
        let presigned = "https://b.s3.eu-north-1.amazonaws.com/clips/a%20b.mp4?partNumber=2&uploadId=u%2B1&X-Amz-Signature=s";
        assert_eq!(
            cdn_url("https://cdn.teton.ai/device-uploads", "sensitive", presigned).ok(),
            Some("https://cdn.teton.ai/device-uploads/sensitive/clips/a%20b.mp4?partNumber=2&uploadId=u%2B1&X-Amz-Signature=s".into())
        );
    }

    #[test]
    fn part_upload_error_maps_timeouts_aborts_and_storage_errors() {
        let state = |bytes, failure| {
            let progress = PartStreamState::default();
            progress.add_bytes(bytes);
            progress.set_failure(failure);
            progress
        };

        let s3_timeout = anyhow::Error::from(s3::error::S3Error::HttpFailWithBody(
            400,
            "<Error><Code>RequestTimeout</Code></Error>".into(),
        ));
        let UploadError(status, code) = part_upload_error(
            s3_timeout,
            "1423925028380",
            1,
            "clips/a.mp4",
            62_000,
            &state(1024, StreamFailure::None),
        );
        assert_eq!(
            (status, code),
            (StatusCode::REQUEST_TIMEOUT, "UploadTimeout")
        );

        let UploadError(status, code) = part_upload_error(
            anyhow::anyhow!("stream timed out"),
            "1423925028380",
            1,
            "clips/a.mp4",
            30_000,
            &state(1024, StreamFailure::TimedOut),
        );
        assert_eq!(
            (status, code),
            (StatusCode::REQUEST_TIMEOUT, "UploadTimeout")
        );

        let UploadError(status, code) = part_upload_error(
            anyhow::anyhow!("connection reset"),
            "1423925028380",
            1,
            "clips/a.mp4",
            5_000,
            &state(1024, StreamFailure::Aborted),
        );
        assert_eq!((status, code), (StatusCode::BAD_REQUEST, "ClientAborted"));

        for failure in [
            StreamFailure::None,
            StreamFailure::Aborted,
            StreamFailure::TimedOut,
        ] {
            let missing = anyhow::Error::from(s3::error::S3Error::HttpFailWithBody(
                404,
                "<Error><Code>NoSuchUpload</Code></Error>".into(),
            ));
            let UploadError(status, code) = part_upload_error(
                missing,
                "1423925028380",
                1,
                "clips/a.mp4",
                5_000,
                &state(1024, failure),
            );
            assert_eq!(
                (status, code),
                (StatusCode::GONE, "NoSuchUpload"),
                "{failure:?}"
            );
        }

        let UploadError(status, code) = part_upload_error(
            anyhow::anyhow!("S3 rejected upload part (500 InternalError)"),
            "1423925028380",
            1,
            "clips/a.mp4",
            1_000,
            &state(1024, StreamFailure::None),
        );
        assert_eq!(
            (status, code),
            (StatusCode::BAD_GATEWAY, "StorageUnavailable")
        );
    }

    #[tokio::test]
    async fn idle_timeout_stream_fails_stalled_device_and_ignores_empty_chunks()
    -> anyhow::Result<()> {
        let stalled = futures::stream::unfold(0u8, |step| async move {
            match step {
                0 => Some((
                    Ok::<axum::body::Bytes, std::io::Error>(axum::body::Bytes::from_static(
                        b"hello",
                    )),
                    1,
                )),
                _ => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    Some((Ok(axum::body::Bytes::new()), step))
                }
            }
        });
        let progress = Arc::new(PartStreamState::default());
        let mut wrapped = Box::pin(idle_timeout_stream(
            Box::pin(stalled),
            Duration::from_millis(35),
            progress.clone(),
        ));

        let first = wrapped
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing first chunk"))??;
        assert_eq!(&first[..], b"hello");
        assert_eq!(progress.bytes(), 5);

        let second = wrapped
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing timeout error"))?;
        assert_eq!(
            second.err().map(|e| e.kind()),
            Some(std::io::ErrorKind::TimedOut)
        );
        assert_eq!(progress.failure(), StreamFailure::TimedOut);
        assert!(wrapped.next().await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn idle_timeout_stream_marks_client_abort_and_preserves_error_source()
    -> anyhow::Result<()> {
        #[derive(Debug)]
        struct OuterBodyError(std::io::Error);

        impl std::fmt::Display for OuterBodyError {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("error reading a body from connection")
            }
        }

        impl std::error::Error for OuterBodyError {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }

        let broken = futures::stream::iter(vec![
            Ok(axum::body::Bytes::from_static(b"hi")),
            Err(OuterBodyError(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "connection reset by peer",
            ))),
        ]);
        let progress = Arc::new(PartStreamState::default());
        let mut wrapped = Box::pin(idle_timeout_stream(
            broken,
            Duration::from_secs(5),
            progress.clone(),
        ));

        let first = wrapped
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing first chunk"))??;
        assert_eq!(&first[..], b"hi");
        let second = wrapped
            .next()
            .await
            .ok_or_else(|| anyhow::anyhow!("missing stream error"))?;
        let Err(err) = second else {
            anyhow::bail!("expected stream error");
        };
        let logged = crate::storage::redacted(&anyhow::Error::from(err));
        assert!(logged.contains("connection reset by peer"), "{logged}");
        assert_eq!(progress.failure(), StreamFailure::Aborted);
        assert_eq!(progress.bytes(), 2);
        assert!(wrapped.next().await.is_none());
        Ok(())
    }
}

#[cfg(test)]
#[path = "uploads_tests.rs"]
mod integration_tests;
