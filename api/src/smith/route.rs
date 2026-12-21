use crate::device::{
    RegistrationError, load_device_poll_state, resolve_target_release, save_last_ping_with_ip,
    save_release_id,
};
use crate::handlers::AuthedDevice;
use crate::home::Saved;
use crate::ip_address::{extract_client_ip, registration_client_ip};
use crate::storage::{Storage, UploadMetrics};
use crate::{State, storage};
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Multipart, Path, Query};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use futures::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use smith::utils::schema::{
    DeviceRegistration, DeviceRegistrationResponse, HomePost, HomePostResponse, Package,
    ServiceCheck,
};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};
use tokio_util::io::StreamReader;
use tracing::{debug, error, info, warn};
use utoipa::{IntoParams, ToSchema};

/// Bounded wait for a `/smith/home` permit so brief reconnect bursts drain
/// without shedding 503s, while genuine database overload still fails fast well
/// inside smithd's 10 s timeout.
const HOME_WAIT_TIMEOUT: Duration = Duration::from_millis(500);

fn home_busy(reason: &'static str) -> Response {
    metrics::increment_counter!("smith_home_rejected_total", "reason" => reason);
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::RETRY_AFTER, "20")],
    )
        .into_response()
}

#[utoipa::path(
  post,
  path = "/smith/register",
  responses(
        (status = 200, description = "Device registration successful"),
        (status = 403, description = "Device not approved or registration IP not allowed"),
        (status = 409, description = "Device already has token"),
        (status = 500, description = "Internal server error")
  )
)]
pub async fn register_device(
    headers: HeaderMap,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(state): Extension<State>,
    Json(payload): Json<DeviceRegistration>,
) -> (StatusCode, Json<DeviceRegistrationResponse>) {
    let client_ip = registration_client_ip(&headers, addr);
    if !state.config.registration_ip_allowlist.allows(client_ip) {
        info!(?client_ip, "Device registration denied: IP not allowed");
        return (
            StatusCode::FORBIDDEN,
            Json(DeviceRegistrationResponse::default()),
        );
    }

    let token = crate::device::register_device(payload, &state.pg_pool, state.config).await;

    match token {
        Ok(token) => (StatusCode::OK, Json(token)),
        Err(e) => {
            info!("No token available for device: {:?}", e);
            let status_code = match e {
                RegistrationError::NotNullTokenError => StatusCode::CONFLICT,
                RegistrationError::NotApprovedDevice => StatusCode::FORBIDDEN,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };

            (status_code, Json(DeviceRegistrationResponse::default()))
        }
    }
}

async fn acquire_home_permit(
    home_permits: &std::sync::Arc<tokio::sync::Semaphore>,
    home_queue_permits: &tokio::sync::Semaphore,
    wait_timeout: Duration,
) -> Result<tokio::sync::OwnedSemaphorePermit, Response> {
    // Fast path: claim an active slot directly without touching the waiter queue.
    if let Ok(permit) = home_permits.clone().try_acquire_owned() {
        return Ok(permit);
    }
    let Ok(_queue_permit) = home_queue_permits.try_acquire() else {
        return Err(home_busy("queue_full"));
    };
    match tokio::time::timeout(wait_timeout, home_permits.clone().acquire_owned()).await {
        Ok(Ok(permit)) => Ok(permit),
        _ => Err(home_busy("wait_timeout")),
    }
}

