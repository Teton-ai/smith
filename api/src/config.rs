use anyhow::Context;
use axum::http::HeaderMap;
use std::collections::{HashMap, HashSet};
use std::env;
use std::net::IpAddr;
use std::time::Duration;
use tokio::sync::Semaphore;
use tracing::{info, warn};

#[derive(Debug)]
pub struct VictoriaMetricsClient {
    pub client: reqwest::Client,
    pub url: String,
}

impl VictoriaMetricsClient {
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        Self::from_vars(
            "VICTORIA_METRICS_URL_FLEET",
            "VICTORIA_METRICS_AUTH_TOKEN_FLEET",
        )
    }

    /// Reads use a separate vmauth user: the writer credential is scoped to
    /// `/opentelemetry/v1/metrics` and is rejected on the query paths. The URL
    /// here is the vmauth base, not a specific endpoint.
    pub fn from_env_read() -> anyhow::Result<Option<Self>> {
        Self::from_vars(
            "VICTORIA_METRICS_READ_URL_FLEET",
            "VICTORIA_METRICS_READ_AUTH_TOKEN_FLEET",
        )
    }

    fn from_vars(url_var: &str, token_var: &str) -> anyhow::Result<Option<Self>> {
        let (Some(url), Some(auth_token)) = (env::var(url_var).ok(), env::var(token_var).ok())
        else {
            warn!("VictoriaMetrics is not configured: {url_var} and {token_var} must both be set");
            return Ok(None);
        };

        let mut headers = HeaderMap::new();
        let auth = format!("Basic {}", auth_token);
        headers.insert(
            "authorization",
            auth.parse()
                .context("built an invalid VictoriaMetrics authorization header")?,
        );
        let client = reqwest::Client::builder()
            .default_headers(headers)
            .timeout(Duration::from_secs(60))
            .build()
            .context("failed to build VictoriaMetrics HTTP client")?;

        info!(url = %url, "Configured VictoriaMetrics target ({url_var})");
        Ok(Some(VictoriaMetricsClient { client, url }))
    }
}

#[derive(Debug)]
pub struct CloudFrontConfig {
    pub package_domain_name: String,
    pub package_key_pair_id: String,
    pub package_private_key: String,
}

impl CloudFrontConfig {
    pub fn new() -> anyhow::Result<CloudFrontConfig> {
        Ok(CloudFrontConfig {
            package_domain_name: env::var("CLOUDFRONT_DOMAIN_NAME")
                .context("CLOUDFRONT_PACKAGE_DOMAIN_NAME is required.")?,
            package_key_pair_id: env::var("CLOUDFRONT_PACKAGE_KEY_PAIR_ID")
                .context("CLOUDFRONT_PACKAGE_KEY_PAIR_ID is required.")?,
            package_private_key: env::var("CLOUDFRONT_PACKAGE_PRIVATE_KEY")
                .context("CLOUDFRONT_PACKAGE_PRIVATE_KEY is required.")?,
        })
    }
}

/// The remote MCP server at `/mcp`.
///
/// A separate OAuth resource is needed when the dashboard audience does not
/// identify the public Smith server.
#[derive(Debug)]
pub struct McpConfig {
    /// The public resource identifier and the audience MCP accepts in tokens.
    pub resource_url: String,
    /// RFC 9728 metadata location: the well-known path inserted before the
    /// resource URL's path.
    pub resource_metadata_url: String,
    /// `Host` values the MCP transport accepts, guarding against DNS rebinding.
    pub allowed_hosts: Vec<String>,
}

impl McpConfig {
    pub(crate) fn resolve(auth0_audience: &str, mcp_resource_url: Option<&str>) -> Option<Self> {
        let (setting, resource_url) = match mcp_resource_url {
            Some(url) => ("MCP_RESOURCE_URL", url),
            None => ("AUTH0_AUDIENCE", auth0_audience),
        };

        let config = Self::from_url(resource_url, mcp_resource_url.is_some());
        match config {
            Ok(mcp) => {
                info!(resource_url = %mcp.resource_url, "Configured MCP server");
                Some(mcp)
            }
            Err(err) => {
                warn!("MCP server disabled: {setting} is not usable as a resource URL: {err}");
                None
            }
        }
    }

