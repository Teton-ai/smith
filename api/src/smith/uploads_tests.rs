use super::*;
use axum::{
    Router,
    routing::{get, post, put},
};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::{sync::Arc, time::Duration};
use tokio::sync::{Mutex, Semaphore};
use uuid::Uuid;

fn test_state(pool: PgPool) -> anyhow::Result<State> {
    State::test_state(pool)
}

fn test_state_with_cdn(pool: PgPool, cdn: Option<&str>) -> anyhow::Result<State> {
    State::test_state_with_cdn(pool, cdn)
}

fn router(state: State) -> Router {
    router_at(state, "/smith")
}

fn router_at(state: State, prefix: &str) -> Router {
    Router::new()
        .route(&format!("{prefix}/upload-sessions"), post(open))
        .route(&format!("{prefix}/upload-sessions/status"), get(status))
        .route(
            &format!("{prefix}/upload-sessions/parts/:number"),
            put(put_part),
        )
        .route(
            &format!("{prefix}/upload-sessions/complete"),
            post(complete),
        )
        .layer(Extension(state))
}

#[tokio::test]
async fn legacy_upload_rejects_traversal_before_storage() -> anyhow::Result<()> {
    use tower::ServiceExt;

    let state = test_state(PgPool::connect_lazy("postgres://127.0.0.1/unused")?)?;
    let credential = state.device_jwt_signer.mint(1, "one")?;
    let app = Router::new()
        .route("/smith/upload", post(crate::smith::route::upload_file))
        .layer(Extension(state));
    let response = app
        .oneshot(
            axum::http::Request::post("/smith/upload")
                .header("authorization", format!("Bearer {credential}"))
                .header("content-type", "multipart/form-data; boundary=x")
                .body(axum::body::Body::from(
                    "--x\r\nContent-Disposition: form-data; name=\"file\"; filename=\"../x\"\r\n\r\nabc\r\n--x--\r\n",
                ))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    Ok(())
}

async fn call(
    app: &Router,
    method: &str,
    path: &str,
    device_token: &str,
    token: Option<&str>,
    body: Vec<u8>,
) -> anyhow::Result<axum::response::Response> {
    use tower::ServiceExt;
    let mut request = axum::http::Request::builder().method(method).uri(path);
    if !device_token.is_empty() {
        request = request.header("authorization", format!("Bearer {device_token}"));
    }
    if let Some(token) = token {
        let mut value = axum::http::HeaderValue::from_str(token)?;
        value.set_sensitive(true);
        request = request.header("x-upload-token", value);
    }
    request = request
        .header("content-length", body.len())
        .header("content-type", "application/json");
    Ok(app
        .clone()
        .oneshot(request.body(axum::body::Body::from(body))?)
        .await?)
}

async fn response_json<T: serde::de::DeserializeOwned>(
    response: axum::response::Response,
) -> anyhow::Result<T> {
    anyhow::ensure!(
        response.status().is_success(),
        "Unexpected route status: {}",
        response.status()
    );
    let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

async fn open_upload(
    app: &Router,
    credential: &str,
    identity: &serde_json::Value,
) -> anyhow::Result<OpenedUpload> {
    response_json(
        call(
            app,
            "POST",
            "/smith/upload-sessions",
            credential,
            None,
            serde_json::to_vec(identity)?,
        )
        .await?,
    )
    .await
}

async fn upload_plan(app: &Router, credential: &str, token: &str) -> anyhow::Result<UploadPlan> {
    response_json(
        call(
            app,
            "GET",
            "/smith/upload-sessions/status",
            credential,
            Some(token),
            vec![],
        )
        .await?,
    )
    .await
}

#[tokio::test]
#[ignore = "Requires isolated Postgres and S3; see api/tests/resumable-uploads.md"]
async fn stateless_routes_verify_tokens_parts_and_completion() -> anyhow::Result<()> {
    let pool = PgPool::connect(&std::env::var("UPLOAD_TEST_DATABASE_URL")?).await?;
    let state = test_state(pool)?;
    let credential = state.device_jwt_signer.mint(1, "one")?;
    let foreign = state.device_jwt_signer.mint(2, "two")?;
    let app = router(state.clone());
    let base = "/smith/upload-sessions";
    let response = call(&app, "POST", base, &credential, None, b"{}".to_vec()).await?;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let bytes: Vec<u8> = (0..PART_SIZE + 29).map(|n| (n % 251) as u8).collect();
    let checksum = format!("{:x}", Sha256::digest(&bytes));
    for sensitive in [false, true] {
        let key = format!("clips/{}.mp4", uuid::Uuid::new_v4());
        let storage_key = format!("devices/1/{key}");
        let identity = serde_json::json!({"key":key,"size_bytes":bytes.len(),"checksum":checksum,"sensitive":sensitive});
        assert_eq!(
            call(&app, "POST", base, "", None, serde_json::to_vec(&identity)?)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let opened = open_upload(&app, &credential, &identity).await?;
        assert!(!opened.upload_id.is_empty());
        assert_eq!(opened.part_size, PART_SIZE);
        let listed = upload_plan(&app, &credential, &opened.token).await?;
        assert_eq!(listed.missing_parts, vec![1, 2]);
        assert!(listed.confirmed_parts.is_empty());
        for (method, suffix) in [
            ("GET", "/status"),
            ("POST", "/complete"),
            ("PUT", "/parts/1"),
        ] {
            assert_eq!(
                call(
                    &app,
                    method,
                    &format!("{base}{suffix}"),
                    &foreign,
                    Some(&opened.token),
                    bytes[..PART_SIZE as usize].to_vec()
                )
                .await?
                .status(),
                StatusCode::FORBIDDEN
            );
        }
        assert_eq!(
            call(
                &app,
                "GET",
                &format!("{base}/status"),
                &credential,
                Some("not-a-token"),
                vec![]
            )
            .await?
            .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call(
                &app,
                "PUT",
                &format!("{base}/parts/1"),
                &credential,
                Some(&opened.token),
                vec![1]
            )
            .await?
            .status(),
            StatusCode::BAD_REQUEST
        );
        let first: UploadPart = response_json(
            call(
                &app,
                "PUT",
                &format!("{base}/parts/1"),
                &credential,
                Some(&opened.token),
                bytes[..PART_SIZE as usize].to_vec(),
            )
            .await?,
        )
        .await?;
        assert_eq!(first.part_number, 1);
        assert_eq!(first.size_bytes, PART_SIZE);
        let listed = upload_plan(&app, &credential, &opened.token).await?;
        assert_eq!(listed.missing_parts, vec![2]);
        assert_eq!(listed.confirmed_parts.len(), 1);
        assert_eq!(listed.confirmed_parts[0].etag, first.etag);
        assert_eq!(
            call(
                &app,
                "POST",
                &format!("{base}/complete"),
                &credential,
                Some(&opened.token),
                vec![]
            )
            .await?
            .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            call(
                &app,
                "PUT",
                &format!("{base}/parts/2"),
                &credential,
                Some(&opened.token),
                bytes[PART_SIZE as usize..].to_vec()
            )
            .await?
            .status(),
            StatusCode::OK
        );
        let bucket = if sensitive {
            "upload-sensitive"
        } else {
            "upload-assets"
        };
        // Covers a lost storage completion reply.
        if sensitive {
            let parts = Storage::list_upload_parts(bucket, &storage_key, &opened.upload_id).await?;
            Storage::complete_multipart(
                bucket,
                &storage_key,
                &opened.upload_id,
                parts
                    .into_iter()
                    .map(|p| s3::serde_types::Part {
                        part_number: p.part_number as u32,
                        etag: p.etag,
                    })
                    .collect(),
            )
            .await?;
        }
        for _ in 0..2 {
            let result: serde_json::Value = response_json(
                call(
                    &app,
                    "POST",
                    &format!("{base}/complete"),
                    &credential,
                    Some(&opened.token),
                    vec![],
                )
                .await?,
            )
            .await?;
            assert_eq!(result["url"], format!("s3://{bucket}/{storage_key}"));
        }
        assert_eq!(
            Storage::download_from_s3(bucket, &storage_key).await?,
            bytes
        );
        let finished = upload_plan(&app, &credential, &opened.token).await?;
        assert_eq!(finished.url, Some(format!("s3://{bucket}/{storage_key}")));

        let other_bytes = b"another device's upload";
        let other_checksum = format!("{:x}", Sha256::digest(other_bytes));
        let other_identity = serde_json::json!({"key":key,"size_bytes":other_bytes.len(),"checksum":other_checksum,"sensitive":sensitive});
        let other_opened = open_upload(&app, &foreign, &other_identity).await?;
        assert_eq!(
            call(
                &app,
                "PUT",
                &format!("{base}/parts/1"),
                &foreign,
                Some(&other_opened.token),
                other_bytes.to_vec()
            )
            .await?
            .status(),
            StatusCode::OK
        );
        let other_completed: serde_json::Value = response_json(
            call(
                &app,
                "POST",
                &format!("{base}/complete"),
                &foreign,
                Some(&other_opened.token),
                vec![],
            )
            .await?,
        )
        .await?;
        assert_eq!(
            other_completed["url"],
            format!("s3://{bucket}/devices/2/{key}")
        );
        assert_eq!(
            Storage::download_from_s3(bucket, &storage_key).await?,
            bytes
        );
    }
    let body = b"replacement upload";
    for missing_on_complete in [false, true] {
        let key = format!("missing/{}", uuid::Uuid::new_v4());
        let storage_key = format!("devices/1/{key}");
        let identity = serde_json::json!({"key":key,"size_bytes":body.len(),"checksum":format!("{:x}",Sha256::digest(body))});
        let opened = open_upload(&app, &credential, &identity).await?;
        if missing_on_complete {
            assert_eq!(
                call(
                    &app,
                    "PUT",
                    &format!("{base}/parts/1"),
                    &credential,
                    Some(&opened.token),
                    body.to_vec()
                )
                .await?
                .status(),
                StatusCode::OK
            );
        }
        Storage::abort_multipart("upload-assets", &storage_key, &opened.upload_id).await?;
        for (method, path, data) in [
            ("GET", "/status", vec![]),
            ("PUT", "/parts/1", body.to_vec()),
            ("POST", "/complete", vec![]),
        ] {
            let response = call(
                &app,
                method,
                &format!("{base}{path}"),
                &credential,
                Some(&opened.token),
                data,
            )
            .await?;
            assert_eq!(response.status(), StatusCode::GONE);
            let error: serde_json::Value =
                serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 1024).await?)?;
            assert_eq!(error["code"], "NoSuchUpload");
        }
        let fresh = open_upload(&app, &credential, &identity).await?;
        assert_ne!(fresh.upload_id, opened.upload_id);
        assert_eq!(
            upload_plan(&app, &credential, &fresh.token)
                .await?
                .missing_parts,
            vec![1]
        );
        assert_eq!(
            call(
                &app,
                "PUT",
                &format!("{base}/parts/1"),
                &credential,
                Some(&fresh.token),
                body.to_vec()
            )
            .await?
            .status(),
            StatusCode::OK
        );
        assert_eq!(
            call(
                &app,
                "POST",
                &format!("{base}/complete"),
                &credential,
                Some(&fresh.token),
                vec![]
            )
            .await?
            .status(),
            StatusCode::OK
        );
        assert_eq!(
            Storage::download_from_s3("upload-assets", &storage_key).await?,
            body
        );
    }
    let bad = open_upload(&app,&credential,&serde_json::json!({"key":format!("checksum/{}",uuid::Uuid::new_v4()),"size_bytes":3,"checksum":"0".repeat(64)})).await?;
    assert_eq!(
        call(
            &app,
            "PUT",
            &format!("{base}/parts/1"),
            &credential,
            Some(&bad.token),
            b"abc".to_vec()
        )
        .await?
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        call(
            &app,
            "POST",
            &format!("{base}/complete"),
            &credential,
            Some(&bad.token),
            vec![]
        )
        .await?
        .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let expired = state.config.upload_token_key.sign(&UploadClaims {
        device_id: 1,
        bucket: "upload-assets".into(),
        key: "expired".into(),
        upload_id: "expired".into(),
        size_bytes: 3,
        checksum: "a".repeat(64),
        crc64nvme: None,
        expires_at: chrono::Utc::now().timestamp() - 1,
    })?;
    assert_eq!(
        call(
            &app,
            "GET",
            &format!("{base}/status"),
            &credential,
            Some(&expired),
            vec![]
        )
        .await?
        .status(),
        StatusCode::GONE
    );
    Ok(())
}

#[tokio::test]
#[ignore = "Requires isolated Postgres and S3; see api/tests/resumable-uploads.md"]
async fn full_transfer_capacity_rejects_only_data_transfers() -> anyhow::Result<()> {
    let pool = PgPool::connect(&std::env::var("UPLOAD_TEST_DATABASE_URL")?).await?;
    let state = test_state(pool)?;
    let credential = state.device_jwt_signer.mint(1, "one")?;
    let app = router(state.clone())
        .route("/smith/upload", post(crate::smith::route::upload_file))
        .layer(Extension(state.clone()));
    let base = "/smith/upload-sessions";
    let body = b"abc";
    let key = format!("capacity/{}", uuid::Uuid::new_v4());
    let identity = serde_json::json!({"key":key,"size_bytes":3,"checksum":format!("{:x}",Sha256::digest(body))});
    let opened = open_upload(&app, &credential, &identity).await?;
    let part = format!("{base}/parts/1");
    let response = call(
        &app,
        "PUT",
        &part,
        &credential,
        Some(&opened.token),
        body.to_vec(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);

    let _full = state.upload_permits.acquire_many(4).await?;
    let response = call(
        &app,
        "PUT",
        &part,
        &credential,
        Some(&opened.token),
        body.to_vec(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()["retry-after"], "30");
    let error: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 1024).await?)?;
    assert_eq!(error["code"], "UploadCapacity");

    let listed = upload_plan(&app, &credential, &opened.token).await?;
    assert_eq!(listed.missing_parts, Vec::<i32>::new());
    assert_eq!(listed.confirmed_parts.len(), 1);
    let completed: serde_json::Value = response_json(
        call(
            &app,
            "POST",
            &format!("{base}/complete"),
            &credential,
            Some(&opened.token),
            vec![],
        )
        .await?,
    )
    .await?;
    assert_eq!(
        completed["url"],
        format!("s3://upload-assets/devices/1/{key}")
    );
    let other = serde_json::json!({"key":format!("capacity/{}", uuid::Uuid::new_v4()),"size_bytes":3,"checksum":"a".repeat(64)});
    assert_eq!(
        open_upload(&app, &credential, &other).await?.part_size,
        PART_SIZE
    );

    use tower::ServiceExt;
    let legacy = axum::http::Request::post("/smith/upload")
        .header("authorization", format!("Bearer {credential}"))
        .header("content-type", "multipart/form-data; boundary=x")
        .body(axum::body::Body::from(
            "--x\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a\"\r\n\r\nabc\r\n--x--\r\n",
        ))?;
    let response = app.clone().oneshot(legacy).await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()["retry-after"], "30");
    Ok(())
}

/// Sends a CDN part URL to storage the way the CloudFront behavior does:
/// the prefix maps to a bucket, the bucket goes into the host, and the
/// signed path and query stay the same.
async fn put_through_cdn(cdn: &str, url: &str, bytes: Vec<u8>) -> anyhow::Result<String> {
    let rest = url
        .strip_prefix(cdn)
        .ok_or_else(|| anyhow::anyhow!("Part URL is not on the CDN"))?;
    let (bucket, signed) = if let Some(signed) = rest.strip_prefix("/assets/") {
        ("upload-assets", signed)
    } else if let Some(signed) = rest.strip_prefix("/sensitive/") {
        ("upload-sensitive", signed)
    } else {
        anyhow::bail!("Part URL has no CDN prefix");
    };
    let endpoint = reqwest::Url::parse(&std::env::var("AWS_ENDPOINT")?)?;
    let host = endpoint
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("AWS_ENDPOINT has no host"))?;
    let port = endpoint
        .port_or_known_default()
        .ok_or_else(|| anyhow::anyhow!("AWS_ENDPOINT has no port"))?;
    let origin = format!("{bucket}.{host}");
    let address = tokio::net::lookup_host((host, port))
        .await?
        .next()
        .ok_or_else(|| anyhow::anyhow!("AWS_ENDPOINT does not resolve"))?;
    let response = reqwest::Client::builder()
        .resolve(&origin, address)
        .build()?
        .put(format!("{}://{origin}:{port}/{signed}", endpoint.scheme()))
        .body(bytes)
        .send()
        .await?;
    anyhow::ensure!(
        response.status().is_success(),
        "Storage refused the CDN part: {}",
        response.status()
    );
    Ok(response
        .headers()
        .get("etag")
        .and_then(|etag| etag.to_str().ok())
        .unwrap_or_default()
        .to_string())
}