#[utoipa::path(
  post,
  path = "/smith/home",
  responses(
        (status = 200, description = "Device home response"),
        (status = 401, description = "Device is not authenticated, or was revoked or archived"),
        (status = 503, description = "Results not stored now; send them again later")
  ),
  security(
        ("device_token" = [])
  ),
)]
pub async fn home(
    headers: HeaderMap,
    device: AuthedDevice,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(state): Extension<State>,
    body: Bytes,
) -> Response {
    // Shed before handler database work; opaque-token authentication may already query the pool.
    let permit = match acquire_home_permit(
        &state.home_permits,
        &state.home_queue_permits,
        HOME_WAIT_TIMEOUT,
    )
    .await
    {
        Ok(permit) => permit,
        Err(resp) => return resp,
    };

    // One PK lookup checks active status (revoked/archived devices on a
    // pre-existing JWT must be cut off before queued commands leave) and feeds
    // settings auto-apply, target release, and release-id persistence.
    let poll_state = match load_device_poll_state(device.id, &state.pg_pool).await {
        Ok(Some(poll_state)) if poll_state.is_active() => poll_state,
        Ok(_) => return StatusCode::UNAUTHORIZED.into_response(),
        Err(err) => {
            error!("Failed to load device {} poll state: {err}", device.id);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    // Temporary diagnostic: axum's `Json<HomePost>` extractor rejects with 422
    // before the handler runs, and the raw body/error aren't logged anywhere,
    // making a payload mismatch invisible. Parse manually here so we can see
    // exactly what's failing. Remove once diagnosed.
    let mut payload: HomePost = match serde_json::from_slice(&body) {
        Ok(payload) => payload,
        Err(err) => {
            error!(
                "Failed to parse /smith/home body for device {} (serial {}): {err}; raw body: {}",
                device.id,
                device.serial_number,
                String::from_utf8_lossy(&body)
            );
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(HomePostResponse::default()),
            )
                .into_response();
        }
    };
    let release_id = payload.release_id;
    let service_statuses = std::mem::take(&mut payload.service_statuses);
    // Not 200, so smithd keeps the results and sends them again on a later poll.
    match crate::home::save_responses(device.id, &device.serial_number, payload, &state.pg_pool)
        .await
    {
        Ok(Saved::All) => {}
        Ok(Saved::Partly) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(HomePostResponse::default()),
            )
                .into_response();
        }
        Err(err) => {
            warn!(
                device_id = device.id,
                "Database overloaded, results not stored: {err:?}"
            );
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(HomePostResponse::default()),
            )
                .into_response();
        }
    }

    // Before fetching commands, so an automatic settings apply leaves with this
    // poll. Its errors are logged where they happen and never fail the poll.
    if poll_state.needs_auto_apply_settings()
        && crate::device::settings::auto_apply_settings(&state.pg_pool, device.id)
            .await
            .is_err()
    {
        error!(device_id = device.id, "Automatic settings apply failed");
    }

    let target_release_id = resolve_target_release(
        device.id,
        &poll_state,
        &state.pg_pool,
        Some(&state.home_cache),
    )
    .await;

    let services = if let Some(rid) = target_release_id.or(release_id) {
        if let Some(cached) = state.home_cache.get_release_services(rid) {
            cached
        } else {
            match sqlx::query_as!(
                ServiceCheck,
                "SELECT id, service_name as name FROM release_services WHERE release_id = $1 AND watchdog_sec IS NOT NULL",
                rid
            )
            .fetch_all(&state.pg_pool)
            .await
            {
                Ok(fetched) => {
                    state.home_cache.insert_release_services(rid, fetched.clone());
                    fetched
                }
                Err(err) => {
                    error!("Error fetching services for release: {:?}", err);
                    Vec::new()
                }
            }
        }
    } else {
        Vec::new()
    };

    let fetched = crate::home::get_commands(device.id, &device.serial_number, &state.pg_pool)
        .await
        .inspect_err(|err| {
            error!(
                device_id = device.id,
                "Error fetching commands for device: {err:?}"
            );
        })
        .unwrap_or_default();

    let response = HomePostResponse {
        timestamp: SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default(),
        commands: fetched.commands,
        target_release_id,
        services,
        restart_pending: fetched.restart_pending,
    };

    let known_release_id = poll_state.release_id;
    let known_ip_id = poll_state.ip_address_id();
    let client_ip = Some(extract_client_ip(&headers, addr));
    tokio::spawn(async move {
        // Held until the background writes finish so they count against the cap.
        let _permit = permit;
        if release_id.is_some() && release_id != known_release_id {
            match save_release_id(device.id, release_id, &state.pg_pool).await {
                Ok(()) => {
                    if let Some(ip_id) = known_ip_id {
                        state.home_cache.invalidate_download_slot_full(ip_id);
                    }
                }
                Err(err) => error!("Error saving release_id: {:?}", err),
            }
        }
        if let Err(err) = save_last_ping_with_ip(
            device.id,
            client_ip,
            &state.pg_pool,
            state.config,
            Some(&state.home_cache),
        )
        .await
        {
            error!("Error saving last ping with IP: {:?}", err);
        }
        if !service_statuses.is_empty()
            && let Err(err) =
                crate::home::save_service_statuses(device.id, &service_statuses, &state.pg_pool)
                    .await
        {
            error!("Error saving service statuses: {:?}", err);
        }
    });

    (StatusCode::OK, Json(response)).into_response()
}