    fn from_url(resource_url: &str, explicit: bool) -> anyhow::Result<Self> {
        let url = reqwest::Url::parse(resource_url).context("must be an absolute URL")?;
        let host = url.host_str().context("must include a host")?;
        let origin = url.origin().ascii_serialization();
        if explicit {
            anyhow::ensure!(
                url.scheme() == "https" && resource_url == format!("{origin}/mcp"),
                "must be the canonical public HTTPS URL ending in /mcp"
            );
        }
        let mut allowed_hosts = vec![host.to_string()];
        if let Some(port) = url.port() {
            allowed_hosts.push(format!("{host}:{port}"));
        }
        let resource_metadata_url = format!(
            "{origin}/.well-known/oauth-protected-resource{}",
            url.path().trim_end_matches('/')
        );

        Ok(McpConfig {
            resource_url: resource_url.to_owned(),
            resource_metadata_url,
            allowed_hosts,
        })
    }
}

#[cfg(test)]
mod mcp_config_tests {
    use super::McpConfig;

    #[test]
    fn origin_audience_serves_metadata_at_the_root() -> anyhow::Result<()> {
        let mcp = McpConfig::from_url("https://api.example.com", false)?;
        assert_eq!(mcp.resource_url, "https://api.example.com");
        assert_eq!(
            mcp.resource_metadata_url,
            "https://api.example.com/.well-known/oauth-protected-resource"
        );
        assert_eq!(mcp.allowed_hosts, vec!["api.example.com"]);
        Ok(())
    }

    #[test]
    fn non_url_audience_disables_mcp() {
        assert!(McpConfig::resolve("smith-api", None).is_none());
    }

    #[test]
    fn metadata_url_inserts_well_known_before_the_path() -> anyhow::Result<()> {
        let mcp = McpConfig::from_url("https://api.example.com/mcp", true)?;
        assert_eq!(mcp.resource_url, "https://api.example.com/mcp");
        assert_eq!(
            mcp.resource_metadata_url,
            "https://api.example.com/.well-known/oauth-protected-resource/mcp"
        );
        assert_eq!(mcp.allowed_hosts, vec!["api.example.com"]);
        Ok(())
    }

    #[test]
    fn explicit_ports_are_allowed_hosts_too() -> anyhow::Result<()> {
        let mcp = McpConfig::from_url("http://localhost:8080/mcp", false)?;
        assert_eq!(
            mcp.resource_metadata_url,
            "http://localhost:8080/.well-known/oauth-protected-resource/mcp"
        );
        assert_eq!(mcp.allowed_hosts, vec!["localhost", "localhost:8080"]);
        Ok(())
    }

    #[test]
    fn relative_urls_are_rejected() {
        assert!(McpConfig::from_url("/mcp", false).is_err());
    }

    #[test]
    fn invalid_explicit_resources_disable_mcp_without_falling_back() {
        for resource in [
            "",
            "http://api.example.com/mcp",
            "https://api.example.com",
            "https://api.example.com/mcp/",
            "https://api.example.com/mcp?other=1",
            "https://api.example.com/mcp#fragment",
            "https://user@api.example.com/mcp",
        ] {
            assert!(
                McpConfig::resolve("https://api.example.com", Some(resource)).is_none(),
                "{resource}"
            );
        }
    }
}

/// Unset allows every IP; a configured empty list allows none.
#[derive(Debug)]
pub struct RegistrationIpAllowlist(Option<HashSet<IpAddr>>);

impl RegistrationIpAllowlist {
    pub(crate) fn parse(value: Option<&str>) -> anyhow::Result<Self> {
        let Some(value) = value else {
            return Ok(Self(None));
        };
        let mut ips = HashSet::new();
        if !value.trim().is_empty() {
            for entry in value.split(',') {
                ips.insert(entry.trim().parse::<IpAddr>().with_context(|| {
                    format!("Invalid IP address in DEVICE_REGISTRATION_ALLOWED_IPS: {entry:?}")
                })?);
            }
        }
        Ok(Self(Some(ips)))
    }

    /// `None` when registration is unrestricted.
    pub fn ips(&self) -> Option<&HashSet<IpAddr>> {
        self.0.as_ref()
    }

    pub fn allows(&self, ip: Option<IpAddr>) -> bool {
        self.0
            .as_ref()
            .is_none_or(|ips| ip.is_some_and(|ip| ips.contains(&ip)))
    }
}