#[tokio::test]
#[ignore = "Requires isolated Postgres and S3; see api/tests/resumable-uploads.md"]
async fn status_gives_signed_cdn_part_urls_without_transfer_permits() -> anyhow::Result<()> {
    let cdn = "https://cdn.test/device-uploads";
    let pool = PgPool::connect(&std::env::var("UPLOAD_TEST_DATABASE_URL")?).await?;
    let state = test_state_with_cdn(pool, Some(cdn))?;
    let credential = state.device_jwt_signer.mint(1, "one")?;
    let app = router(state.clone());
    let _full = state.upload_permits.acquire_many(4).await?;
    let bytes: Vec<u8> = (0..PART_SIZE + 29).map(|n| (n % 251) as u8).collect();
    let checksum = format!("{:x}", Sha256::digest(&bytes));
    for (sensitive, prefix, bucket) in [
        (false, "assets", "upload-assets"),
        (true, "sensitive", "upload-sensitive"),
    ] {
        let key = format!("cdn/{}.mp4", uuid::Uuid::new_v4());
        let storage_key = format!("devices/1/{key}");
        let identity = serde_json::json!({"key":key,"size_bytes":bytes.len(),"checksum":checksum,"sensitive":sensitive});
        let opened = open_upload(&app, &credential, &identity).await?;
        let listed = upload_plan(&app, &credential, &opened.token).await?;
        assert_eq!(listed.missing_parts, vec![1, 2]);
        let numbers: Vec<i32> = listed
            .part_urls
            .iter()
            .map(|part| part.part_number)
            .collect();
        assert_eq!(numbers, vec![1, 2]);
        for (part, chunk) in listed
            .part_urls
            .iter()
            .zip(bytes.chunks(PART_SIZE as usize))
        {
            assert!(
                part.url.starts_with(&format!("{cdn}/{prefix}/")),
                "{prefix} part URL"
            );
            assert!(part.url.contains(&format!("/{storage_key}?")));
            assert!(
                part.url
                    .contains(&format!("partNumber={}", part.part_number))
            );
            assert!(part.url.contains("uploadId="));
            assert!(
                !put_through_cdn(cdn, &part.url, chunk.to_vec())
                    .await?
                    .is_empty()
            );
        }
        let listed = upload_plan(&app, &credential, &opened.token).await?;
        assert!(listed.missing_parts.is_empty());
        assert!(listed.part_urls.is_empty());
        let completed: serde_json::Value = response_json(
            call(
                &app,
                "POST",
                "/smith/upload-sessions/complete",
                &credential,
                Some(&opened.token),
                vec![],
            )
            .await?,
        )
        .await?;
        assert_eq!(completed["url"], format!("s3://{bucket}/{storage_key}"));
    }
    Ok(())
}