#[derive(Deserialize, Debug, IntoParams)]
pub struct DownloadParams {
    path: String,
}

#[utoipa::path(
  get,
  path = "/smith/download",
  params(
        DownloadParams
  ),
  responses(
        (status = 200, description = "File download successful", content_type = "application/octet-stream"),
        (status = 400, description = "Bad request"),
        (status = 500, description = "Internal server error")
  ),
  security(
        ("device_token" = [])
  ),
)]
pub async fn download_file(
    _device: AuthedDevice,
    Query(params): Query<DownloadParams>,
    Extension(state): Extension<State>,
) -> Result<axum::response::Response<Body>, StatusCode> {
    let file_path = &params.path;

    // Strip leading slash if present
    let path = file_path.strip_prefix('/').unwrap_or(file_path.as_str());
    // Split into bucket, directory path, and file name
    let (bucket, dir_path, file_name) = if let Some(first_idx) = path.find('/') {
        let bucket = &path[..first_idx];
        let remaining_path = &path[first_idx + 1..];

        if let Some(last_idx) = remaining_path.rfind('/') {
            let dir_path = &remaining_path[..last_idx];
            let file_name = &remaining_path[last_idx + 1..];
            (bucket, dir_path, file_name)
        } else {
            (bucket, "", remaining_path)
        }
    } else {
        (path, "", "")
    };

    if file_name.is_empty() || bucket.is_empty() {
        error!("File name is empty in the requested path: {}", path);
        return Err(StatusCode::BAD_REQUEST);
    }

    // Add more buckets here if needed
    let response = match bucket.to_lowercase().as_str() {
        // "packages" => &state.config.packages_bucket_name,
        // "assets" => &state.config.assets_bucket_name,
        "packages" => storage::Storage::download_package_from_cdn(
            &state.config.packages_bucket_name,
            Some(dir_path),
            file_name,
            &state.config.cloudfront.package_domain_name,
            &state.config.cloudfront.package_key_pair_id,
            &state.config.cloudfront.package_private_key,
            storage::PACKAGE_SIGNED_URL_TTL_SECONDS,
        )
        .await
        .map_err(|err| {
            error!("Failed to get signed link from CDN {:?}", err);
            StatusCode::INTERNAL_SERVER_ERROR
        })?,
        // TODO: need to implement asset downloading or put
        // ota stuff in packages bucket
        //
        // "assets" => storage::Storage::download_package_from_cdn(
        //     &state.config.packages_bucket_name,
        //     Some(dir_path),
        //     file_name,
        //     &state.config.cloudfront.package_domain_name,
        //     &state.config.cloudfront.package_key_pair_id,
        //     &state.config.cloudfront.package_private_key,
        // )
        // .await
        // .map_err(|err| {
        //     error!("Failed to get signed link from CDN {:?}", err);
        //     StatusCode::INTERNAL_SERVER_ERROR
        // })?,
        _ => {
            error!("Invalid bucket name requested: {}", bucket);
            return Err(StatusCode::BAD_REQUEST);
        }
    };

    // Bytes devices are sent to fetch, not bytes transferred: a failed or
    // resumed download counts the whole file each time it asks for a URL.
    if let Some(size) = response
        .headers()
        .get("X-File-Size")
        .and_then(|value| value.to_str().ok()?.parse::<u64>().ok())
    {
        metrics::counter!("smith_download_requested_bytes_total", size);
    }

    Ok(response)
}