#[derive(Debug)]
pub struct Config {
    pub database_url: String,
    pub packages_bucket_name: String,
    pub assets_bucket_name: String,
    pub data_engine_bucket_name: String,
    pub aws_region: String,
    pub sentry_url: Option<String>,
    pub slack_hook_url: Option<String>,
    pub deployment_slack_hook_url: Option<String>,
    pub victoria_metrics_client: Option<VictoriaMetricsClient>,
    pub victoria_metrics_read_client: Option<VictoriaMetricsClient>,
    pub ip_api_key: Option<String>,
    pub registration_ip_allowlist: RegistrationIpAllowlist,
    pub auth0_issuer: String,
    pub auth0_audience: String,
    pub cloudfront: CloudFrontConfig,
    /// Labels to exclude from dashboard stats, format: "key=value,key2=value2"
    pub dashboard_excluded_labels: Vec<String>,
    /// Ed25519 private key (PKCS8 PEM) used to sign device JWTs.
    /// Generate with: `openssl genpkey -algorithm Ed25519 -out device_jwt.pem`
    pub device_jwt_private_key_pem: String,
    /// `iss` claim written into device JWTs and verified on incoming JWTs.
    pub device_jwt_issuer: String,
    /// Lifetime of issued device JWTs.
    pub device_jwt_ttl_seconds: u64,
    /// Maps an M2M token's Auth0 `sub` claim (e.g. `"<client_id>@clients"`) to
    /// the network-reference-ledger `holder` name it is trusted to act as.
    /// `holder` is never client-supplied: this map is the sole source of truth
    /// for who a caller is allowed to hold references as.
    pub known_holders: HashMap<String, String>,
    /// How often the network garbage collection sweep (`network::gc`) runs. A plain tunable,
    /// not an on/off switch - the sweep only ships once seeding is already
    /// confirmed.
    pub network_gc_interval_seconds: u64,
    pub mcp: Option<McpConfig>,
    pub max_concurrent_uploads: usize,
    /// Base URL of the CDN path that forwards device part uploads to S3, for
    /// example `https://cdn.teton.ai/device-uploads`. Without it, devices
    /// send parts through the API.
    pub device_upload_cdn_url: Option<String>,
    pub upload_token_key: crate::upload_token::UploadTokenKey,
    /// Upload buckets per device `data_region` label. Labels not listed here
    /// upload to the EU buckets above.
    pub upload_regions: HashMap<String, UploadRegion>,
}

/// Buckets of one data region, from the `UPLOAD_REGIONS` JSON.
#[derive(Debug, serde::Deserialize)]
pub struct UploadRegion {
    pub aws_region: String,
    pub assets_bucket: String,
    /// Without it, sensitive uploads from the region are refused.
    pub sensitive_bucket: Option<String>,
    /// CDN path segment before `assets` or `sensitive`.
    pub cdn_prefix: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BucketKind {
    Assets,
    Sensitive,
}

impl BucketKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Assets => "assets",
            Self::Sensitive => "sensitive",
        }
    }
}

pub struct RegionalBucket<'regions> {
    pub region: &'regions UploadRegion,
    pub kind: BucketKind,
}

/// The region holding a bucket, or `None` for an EU bucket.
pub fn regional_bucket<'regions>(
    regions: &'regions HashMap<String, UploadRegion>,
    bucket: &str,
) -> Option<RegionalBucket<'regions>> {
    regions.values().find_map(|region| {
        let kind = if region.assets_bucket == bucket {
            BucketKind::Assets
        } else if region.sensitive_bucket.as_deref() == Some(bucket) {
            BucketKind::Sensitive
        } else {
            return None;
        };
        Some(RegionalBucket { region, kind })
    })
}