#[tokio::test]
#[ignore = "Requires Postgres, S3, and an upload client executable; see api/tests/resumable-uploads.md"]
async fn client_contract_resumes_across_real_smith_routes() -> anyhow::Result<()> {
    use axum::{middleware, response::IntoResponse};
    use std::sync::atomic::{AtomicBool, Ordering};
    let pool = PgPool::connect(&std::env::var("UPLOAD_TEST_DATABASE_URL")?).await?;
    sqlx::query("UPDATE device SET token='test-device-jwt' WHERE id=1")
        .execute(&pool)
        .await?;
    let state = test_state(pool.clone())?;
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let trace = attempts.clone();
    let fail_part = Arc::new(AtomicBool::new(true));
    let lose_complete = Arc::new(AtomicBool::new(true));
    let app = router_at(state, "").layer(middleware::from_fn(
        move |mut request: axum::extract::Request, next: middleware::Next| {
            let fail_part = fail_part.clone();
            let lose_complete = lose_complete.clone();
            let trace = trace.clone();
            async move {
                let path = request.uri().path().to_owned();
                if path.contains("/parts/")
                    && let Some(number) =
                        path.rsplit('/').next().and_then(|s| s.parse::<i32>().ok())
                {
                    trace.lock().await.push(number);
                }
                if path.ends_with("/parts/2") && fail_part.swap(false, Ordering::SeqCst) {
                    axum::body::to_bytes(request.into_body(), PART_SIZE as usize)
                        .await
                        .unwrap();
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                request
                    .headers_mut()
                    .insert("authorization", "Bearer test-device-jwt".parse().unwrap());
                let response = next.run(request).await;
                if path.ends_with("/complete")
                    && response.status().is_success()
                    && lose_complete.swap(false, Ordering::SeqCst)
                {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                response
            }
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let key = format!("contract/{}.mp4", Uuid::new_v4());
    let output = tokio::time::timeout(
        Duration::from_secs(180),
        tokio::process::Command::new(std::env::var("UPLOAD_TEST_CLIENT_BINARY")?)
            .env("UPLOAD_TEST_SMITH_URL", base)
            .env("UPLOAD_TEST_KEY", &key)
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    assert!(
        output.status.success(),
        "{}\n{}\nattempts: {:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
        *attempts.lock().await
    );
    assert_eq!(*attempts.lock().await, vec![1, 2, 2]);
    let expected: Vec<u8> = (0..PART_SIZE + 27).map(|n| (n % 251) as u8).collect();
    assert_eq!(
        Storage::download_from_s3("upload-sensitive", &format!("devices/1/{key}")).await?,
        expected
    );
    server.abort();
    Ok(())
}

fn stalled_body(initial: &'static [u8]) -> reqwest::Body {
    reqwest::Body::wrap_stream(futures::stream::unfold(0u8, move |step| async move {
        match step {
            0 => Some((
                Ok::<axum::body::Bytes, std::io::Error>(axum::body::Bytes::from_static(initial)),
                1,
            )),
            _ => std::future::pending().await,
        }
    }))
}

#[tokio::test]
async fn loopback_put_part_returns_408_and_releases_permit_on_stall_and_s3_timeout()
-> anyhow::Result<()> {
    use axum::{body::Body, http::Request, response::IntoResponse};
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;

    let mut state = test_state(PgPool::connect_lazy("postgres://127.0.0.1/unused")?)?;
    state.upload_permits = Arc::new(Semaphore::new(1));
    let device_jwt = state.device_jwt_signer.mint(1, "1423925028380")?;
    let upload_token = state.config.upload_token_key.sign(&UploadClaims {
        device_id: 1,
        bucket: "upload-assets".into(),
        key: "clips/stalled.mp4".into(),
        upload_id: "up-1".into(),
        size_bytes: 10,
        checksum: "a".repeat(64),
        crc64nvme: None,
        expires_at: chrono::Utc::now().timestamp() + 3600,
    })?;

    let first_chunk_at_s3 = Arc::new(Notify::new());
    let s3_return_timeout = Arc::new(AtomicBool::new(false));
    let s3_received = Arc::new(Mutex::new(Vec::<u8>::new()));
    let s3_app = Router::new().route(
        "/part",
        put({
            let first_chunk_at_s3 = first_chunk_at_s3.clone();
            let s3_return_timeout = s3_return_timeout.clone();
            let s3_received = s3_received.clone();
            move |request: Request<Body>| {
                let first_chunk_at_s3 = first_chunk_at_s3.clone();
                let s3_return_timeout = s3_return_timeout.clone();
                let s3_received = s3_received.clone();
                async move {
                    if s3_return_timeout.load(Ordering::Acquire) {
                        return (
                            StatusCode::BAD_REQUEST,
                            "<Error><Code>RequestTimeout</Code><Message>socket timeout</Message></Error>",
                        )
                            .into_response();
                    }
                    let mut stream = request.into_body().into_data_stream();
                    let mut collected = Vec::new();
                    while let Some(chunk) = stream.next().await {
                        match chunk {
                            Ok(bytes) => {
                                if collected.is_empty() && !bytes.is_empty() {
                                    first_chunk_at_s3.notify_one();
                                }
                                collected.extend_from_slice(&bytes);
                            }
                            Err(_) => return StatusCode::BAD_REQUEST.into_response(),
                        }
                    }
                    *s3_received.lock().await = collected;
                    (StatusCode::OK, [("etag", "\"part-1\"")]).into_response()
                }
            }
        }),
    );
    let s3_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let s3_url = format!("http://{}/part", s3_listener.local_addr()?);
    let s3_server = tokio::spawn(async move { axum::serve(s3_listener, s3_app).await });

    let smith_app = Router::new()
        .route(
            "/smith/upload-sessions/parts/:number",
            put({
                let s3_url = s3_url.clone();
                move |device: AuthedDevice,
                      Extension(state): Extension<State>,
                      Path(number): Path<i32>,
                      request: axum::extract::Request| {
                    let s3_url = s3_url.clone();
                    async move {
                        put_part_with(
                            device,
                            state,
                            number,
                            request,
                            Duration::from_millis(80),
                            |_claims, _number, body, size| async move {
                                crate::storage::put_presigned_part(&s3_url, body, size).await
                            },
                        )
                        .await
                    }
                }
            }),
        )
        .layer(Extension(state.clone()));
    let smith_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let part_url = format!(
        "http://{}/smith/upload-sessions/parts/1",
        smith_listener.local_addr()?
    );
    let smith_server = tokio::spawn(async move { axum::serve(smith_listener, smith_app).await });

    let client = reqwest::Client::new();

    // 1. Stalled device body: permit is held while streaming, then released with 408.
    let stalled_request = tokio::spawn({
        let client = client.clone();
        let part_url = part_url.clone();
        let device_jwt = device_jwt.clone();
        let upload_token = upload_token.clone();
        async move {
            client
                .put(part_url)
                .bearer_auth(device_jwt)
                .header("x-upload-token", upload_token)
                .header("content-length", 10)
                .body(stalled_body(b"hello"))
                .send()
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(2), first_chunk_at_s3.notified()).await?;
    assert_eq!(state.upload_permits.available_permits(), 0);
    let response = tokio::time::timeout(Duration::from_secs(2), stalled_request).await???;
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    let body: serde_json::Value = response.json().await?;
    assert_eq!(body["code"], "UploadTimeout");
    assert_eq!(state.upload_permits.available_permits(), 1);

    // 2. Subsequent healthy part upload acquires the freed permit and succeeds.
    let ok = client
        .put(&part_url)
        .bearer_auth(&device_jwt)
        .header("x-upload-token", &upload_token)
        .header("content-length", 10)
        .body(b"helloworld".to_vec())
        .send()
        .await?;
    assert_eq!(ok.status(), StatusCode::OK);
    let uploaded: UploadPart = ok.json().await?;
    assert_eq!(uploaded.part_number, 1);
    assert_eq!(uploaded.etag, "\"part-1\"");
    assert_eq!(uploaded.size_bytes, 10);
    assert_eq!(*s3_received.lock().await, b"helloworld");
    assert_eq!(state.upload_permits.available_permits(), 1);

    // 3. S3 returning 400 RequestTimeout maps to 408 UploadTimeout and frees the permit.
    s3_return_timeout.store(true, Ordering::Release);
    let s3_timed_out = tokio::time::timeout(
        Duration::from_secs(2),
        client
            .put(&part_url)
            .bearer_auth(&device_jwt)
            .header("x-upload-token", &upload_token)
            .header("content-length", 10)
            .body(stalled_body(b"hello"))
            .send(),
    )
    .await??;
    assert_eq!(s3_timed_out.status(), StatusCode::REQUEST_TIMEOUT);
    let body: serde_json::Value = s3_timed_out.json().await?;
    assert_eq!(body["code"], "UploadTimeout");
    assert_eq!(state.upload_permits.available_permits(), 1);

    smith_server.abort();
    s3_server.abort();
    Ok(())
}

#[tokio::test]
async fn loopback_put_part_408_propagates_through_streaming_proxy() -> anyhow::Result<()> {
    use axum::{body::Body, http::Request, response::IntoResponse};

    let mut state = test_state(PgPool::connect_lazy("postgres://127.0.0.1/unused")?)?;
    state.upload_permits = Arc::new(Semaphore::new(1));
    let device_jwt = state.device_jwt_signer.mint(1, "1423925028380")?;
    let upload_token = state.config.upload_token_key.sign(&UploadClaims {
        device_id: 1,
        bucket: "upload-assets".into(),
        key: "clips/proxied.mp4".into(),
        upload_id: "up-2".into(),
        size_bytes: 10,
        checksum: "a".repeat(64),
        crc64nvme: None,
        expires_at: chrono::Utc::now().timestamp() + 3600,
    })?;

    let s3_app = Router::new().route(
        "/part",
        put(|request: Request<Body>| async move {
            match axum::body::to_bytes(request.into_body(), 1024).await {
                Ok(_) => (StatusCode::OK, [("etag", "\"part-1\"")]).into_response(),
                Err(_) => StatusCode::BAD_REQUEST.into_response(),
            }
        }),
    );
    let s3_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let s3_url = format!("http://{}/part", s3_listener.local_addr()?);
    let s3_server = tokio::spawn(async move { axum::serve(s3_listener, s3_app).await });

    let smith_app = Router::new()
        .route(
            "/smith/upload-sessions/parts/:number",
            put({
                let s3_url = s3_url.clone();
                move |device: AuthedDevice,
                      Extension(state): Extension<State>,
                      Path(number): Path<i32>,
                      request: axum::extract::Request| {
                    let s3_url = s3_url.clone();
                    async move {
                        put_part_with(
                            device,
                            state,
                            number,
                            request,
                            Duration::from_millis(80),
                            |_claims, _number, body, size| async move {
                                crate::storage::put_presigned_part(&s3_url, body, size).await
                            },
                        )
                        .await
                    }
                }
            }),
        )
        .layer(Extension(state.clone()));
    let smith_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let smith_base = format!("http://{}/smith", smith_listener.local_addr()?);
    let smith_server = tokio::spawn(async move { axum::serve(smith_listener, smith_app).await });

    // Mirrors plex's session_proxy streaming forwarder (plex/src/server/upload.rs).
    let proxy_client = reqwest::Client::new();
    let proxy_app = Router::new().route(
        "/upload-sessions/parts/:number",
        put({
            let proxy_client = proxy_client.clone();
            let smith_base = smith_base.clone();
            let device_jwt = device_jwt.clone();
            move |request: Request<Body>| {
                let proxy_client = proxy_client.clone();
                let smith_base = smith_base.clone();
                let device_jwt = device_jwt.clone();
                async move {
                    let (parts, body) = request.into_parts();
                    let mut headers = parts.headers;
                    headers.remove("host");
                    headers.remove("authorization");
                    let upstream = match proxy_client
                        .request(parts.method, format!("{smith_base}{}", parts.uri))
                        .headers(headers)
                        .bearer_auth(device_jwt)
                        .body(reqwest::Body::wrap_stream(body.into_data_stream()))
                        .send()
                        .await
                    {
                        Ok(response) => response,
                        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
                    };
                    let status = upstream.status();
                    let mut response_headers = upstream.headers().clone();
                    response_headers.remove("connection");
                    response_headers.remove("transfer-encoding");
                    (
                        status,
                        response_headers,
                        Body::from_stream(upstream.bytes_stream()),
                    )
                        .into_response()
                }
            }
        }),
    );
    let proxy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let proxy_url = format!(
        "http://{}/upload-sessions/parts/1",
        proxy_listener.local_addr()?
    );
    let proxy_server = tokio::spawn(async move { axum::serve(proxy_listener, proxy_app).await });

    let response = tokio::time::timeout(
        Duration::from_secs(2),
        reqwest::Client::new()
            .put(&proxy_url)
            .header("x-upload-token", &upload_token)
            .header("content-length", 10)
            .body(stalled_body(b"hello"))
            .send(),
    )
    .await??;
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    let body: serde_json::Value = response.json().await?;
    assert_eq!(body["code"], "UploadTimeout");
    assert_eq!(state.upload_permits.available_permits(), 1);

    proxy_server.abort();
    smith_server.abort();
    s3_server.abort();
    Ok(())
}