#[derive(Deserialize, Debug)]
pub struct FetchPackageQuery {
    name: String,
}

#[utoipa::path(
  get,
  path = "/smith/package",
  params(
        ("name" = String, Query, description = "Package name to fetch")
  ),
  responses(
        (status = 200, description = "Package data", content_type = "application/octet-stream"),
        (status = 404, description = "Package not found"),
        (status = 500, description = "Internal server error")
  ),
  security(
        ("device_token" = [])
  ),
)]
pub async fn fetch_package(
    _device: AuthedDevice,
    Extension(state): Extension<State>,
    params: Query<FetchPackageQuery>,
) -> Result<Response, Response> {
    debug!("Fetching package {}", &params.name);
    crate::package::route::stream_package_from_s3(&params.name, state.config).await
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UploadResult {
    pub url: String,
}

// TODO: Change to streaming, so we are not saving in memory
#[derive(Deserialize, Debug, IntoParams)]
pub struct UploadParams {
    /// When true, the file is treated as sensitive and stored in the
    /// data-engine bucket. When false or omitted, it goes to the assets
    /// bucket (backwards-compatible default for existing clients).
    #[serde(default)]
    sensitive: bool,
}

// The reject carries no body: the device-side proxy forwards any JSON body to its caller as a success.
fn uploads_busy() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::RETRY_AFTER, super::uploads::RETRY_AFTER_SECONDS)],
    )
        .into_response()
}