/// An absent or empty value means no regions, so every upload goes to EU.
/// Each bucket and CDN prefix may appear once, counting the EU buckets.
fn parse_upload_regions(
    value: Option<&str>,
    eu_buckets: [&str; 3],
) -> anyhow::Result<HashMap<String, UploadRegion>> {
    let regions: HashMap<String, UploadRegion> = match value.map(str::trim) {
        None | Some("") => return Ok(HashMap::new()),
        Some(json) => serde_json::from_str(json).context("UPLOAD_REGIONS is not valid JSON.")?,
    };
    let mut buckets = HashSet::from(eu_buckets);
    let mut cdn_prefixes = HashSet::new();
    for (name, region) in &regions {
        anyhow::ensure!(
            !matches!(region.aws_region.parse(), Ok(s3::Region::Custom { .. })),
            "UPLOAD_REGIONS {name} has an unknown aws_region."
        );
        anyhow::ensure!(
            !region.cdn_prefix.is_empty()
                && region
                    .cdn_prefix
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)),
            "UPLOAD_REGIONS {name} needs a cdn_prefix of letters, digits, '-', '_' or '.'."
        );
        anyhow::ensure!(
            cdn_prefixes.insert(region.cdn_prefix.as_str()),
            "UPLOAD_REGIONS lists cdn_prefix {} twice.",
            region.cdn_prefix
        );
        let region_buckets = [
            Some(region.assets_bucket.as_str()),
            region.sensitive_bucket.as_deref(),
        ];
        for bucket in region_buckets.into_iter().flatten() {
            anyhow::ensure!(
                !bucket.is_empty(),
                "UPLOAD_REGIONS {name} has an empty bucket name."
            );
            anyhow::ensure!(
                buckets.insert(bucket),
                "UPLOAD_REGIONS lists bucket {bucket} twice."
            );
        }
    }
    Ok(regions)
}

/// Builds the M2M-sub -> holder map from one env var per known holder. Missing
/// (unset in dev/CI, where no App API integration is exercised) only warns,
/// matching how every other optional integration in this file behaves
/// (`VictoriaMetricsClient`, `ip_api_key`, ...); a misconfigured production
/// deploy is caught operationally (App API's ledger calls 403) rather than by
/// refusing to boot the whole API over one holder's credentials.
fn known_holders_from_env() -> HashMap<String, String> {
    let mut holders = HashMap::new();
    match env::var("APP_API_M2M_CLIENT_ID") {
        Ok(client_id) => {
            holders.insert(format!("{client_id}@clients"), "app_api".to_string());
        }
        Err(_) => warn!(
            "APP_API_M2M_CLIENT_ID is not set: App API's ledger calls (acquire/release/reconcile, \
             POST /networks with `reference`) will all 403"
        ),
    }
    holders
}

fn parse_max_concurrent_uploads(value: Option<&str>) -> anyhow::Result<usize> {
    let limit = value.and_then(|s| s.parse().ok()).unwrap_or(64);
    anyhow::ensure!(
        limit <= Semaphore::MAX_PERMITS,
        "MAX_CONCURRENT_UPLOADS must not exceed {}",
        Semaphore::MAX_PERMITS
    );
    Ok(limit)
}

#[cfg(test)]
mod upload_limit_tests {
    use super::{parse_device_upload_cdn_url, parse_max_concurrent_uploads, parse_upload_regions};
    use tokio::sync::Semaphore;

