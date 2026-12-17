use crate::State;
use crate::config::Config;
use crate::middlewares::authorization;
use crate::package::Package;
use crate::storage::{self, Storage};
use crate::user::CurrentUser;
use axum::body::Body;
use axum::extract::{Path, Query};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use axum_typed_multipart::{FieldData, TryFromMultipart, TypedMultipart};
use futures::TryStreamExt;
use s3::error::S3Error;
use serde::Deserialize;
use smith::utils::schema;
use std::error::Error;
use std::io::{Cursor, Read};
use tempfile::NamedTempFile;
use tracing::{debug, error, warn};
use utoipa::IntoParams;

const PACKAGES_TAG: &str = "packages";

#[utoipa::path(
    get,
    path = "/packages",
    responses(
        (status = 200, description = "List of registered packages", body = Vec<Package>),
        (status = 500, description = "Failure", body = String),
    ),
    security(
        ("auth_token" = [])
    ),
    tag = PACKAGES_TAG
)]
pub async fn get_packages(
    Extension(state): Extension<State>,
) -> axum::response::Result<Json<Vec<schema::Package>>, StatusCode> {
    let packages = sqlx::query_as!(
        schema::Package,
        "SELECT * FROM package ORDER BY package.created_at DESC"
    )
    .fetch_all(&state.pg_pool)
    .await
    .map_err(|err| {
        error!("Failed to get packages {err}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    Ok(Json(packages))
}

#[derive(Debug, TryFromMultipart, utoipa::ToSchema)]
pub struct ReleasePackageRequest {
    #[schema(format = Binary, value_type = String)]
    #[form_data(limit = "1Gib")]
    file: FieldData<NamedTempFile>,
}

#[utoipa::path(
    put,
    path = "/packages",
    request_body(content = ReleasePackageRequest, content_type = "multipart/form-data"),
    responses(
        (status = 403, description = "Missing releases:write permission"),
        (status = 200, description = "Sucess releasing package"),
        (status = 400, description = "Unsafe package filename"),
        (status = 500, description = "Failure", body = String),
    ),
    security(
        ("auth_token" = [])
    ),
    tag = PACKAGES_TAG
)]
pub async fn release_package(
    Extension(state): Extension<State>,
    Extension(current_user): Extension<CurrentUser>,
    TypedMultipart(ReleasePackageRequest { mut file }): TypedMultipart<ReleasePackageRequest>,
) -> axum::response::Result<StatusCode, StatusCode> {
    if !authorization::can_release(&current_user) {
        return Err(StatusCode::FORBIDDEN);
    }
    let file_name = file.metadata.file_name.unwrap_or(String::from("data.bin"));
    if !is_safe_package_file_name(&file_name) {
        warn!("Rejected unsafe package filename");
        return Err(StatusCode::BAD_REQUEST);
    }

    let mut buf = Vec::new();
    file.contents.read_to_end(&mut buf).map_err(|err| {
        error!("error: failed to release package {:?}", err);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    let (pkg_name, pkg_version, pkg_arch) = if file_name.ends_with(".AppImage") {
        parse_appimage_filename(&file_name).ok_or_else(|| {
            error!("Failed to parse AppImage filename: {}", file_name);
            StatusCode::BAD_REQUEST
        })?
    } else {
        let mut cursor = Cursor::new(&buf);
        let mut pkg = debpkg::DebPkg::parse(&mut cursor).map_err(|err| {
            error!("Failed to parse deb package: {:?}", err);
            StatusCode::BAD_REQUEST
        })?;

        let control_tar = pkg.control().map_err(|err| {
            error!("Failed to get control from deb package: {:?}", err);
            StatusCode::BAD_REQUEST
        })?;
        let control = debpkg::Control::extract(control_tar).map_err(|err| {
            error!("Failed to extract control from deb package: {:?}", err);
            StatusCode::BAD_REQUEST
        })?;
        let arch = control.get("Architecture").ok_or_else(|| {
            error!("Missing Architecture field in deb package");
            StatusCode::BAD_REQUEST
        })?;
        (
            control.name().to_string(),
            control.version().to_string(),
            arch.to_string(),
        )
    };

    debug!("File Name: {}", file_name);
    debug!("Package Name: {}", pkg_name);
    debug!("Package Version: {}", pkg_version);
    debug!("Package Architecture: {}", pkg_arch);

    Package::new(
        &pkg_name,
        &pkg_version,
        &pkg_arch,
        &file_name,
        &buf,
        state.config,
        &state.pg_pool,
    )
    .await
    .map_err(|err| {
        error!("error: Failed to save package: {:?}", err);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    Ok(StatusCode::OK)
}

/// Parses AppImage filename in format "Name_Version_Arch.AppImage"
/// e.g. "Teton Craft Table_0.1.0_amd64.AppImage" -> ("Teton Craft Table", "0.1.0", "amd64")
fn parse_appimage_filename(filename: &str) -> Option<(String, String, String)> {
    let name_without_ext = filename.strip_suffix(".AppImage")?;
    let parts: Vec<&str> = name_without_ext.rsplitn(3, '_').collect();
    if parts.len() != 3 {
        return None;
    }
    let arch = parts[0].to_string();
    let version = parts[1].to_string();
    let name = parts[2].to_string();
    Some((name, version, arch))
}

fn is_safe_package_file_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name
            .chars()
            .any(|character| matches!(character, '/' | '\\' | '\0'))
}

#[cfg(test)]
mod tests {
    use super::is_safe_package_file_name;

    #[test]
    fn package_filename_safety() {
        for name in ["../x.deb", "/etc/x", "a\\b.deb", "bad\0name.deb", "..", ""] {
            assert!(
                !is_safe_package_file_name(name),
                "{name:?} should be rejected"
            );
        }

        for name in [
            "smith_1.2.3_amd64.deb",
            "Teton Craft Table_0.1.0_amd64.AppImage",
        ] {
            assert!(
                is_safe_package_file_name(name),
                "{name:?} should be accepted"
            );
        }
    }
}

#[utoipa::path(
    get,
    path = "/packages/{package_name}/latest",
    params(
        ("package_name" = String, Path, description = "Package name")
    ),
    responses(
        (status = 200, description = "Latest version of the package", body = Package),
        (status = 404, description = "Package not found"),
        (status = 500, description = "Failure", body = String),
    ),
    security(
        ("auth_token" = [])
    ),
    tag = PACKAGES_TAG
)]
pub async fn get_package_latest(
    Path(package_name): Path<String>,
    Extension(state): Extension<State>,
) -> axum::response::Result<Json<Package>, StatusCode> {
    let package = sqlx::query_as!(
        Package,
        "SELECT * FROM package WHERE name = $1 ORDER BY created_at DESC LIMIT 1",
        package_name
    )
    .fetch_optional(&state.pg_pool)
    .await
    .map_err(|err| {
        error!("Failed to get latest package {err}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    match package {
        Some(pkg) => Ok(Json(pkg)),
        None => Err(StatusCode::NOT_FOUND),
    }
}

/// Streams a package from S3 by its file name.
/// Returns a streaming response with the package data.
pub async fn stream_package_from_s3(
    file_name: &str,
    config: &Config,
) -> Result<Response, Response> {
    let region = match std::env::var("AWS_ENDPOINT") {
        Ok(endpoint) => s3::Region::Custom {
            region: config.aws_region.clone(),
            endpoint,
        },
        Err(_) => config.aws_region.parse().map_err(|e| {
            error!("Failed to parse AWS region: {:?}", e);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        })?,
    };
    let bucket = Storage::bucket_in_region(&config.packages_bucket_name, region)
        .await
        .map_err(|e| {
            error!("Failed to create S3 bucket: {:?}", e);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        })?;

    let stream = bucket.get_object_stream(file_name).await.map_err(|e| {
        error!("Failed to get package from S3: {:?}", e);
        match e {
            S3Error::HttpFailWithBody(404, _) => (
                StatusCode::NOT_FOUND,
                format!("{} package not found", file_name),
            )
                .into_response(),
            _ => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    })?;

    let adapted_stream = stream
        .bytes
        .map_ok(|data| data)
        .map_err(|e| Box::new(e) as Box<dyn Error + Send + Sync + 'static>);

    let body = Body::from_stream(adapted_stream);

    Ok(Response::new(body).into_response())
}

#[derive(Debug, Deserialize)]
pub struct DownloadPackageQuery {
    pub name: String,
}

#[utoipa::path(
    get,
    path = "/packages/download",
    params(
        ("name" = String, Query, description = "File name of the package to download")
    ),
    responses(
        (status = 200, description = "Package data", content_type = "application/octet-stream"),
        (status = 404, description = "Package not found"),
        (status = 500, description = "Internal server error")
    ),
    security(
        ("auth_token" = [])
    ),
    tag = PACKAGES_TAG
)]
pub async fn download_package(
    Extension(state): Extension<State>,
    Query(params): Query<DownloadPackageQuery>,
) -> Result<Response, Response> {
    stream_package_from_s3(&params.name, state.config).await
}

#[derive(Deserialize, Debug, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SignedDownloadParams {
    name: String,
}

#[utoipa::path(
    get,
    path = "/packages/download/signed",
    params(
        SignedDownloadParams
    ),
    responses(
        (status = 302, description = "Redirect to file stream", content_type = "application/octet-stream"),
        (status = 400, description = "Bad request"),
        (status = 500, description = "Internal server error")
    ),
    security(
        ("auth_token" = [])
    ),
    tag = PACKAGES_TAG
)]
pub async fn get_signed_package_link(
    Query(params): Query<SignedDownloadParams>,
    Extension(state): Extension<State>,
) -> Result<axum::response::Response<Body>, StatusCode> {
    tracing::info!("Made it here at least");

    let file_name = &params.name;

    let mut response = storage::Storage::download_package_from_cdn(
        &state.config.packages_bucket_name,
        Some(""),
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
    })?;

    // Append redirect to response here
    *response.status_mut() = StatusCode::FOUND;

    Ok(response)
}