#[utoipa::path(
  post,
  path = "/smith/upload",
  params(
        UploadParams
  ),
  responses(
        (status = 200, description = "File uploaded successfully", body = UploadResult),
        (status = 400, description = "Bad request"),
        (status = 500, description = "Internal server error"),
        (status = 503, description = "Too many uploads in progress, retry after the Retry-After delay")
  ),
  security(
        ("device_token" = [])
  ),
)]
pub async fn upload_file(
    device: AuthedDevice,
    path: Option<Path<String>>,
    Extension(state): Extension<State>,
    Query(params): Query<UploadParams>,
    mut multipart: Multipart,
) -> axum::response::Result<Json<UploadResult>> {
    let Ok(_permit) = state.upload_permits.try_acquire() else {
        return Err(uploads_busy().into());
    };

    let bucket_name = if params.sensitive {
        &state.config.data_engine_bucket_name
    } else {
        &state.config.assets_bucket_name
    };

    let mut file_name = String::new();
    if let Some(prefix) = path {
        file_name.push_str(&prefix.0);
        file_name.push('/');
    }

    let started = Instant::now();
    let mut upload_metrics = UploadMetrics::start();
    let log_abort = |bytes: u64, key: &str, err: &(dyn std::error::Error + 'static)| {
        // Display of multipart errors hides the cause, so log the whole source chain.
        let mut error = err.to_string();
        let mut source = err.source();
        while let Some(cause) = source {
            error.push_str(": ");
            error.push_str(&cause.to_string());
            source = cause.source();
        }
        warn!(
            serial = %device.serial_number,
            bytes,
            elapsed_ms = started.elapsed().as_millis() as u64,
            key,
            error,
            "Device upload aborted by client"
        );
    };

    let field = multipart
        .next_field()
        .await
        .map_err(|err| {
            log_abort(0, &file_name, &err);
            StatusCode::BAD_REQUEST
        })?
        .ok_or(StatusCode::BAD_REQUEST)?;
    let Some(local_file_name) = field.file_name() else {
        return Err(StatusCode::BAD_REQUEST.into());
    };
    file_name.push_str(local_file_name);

    if file_name.is_empty() {
        return Err(StatusCode::BAD_REQUEST.into());
    }

    // A broken multipart body is the client's fault; only an S3 failure is ours.
    let client_error = AtomicBool::new(false);
    let received = AtomicU64::new(0);
    // Streaming the field costs a couple of chunks of memory, not the whole file.
    let mut reader = StreamReader::new(field.map(|chunk| {
        chunk
            .inspect(|bytes| {
                received.fetch_add(bytes.len() as u64, Ordering::Relaxed);
            })
            .map_err(|err| {
                client_error.store(true, Ordering::Relaxed);
                std::io::Error::other(err)
            })
    }));

    let status = Storage::stream_to_s3(bucket_name, &file_name, &mut reader, &mut upload_metrics)
        .await
        .map_err(|err| {
            if client_error.load(Ordering::Relaxed) {
                log_abort(received.load(Ordering::Relaxed), &file_name, &*err);
                return StatusCode::BAD_REQUEST;
            }
            error!("Failed to stream {file_name} to S3: {err:?}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    if !(200..300).contains(&status) {
        error!("S3 rejected {file_name} with status {status}");
        return Err(StatusCode::INTERNAL_SERVER_ERROR.into());
    }

    Ok(Json(UploadResult {
        url: format!("s3://{}/{}", bucket_name, &file_name),
    }))
}

#[derive(Deserialize, Debug, IntoParams)]
pub struct RestartPollQuery {
    /// The kernel boot id, from `/proc/sys/kernel/random/boot_id`.
    boot_id: uuid::Uuid,
}

#[derive(Serialize, Debug, ToSchema)]
pub struct RestartPollResponse {
    /// Set when the device must reboot: the boot that the reboot must end.
    /// smith-rescue reboots only if this is its current boot id.
    target_boot: Option<uuid::Uuid>,
}

/// The restart channel that smith-rescue polls, apart from `/smith/home`. It
/// hands out the device's Restart commands, bound to the boot that polled. A
/// poll from a later boot marks them done.
#[utoipa::path(
  get,
  path = "/smith/restart",
  params(RestartPollQuery),
  responses(
        (status = 200, description = "Whether the device must reboot", body = RestartPollResponse),
        (status = 401, description = "Unknown device token"),
        (status = 503, description = "Database busy; poll again later")
  ),
  security(
        ("device_token" = [])
  ),
)]
pub async fn restart_poll(
    device: AuthedDevice,
    Query(query): Query<RestartPollQuery>,
    Extension(state): Extension<State>,
) -> Result<Json<RestartPollResponse>, StatusCode> {
    let target_boot = crate::restart::poll(&state.pg_pool, device.id, query.boot_id)
        .await
        .map_err(|err| {
            warn!(device_id = device.id, "Restart poll failed: {err:?}");
            StatusCode::SERVICE_UNAVAILABLE
        })?;
    if target_boot.is_some() {
        info!(device_id = device.id, boot_id = %query.boot_id, "Restart handed to smith-rescue");
    }
    Ok(Json(RestartPollResponse { target_boot }))
}

#[utoipa::path(
  get,
  path = "/smith/releases/{release_id}/packages",
  params(
        ("release_id" = i32, Path, description = "Release ID")
  ),
  responses(
        (status = 200, description = "List of packages for the release"),
        (status = 500, description = "Internal server error")
  ),
  security(
        ("device_token" = [])
  ),
)]
pub async fn list_release_packages(
    _device: AuthedDevice,
    Path(release_id): Path<i32>,
    Extension(state): Extension<State>,
) -> Result<Json<Vec<Package>>, Json<Vec<Package>>> {
    let packages = sqlx::query_as!(
        Package,
        "
        SELECT package.*
        FROM release_packages
        JOIN package ON package.id = release_packages.package_id
        WHERE release_packages.release_id = $1
        ",
        release_id
    )
    .fetch_all(&state.pg_pool)
    .await
    .map_err(|err| {
        error!("Failed to get packages from distribution name {err}");
        Json(vec![])
    })?;

    Ok(Json(packages))
}