    #[test]
    fn upload_regions_boot_checks() {
        struct Case {
            name: &'static str,
            value: Option<String>,
            ok: bool,
        }
        let region = |aws: &str, assets: &str, sensitive: &str, prefix: &str| {
            format!(
                r#"{{"aws_region":"{aws}","assets_bucket":"{assets}","sensitive_bucket":{sensitive},"cdn_prefix":"{prefix}"}}"#
            )
        };
        let us = |entry: String| Some(format!(r#"{{"us":{entry}}}"#));
        let two =
            |first: String, second: String| Some(format!(r#"{{"us":{first},"ca":{second}}}"#));
        let cases = [
            Case {
                name: "absent",
                value: None,
                ok: true,
            },
            Case {
                name: "empty object",
                value: Some("{}".into()),
                ok: true,
            },
            Case {
                name: "us, sensitive null",
                value: us(region("us-east-2", "us-a", "null", "us-east-2")),
                ok: true,
            },
            Case {
                name: "us with sensitive",
                value: us(region("us-east-2", "us-a", r#""us-s""#, "us-east-2")),
                ok: true,
            },
            Case {
                name: "unknown aws_region",
                value: us(region("mars-1", "us-a", "null", "us-east-2")),
                ok: false,
            },
            Case {
                name: "empty cdn_prefix",
                value: us(region("us-east-2", "us-a", "null", "")),
                ok: false,
            },
            Case {
                name: "cdn_prefix with slash",
                value: us(region("us-east-2", "us-a", "null", "a/b")),
                ok: false,
            },
            Case {
                name: "empty assets_bucket",
                value: us(region("us-east-2", "", "null", "us-east-2")),
                ok: false,
            },
            Case {
                name: "empty sensitive_bucket",
                value: us(region("us-east-2", "us-a", r#""""#, "us-east-2")),
                ok: false,
            },
            Case {
                name: "reserved eu bucket",
                value: us(region("us-east-2", "eu-assets", "null", "us-east-2")),
                ok: false,
            },
            Case {
                name: "reserved packages bucket",
                value: us(region("us-east-2", "packages", "null", "us-east-2")),
                ok: false,
            },
            Case {
                name: "bucket in two regions",
                value: two(
                    region("us-east-2", "shared", "null", "us"),
                    region("ca-central-1", "shared", "null", "ca"),
                ),
                ok: false,
            },
            Case {
                name: "cdn_prefix in two regions",
                value: two(
                    region("us-east-2", "us-a", "null", "same"),
                    region("ca-central-1", "ca-a", "null", "same"),
                ),
                ok: false,
            },
        ];
        for case in cases {
            let parsed = parse_upload_regions(
                case.value.as_deref(),
                ["packages", "eu-assets", "eu-sensitive"],
            );
            assert_eq!(parsed.is_ok(), case.ok, "{}", case.name);
        }
    }

    #[test]
    fn device_upload_cdn_url_is_an_http_url_or_absent() {
        let cases = [
            (None, Some(None)),
            (Some(""), Some(None)),
            (
                Some("https://cdn.teton.ai/device-uploads/"),
                Some(Some("https://cdn.teton.ai/device-uploads".to_string())),
            ),
            (Some("cdn.teton.ai/device-uploads"), None),
            (Some("ftp://cdn.teton.ai/device-uploads"), None),
            (Some("https://cdn.teton.ai/device-uploads?x=1"), None),
            (Some("https://cdn.teton.ai/device-uploads#x"), None),
        ];
        for (value, expected) in cases {
            assert_eq!(
                parse_device_upload_cdn_url(value).ok(),
                expected,
                "{value:?}"
            );
        }
    }

    #[test]
    fn upload_limit_defaults_and_bounds() {
        let max = Semaphore::MAX_PERMITS;
        let maximum = max.to_string();
        let oversized = (Semaphore::MAX_PERMITS + 1).to_string();
        let cases = [
            ("missing", None, Some(64)),
            ("malformed", Some("invalid"), Some(64)),
            ("zero", Some("0"), Some(0)),
            ("normal", Some("32"), Some(32)),
            ("maximum", Some(maximum.as_str()), Some(max)),
            ("oversized", Some(oversized.as_str()), None),
        ];
        for (name, value, expected) in cases {
            assert_eq!(parse_max_concurrent_uploads(value).ok(), expected, "{name}");
        }
    }
}

/// An empty value means no CDN. Any other value must be an http(s) URL.
fn parse_device_upload_cdn_url(value: Option<&str>) -> anyhow::Result<Option<String>> {
    let Some(url) = value.map(|v| v.trim().trim_end_matches('/')) else {
        return Ok(None);
    };
    if url.is_empty() {
        return Ok(None);
    }
    let parsed = reqwest::Url::parse(url).context("DEVICE_UPLOAD_CDN_URL is not a URL.")?;
    anyhow::ensure!(
        matches!(parsed.scheme(), "http" | "https")
            && parsed.host_str().is_some()
            && parsed.query().is_none()
            && parsed.fragment().is_none(),
        "DEVICE_UPLOAD_CDN_URL must be an http(s) URL without a query or fragment."
    );
    Ok(Some(url.to_string()))
}

impl Config {
    pub fn new() -> anyhow::Result<Config> {
        _ = dotenvy::dotenv();

        let auth0_audience = env::var("AUTH0_AUDIENCE").context("AUTH0_AUDIENCE is required.")?;
        let mcp = match env::var("MCP_RESOURCE_URL") {
            Ok(resource_url) => McpConfig::resolve(&auth0_audience, Some(&resource_url)),
            Err(env::VarError::NotPresent) => McpConfig::resolve(&auth0_audience, None),
            Err(env::VarError::NotUnicode(_)) => {
                warn!("MCP server disabled: MCP_RESOURCE_URL is not valid UTF-8");
                None
            }
        };

        let packages_bucket_name =
            env::var("PACKAGES_BUCKET_NAME").context("PACKAGES_BUCKET_NAME is required.")?;
        let assets_bucket_name =
            env::var("ASSETS_BUCKET_NAME").context("ASSETS_BUCKET_NAME is required.")?;
        let data_engine_bucket_name =
            env::var("DATA_ENGINE_BUCKET_NAME").context("DATA_ENGINE_BUCKET_NAME is required.")?;
        let upload_regions = parse_upload_regions(
            match env::var("UPLOAD_REGIONS") {
                Ok(value) => Some(value),
                Err(env::VarError::NotPresent) => None,
                Err(err) => return Err(err).context("Invalid UPLOAD_REGIONS."),
            }
            .as_deref(),
            [
                &packages_bucket_name,
                &assets_bucket_name,
                &data_engine_bucket_name,
            ],
        )?;

        Ok(Config {
            database_url: env::var("DATABASE_URL").context("DATABASE_URL is required.")?,
            packages_bucket_name,
            assets_bucket_name,
            data_engine_bucket_name,
            aws_region: env::var("AWS_REGION").context("AWS_REGION is required.")?,
            sentry_url: env::var("SENTRY_URL").ok(),
            slack_hook_url: env::var("SLACK_HOOK_URL").ok(),
            deployment_slack_hook_url: env::var("DEPLOYMENT_SLACK_HOOK_URL").ok(),
            victoria_metrics_client: VictoriaMetricsClient::from_env()?,
            victoria_metrics_read_client: VictoriaMetricsClient::from_env_read()?,
            ip_api_key: env::var("IP_API_KEY").ok(),
            registration_ip_allowlist: RegistrationIpAllowlist::parse(
                match env::var("DEVICE_REGISTRATION_ALLOWED_IPS") {
                    Ok(value) => Some(value),
                    Err(env::VarError::NotPresent) => None,
                    Err(err) => return Err(err).context("Invalid DEVICE_REGISTRATION_ALLOWED_IPS"),
                }
                .as_deref(),
            )?,
            auth0_issuer: env::var("AUTH0_ISSUER").context("AUTH0_ISSUER is required.")?,
            auth0_audience,
            cloudfront: CloudFrontConfig::new()?,
            dashboard_excluded_labels: env::var("DASHBOARD_EXCLUDED_LABELS")
                .ok()
                .map(|s| s.split(',').map(|l| l.trim().to_string()).collect())
                .unwrap_or_default(),
            device_jwt_private_key_pem: env::var("DEVICE_JWT_PRIVATE_KEY_PEM")
                .context("DEVICE_JWT_PRIVATE_KEY_PEM is required.")?,
            device_jwt_issuer: env::var("DEVICE_JWT_ISSUER")
                .unwrap_or_else(|_| "smith-api".to_string()),
            device_jwt_ttl_seconds: env::var("DEVICE_JWT_TTL_SECONDS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(3600),
            known_holders: known_holders_from_env(),
            network_gc_interval_seconds: env::var("NETWORK_GC_INTERVAL_SECONDS")
                .ok()
                .and_then(|s| s.parse().ok())
                // Zero treated as unset, not honored: tokio::time::interval
                // panics on a zero duration.
                .filter(|&secs: &u64| secs > 0)
                // App API's reconcile job (the only current holder) pushes at
                // most every 2 days, so sweeping more often than that just
                // finds nothing new.
                .unwrap_or(2 * 24 * 60 * 60),
            mcp,
            upload_token_key: crate::upload_token::UploadTokenKey::new(
                &env::var("UPLOAD_TOKEN_SECRET").context("UPLOAD_TOKEN_SECRET is required.")?,
            )?,
            max_concurrent_uploads: parse_max_concurrent_uploads(
                env::var("MAX_CONCURRENT_UPLOADS").ok().as_deref(),
            )?,
            device_upload_cdn_url: parse_device_upload_cdn_url(
                env::var("DEVICE_UPLOAD_CDN_URL").ok().as_deref(),
            )?,
            upload_regions,
        })
    }
}