#[utoipa::path(
    get,
    path = "/smith/network/test-file",
    responses(
        (status = 200, description = "Returns a 20MB test file for network speed testing"),
    )
)]
pub async fn test_file() -> Result<Response<Body>, StatusCode> {
    const FILE_SIZE: usize = 20 * 1024 * 1024; // 20MB
    const CHUNK_SIZE: usize = 64 * 1024; // 64KB chunks
    const NUM_CHUNKS: usize = FILE_SIZE / CHUNK_SIZE;

    // Create a single zero-filled chunk that gets cloned for each iteration
    // This uses ~64KB regardless of how many concurrent requests
    let zero_chunk = Bytes::from(vec![0u8; CHUNK_SIZE]);

    let body_stream =
        stream::iter((0..NUM_CHUNKS).map(move |_| Ok::<_, Infallible>(zero_chunk.clone())));

    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/octet-stream")
        .header("Content-Length", FILE_SIZE.to_string())
        .body(Body::from_stream(body_stream))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UploadTestResult {
    pub bytes_received: usize,
}

#[utoipa::path(
    post,
    path = "/smith/network/test-upload",
    responses(
        (status = 200, description = "Receives upload data for network speed testing", body = UploadTestResult),
    )
)]
pub async fn test_upload(body: axum::body::Bytes) -> Json<UploadTestResult> {
    Json(UploadTestResult {
        bytes_received: body.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn uploads_busy_is_503_with_retry_after_and_empty_body() {
        let resp = uploads_busy();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(resp.headers()[header::RETRY_AFTER], "30");
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(body.is_empty());
    }

    #[tokio::test]
    async fn acquire_home_permit_fast_path_bypasses_queue() {
        let home_permits = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        // Even with 0 queue permits, an uncontended active slot succeeds directly.
        let queue_permits = tokio::sync::Semaphore::new(0);
        let permit = acquire_home_permit(&home_permits, &queue_permits, Duration::from_millis(50))
            .await
            .expect("fast path should succeed without queue permits");
        assert_eq!(home_permits.available_permits(), 0);
        drop(permit);
        assert_eq!(home_permits.available_permits(), 1);
    }

    #[tokio::test]
    async fn acquire_home_permit_waits_and_recovers_within_timeout() {
        let home_permits = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let queue_permits = tokio::sync::Semaphore::new(1);
        let held = home_permits.clone().try_acquire_owned().unwrap();

        let waiter = tokio::spawn({
            let home_permits = home_permits.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                drop(held);
                home_permits
            }
        });

        let permit = acquire_home_permit(&home_permits, &queue_permits, Duration::from_millis(200))
            .await
            .expect("queued waiter should acquire once active permit drops");
        waiter.await.unwrap();
        // Queue permit is released as soon as the active permit is granted.
        assert_eq!(queue_permits.available_permits(), 1);
        drop(permit);
        assert_eq!(home_permits.available_permits(), 1);
    }

    #[tokio::test]
    async fn acquire_home_permit_rejects_on_wait_timeout_and_queue_full() {
        let home_permits = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let queue_permits = tokio::sync::Semaphore::new(1);
        let _held = home_permits.clone().try_acquire_owned().unwrap();

        // Queue full: hold the sole queue permit so a second waiter is shed immediately.
        let held_q = queue_permits.try_acquire().unwrap();
        let resp = acquire_home_permit(&home_permits, &queue_permits, Duration::from_millis(200))
            .await
            .expect_err("full queue should reject immediately");
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(resp.headers()[header::RETRY_AFTER], "20");
        assert!(
            axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap()
                .is_empty()
        );
        drop(held_q);

        // Wait timeout: queue slot available, but active permit stays held past timeout.
        let resp = acquire_home_permit(&home_permits, &queue_permits, Duration::from_millis(20))
            .await
            .expect_err("waiter should time out");
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(resp.headers()[header::RETRY_AFTER], "20");
        assert!(
            axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap()
                .is_empty()
        );
        // Queue permit must be released after timeout.
        assert_eq!(queue_permits.available_permits(), 1);
    }
}
