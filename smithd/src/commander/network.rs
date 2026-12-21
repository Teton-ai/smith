use crate::utils::files::{load_last_applied_networks, save_last_applied_networks};
use crate::utils::schema::{
    ConditionReason, ConditionState, IntentNetwork, InterfaceType, LanProbe, LanProbeAssignment,
    LanProbeOutcome, NMProfile, Network, NetworkCondition, NetworkDetails, NetworkInfo,
    SafeCommandResponse, SafeCommandRx, SpeedSample, WifiNetwork,
};
use anyhow::{Context, Result};
use chrono::Utc;
use reqwest::Client;
use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};
use tokio::{
    net::{TcpListener, TcpStream},
    process::Command,
    time::{sleep, timeout},
};

pub(super) async fn execute(id: i32, network: Network) -> SafeCommandResponse {
    let network_name = network.name;
    let network_ssid = network.ssid.unwrap_or(network_name.clone());

    // Initially attempt to connect to the network by network name. In case connecting
    // to the WiFi fails, add a new connection and make another attempt after.
    //
    // Before adding a connection, delete any existing connections with the same name.
    // This is done in order to cater use cases such as password changes.

    // Try to connect to existing connection
    let mut cmd = Command::new("nmcli");
    cmd.arg("c").arg("up").arg(&network_name);

    if let Ok(output) = execute_nmcli_command(cmd).await
        && output.status.success()
    {
        let (status_code, response) = process_output(output);
        return SafeCommandResponse {
            id,
            command: response,
            status: status_code,
        };
    }
    // Connection failed, delete old connection and create new one
    // Delete existing connection (ignore errors if it doesn't exist)
    let mut delete_cmd = Command::new("nmcli");
    delete_cmd
        .arg("connection")
        .arg("delete")
        .arg(&network_name);
    let _ = execute_nmcli_command(delete_cmd).await;

    // Add new connection
    let mut add_cmd = Command::new("nmcli");
    add_cmd.args([
        "connection",
        "add",
        "type",
        "wifi",
        "con-name",
        &network_name,
        "ssid",
        &network_ssid,
        "autoconnect",
        "yes",
        "connection.autoconnect-priority",
        "500",
        "save",
        "yes",
    ]);

    if let Some(password) = network.password {
        add_cmd.args(["wifi-sec.key-mgmt", "wpa-psk", "wifi-sec.psk", &password]);
    }

    match execute_nmcli_command(add_cmd).await {
        Ok(output) if output.status.success() => {
            // Connection added successfully, now connect
            let mut connect_cmd = Command::new("nmcli");
            connect_cmd.args(["c", "up"]).arg(&network_name);

            match execute_nmcli_command(connect_cmd).await {
                Ok(output) => {
                    let (status_code, response) = process_output(output);
                    SafeCommandResponse {
                        id,
                        command: response,
                        status: status_code,
                    }
                }
                Err(e) => SafeCommandResponse {
                    id,
                    command: SafeCommandRx::WifiConnect {
                        stdout: "".to_string(),
                        stderr: format!("Error connecting after adding connection: {}", e),
                    },
                    status: -1,
                },
            }
        }
        Ok(output) => {
            let (status_code, response) = process_output(output);
            SafeCommandResponse {
                id,
                command: response,
                status: status_code,
            }
        }
        Err(e) => SafeCommandResponse {
            id,
            command: SafeCommandRx::WifiConnect {
                stdout: "".to_string(),
                stderr: format!("Error adding connection: {}", e),
            },
            status: -1,
        },
    }
}

pub(crate) async fn execute_nmcli_command(mut cmd: Command) -> Result<std::process::Output> {
    let future = cmd.kill_on_drop(true).output();

    match timeout(Duration::from_secs(60), future).await {
        Ok(output) => output.context("Failed to run nmcli command"),
        Err(_) => Err(anyhow::anyhow!("Timeout running nmcli command (60s)")),
    }
}

// ACTIVE field in terse mode always returns "no" on NetworkManager 1.22.x
// (Ubuntu 20.04 / L4T 35.3.1). Use DEVICE instead: a non-empty, non-"--"
// device name means the profile is currently active.
fn parse_nm_connection_list_line(line: &str) -> Option<(String, bool, String)> {
    let parts = split_terse_line(line, 4);
    if parts.len() == 4 && parts[1] == "802-11-wireless" {
        let is_active = !parts[2].is_empty() && parts[2] != "--";
        Some((parts[0].clone(), is_active, parts[3].clone()))
    } else {
        None
    }
}

// Empirically ~2-4% of secret-detail reads for wpa-psk/sae profiles come back
// missing the psk even though it's genuinely stored (psk-flags=0), in short
// bursts that self-clear within ~1s. A bounded retry catches most of these
// before they reach the API and fork a duplicate `network` row (see ADR 0002
// amendment, 2026-08-14).
const DETAIL_RETRY_ATTEMPTS: u32 = 3;
const DETAIL_RETRY_DELAY: Duration = Duration::from_millis(500);

/// True only for the specific, empirically-diagnosed failure this retry exists
/// for: a wpa-psk/sae profile (which always structurally has a psk) whose
/// detail query came back without one. Never true for wpa-eap (out of scope,
/// unverified) or open/unknown key-mgmt (nothing to retrieve).
fn missing_required_psk(profile: &NMProfile) -> bool {
    matches!(profile.key_mgmt.as_deref(), Some("wpa-psk") | Some("sae"))
        && profile.password.is_none()
}

async fn get_nm_wifi_profiles() -> Result<Vec<NMProfile>> {
    let mut list_cmd = Command::new("nmcli");
    // Include UUID so each profile is queried by UUID in step 2, avoiding ambiguous
    // output when multiple connections share the same connection.id (name).
    list_cmd.args(["-t", "-f", "NAME,TYPE,DEVICE,UUID", "connection", "show"]);

    let entries = match execute_nmcli_command(list_cmd).await {
        Ok(output) if output.status.success() => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            stdout
                .lines()
                .filter_map(parse_nm_connection_list_line)
                .collect::<Vec<_>>()
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(anyhow::anyhow!("nmcli connection show failed: {stderr}"));
        }
        Err(e) => return Err(e.context("running nmcli connection show")),
    };

    let mut profiles = Vec::new();
    for (name, is_active, uuid) in entries {
        let mut detail = NMProfile::default();
        for attempt in 1..=DETAIL_RETRY_ATTEMPTS {
            let mut detail_cmd = Command::new("nmcli");
            detail_cmd.args(["--show-secrets", "-t", "connection", "show", "uuid", &uuid]);

            detail = match execute_nmcli_command(detail_cmd).await {
                Ok(output) if output.status.success() => {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    parse_nm_profile_detail(&stdout)
                }
                Ok(output) => {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    tracing::warn!("nmcli connection show uuid {uuid} failed: {stderr}");
                    break; // command-error shape: not retried, see requirements.md FR3
                }
                Err(e) => {
                    tracing::warn!("Failed to run nmcli connection show uuid {uuid}: {e}");
                    break; // command-error shape: not retried, see requirements.md FR3
                }
            };

            if !missing_required_psk(&detail) {
                if attempt > 1 {
                    tracing::debug!("psk read for uuid {uuid} recovered on attempt {attempt}");
                }
                break;
            }
            if attempt < DETAIL_RETRY_ATTEMPTS {
                sleep(DETAIL_RETRY_DELAY).await;
            } else {
                tracing::warn!(
                    "psk still missing for uuid {uuid} ({name}) after {DETAIL_RETRY_ATTEMPTS} attempts"
                );
            }
        }

        profiles.push(NMProfile {
            name,
            is_active,
            ..detail
        });
    }

    Ok(profiles)
}

pub(crate) async fn execute_report_nm_profiles(id: i32) -> SafeCommandResponse {
    match get_nm_wifi_profiles().await {
        Ok(profiles) => {
            let partial = profiles.iter().any(|p| p.ssid.is_none());
            SafeCommandResponse {
                id,
                command: SafeCommandRx::ReportNMProfiles { profiles },
                status: if partial { 1 } else { 0 },
            }
        }
        Err(e) => {
            tracing::error!("get_nm_wifi_profiles failed: {e:#}");
            SafeCommandResponse {
                id,
                command: SafeCommandRx::ReportNMProfiles { profiles: vec![] },
                status: -1,
            }
        }
    }
}

const WIFI_SCAN_FIELDS: usize = 6;

// Directed probes are sequential nmcli calls (60s timeout each); cap keeps a scan
// bounded (~5 min worst case) instead of growing with however many hidden
// profiles a device has accumulated.
const MAX_HIDDEN_PROBES: usize = 5;

pub(crate) async fn execute_wifi_scan(id: i32) -> SafeCommandResponse {
    let mut cmd = Command::new("nmcli");
    cmd.args([
        "-t",
        "-f",
        "SSID,BSSID,SIGNAL,RATE,SECURITY,CHAN",
        "device",
        "wifi",
        "list",
        "--rescan",
        "yes",
    ]);

    match execute_nmcli_command(cmd).await {
        Ok(output) if output.status.success() => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let broadcast: Vec<WifiNetwork> =
                stdout.lines().filter_map(parse_wifi_scan_line).collect();
            let probes = probe_hidden_ssids().await;
            let networks = merge_scan_results(broadcast, probes);
            SafeCommandResponse {
                id,
                command: SafeCommandRx::WifiScan { networks },
                status: 0,
            }
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            tracing::error!("nmcli device wifi list failed: {stderr}");
            SafeCommandResponse {
                id,
                command: SafeCommandRx::WifiScan { networks: vec![] },
                status: -1,
            }
        }
        Err(e) => {
            tracing::error!("Failed to run nmcli device wifi list: {e}");
            SafeCommandResponse {
                id,
                command: SafeCommandRx::WifiScan { networks: vec![] },
                status: -1,
            }
        }
    }
}

/// Hidden networks don't answer a broadcast scan; NM only learns their SSID via
/// a directed probe (`wifi list ssid <SSID>`). We already know the SSIDs of any
/// hidden network configured on this device (from its own NM profiles), so probe
/// those directly instead of leaving them anonymous in the scan.
async fn probe_hidden_ssids() -> Vec<Vec<WifiNetwork>> {
    let profiles = match get_nm_wifi_profiles().await {
        Ok(profiles) => profiles,
        Err(e) => {
            tracing::warn!("Failed to enumerate NM profiles for hidden-SSID probing: {e:#}");
            return Vec::new();
        }
    };

    let mut candidates: Vec<(String, Option<i32>)> = Vec::new();
    let mut seen = HashSet::new();
    for profile in profiles {
        if profile.hidden != Some(true) {
            continue;
        }
        let Some(ssid) = profile.ssid else {
            continue;
        };
        if seen.insert(ssid.clone()) {
            candidates.push((ssid, profile.autoconnect_priority));
        }
    }
    // Highest priority first; profiles without a priority probed last.
    candidates.sort_by(|a, b| b.1.cmp(&a.1));

    if candidates.len() > MAX_HIDDEN_PROBES {
        let skipped: Vec<&str> = candidates[MAX_HIDDEN_PROBES..]
            .iter()
            .map(|(ssid, _)| ssid.as_str())
            .collect();
        tracing::warn!(
            "Skipping {} hidden SSID probe(s) beyond the cap of {MAX_HIDDEN_PROBES}: {skipped:?}",
            skipped.len()
        );
    }

    let mut probes = Vec::new();
    for (ssid, _) in candidates.into_iter().take(MAX_HIDDEN_PROBES) {
        probes.push(probe_ssid(&ssid).await);
    }
    probes
}

// `device wifi rescan ssid <SSID>` only *requests* the directed probe over
// D-Bus and returns immediately (unlike `device wifi list --rescan yes`,
// which blocks until the scan completes); `wifi list` also has no `ssid`
// filter in this nmcli version, so a probe reads back the whole environment.
// The fixed sleep stands in for the blocking wait the combined old syntax
// used to give us for free.
const PROBE_SCAN_SETTLE: Duration = Duration::from_secs(3);

async fn probe_ssid(ssid: &str) -> Vec<WifiNetwork> {
    let mut rescan_cmd = Command::new("nmcli");
    rescan_cmd.args(["device", "wifi", "rescan", "ssid", ssid]);

    match execute_nmcli_command(rescan_cmd).await {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            tracing::warn!("nmcli device wifi rescan ssid {ssid} failed: {stderr}");
            return Vec::new();
        }
        Err(e) => {
            tracing::warn!("Failed to request directed rescan for hidden SSID {ssid}: {e}");
            return Vec::new();
        }
    }

    sleep(PROBE_SCAN_SETTLE).await;

    let mut list_cmd = Command::new("nmcli");
    list_cmd.args([
        "-t",
        "-f",
        "SSID,BSSID,SIGNAL,RATE,SECURITY,CHAN",
        "device",
        "wifi",
        "list",
    ]);

    match execute_nmcli_command(list_cmd).await {
        Ok(output) if output.status.success() => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            stdout.lines().filter_map(parse_wifi_scan_line).collect()
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            tracing::warn!("nmcli device wifi list after rescan ssid {ssid} failed: {stderr}");
            Vec::new()
        }
        Err(e) => {
            tracing::warn!("Failed to read wifi list after probing hidden SSID {ssid}: {e}");
            Vec::new()
        }
    }
}

/// Merges a broadcast scan with directed-probe results for hidden SSIDs, indexed
/// by BSSID. A broadcast row with an unresolved (empty) SSID is replaced by the
/// first probe that resolves that BSSID; a BSSID a probe resolves that the
/// broadcast scan never saw is appended. Once a BSSID's SSID is resolved
/// (whether by the broadcast scan or an earlier probe), later probes never
/// overwrite it.
fn merge_scan_results(
    broadcast: Vec<WifiNetwork>,
    probes: Vec<Vec<WifiNetwork>>,
) -> Vec<WifiNetwork> {
    let mut order = Vec::new();
    let mut by_bssid: HashMap<String, WifiNetwork> = HashMap::new();

    for network in broadcast {
        order.push(network.bssid.clone());
        by_bssid.insert(network.bssid.clone(), network);
    }

    for probe in probes {
        for network in probe {
            match by_bssid.get(&network.bssid) {
                Some(existing) if existing.ssid.is_some() => {
                    // Already resolved (broadcast or an earlier probe): first wins.
                }
                Some(_) => {
                    by_bssid.insert(network.bssid.clone(), network);
                }
                None => {
                    order.push(network.bssid.clone());
                    by_bssid.insert(network.bssid.clone(), network);
                }
            }
        }
    }

    order
        .into_iter()
        .filter_map(|bssid| by_bssid.remove(&bssid))
        .collect()
}

fn parse_wifi_scan_line(line: &str) -> Option<WifiNetwork> {
    if line.is_empty() {
        return None;
    }
    let fields = split_terse_line(line, WIFI_SCAN_FIELDS);
    if fields.len() < WIFI_SCAN_FIELDS {
        tracing::warn!("Skipping malformed wifi scan line: {line}");
        return None;
    }

    let ssid_raw = unescape_terse(&fields[0]);
    let ssid = if ssid_raw.is_empty() {
        None
    } else {
        Some(ssid_raw)
    };
    let bssid = unescape_terse(&fields[1]);
    if ssid.is_none() && bssid.is_empty() {
        return None;
    }

    let signal = match parse_optional_i32(&fields[2]) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("Skipping wifi scan line, bad signal {:?}: {e}", fields[2]);
            return None;
        }
    };
    // Rate comes as "130 Mbit/s"; keep only the numeric part. 802.11b rates
    // are fractional ("5.5 Mbit/s"), so parse as float and round to whole Mbps.
    let rate_token = fields[3].split(' ').next().unwrap_or("");
    let rate = match parse_optional_rate(rate_token) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("Skipping wifi scan line, bad rate {:?}: {e}", fields[3]);
            return None;
        }
    };
    let security = if fields[4].is_empty() || fields[4] == "--" {
        None
    } else {
        Some(unescape_terse(&fields[4]))
    };
    let channel = match parse_optional_i32(&fields[5]) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("Skipping wifi scan line, bad channel {:?}: {e}", fields[5]);
            return None;
        }
    };

    Some(WifiNetwork {
        ssid,
        bssid,
        signal,
        rate,
        security,
        channel,
    })
}

fn parse_optional_i32(s: &str) -> Result<Option<i32>, std::num::ParseIntError> {
    if s.is_empty() {
        Ok(None)
    } else {
        s.parse::<i32>().map(Some)
    }
}

fn parse_optional_rate(s: &str) -> Result<Option<i32>, std::num::ParseFloatError> {
    if s.is_empty() {
        Ok(None)
    } else {
        Ok(Some(s.parse::<f64>()?.round() as i32))
    }
}

fn parse_nm_profile_detail(stdout: &str) -> NMProfile {
    let mut ssid = None;
    let mut password = None;
    let mut raw_key_mgmt: Option<String> = None;
    let mut raw_hidden: Option<String> = None;
    let mut pmf = None;
    let mut eap = None;
    let mut phase2_auth = None;
    let mut anonymous_identity = None;
    let mut eap_identity = None;
    let mut raw_autoconnect_priority: Option<String> = None;

    for line in stdout.lines() {
        if let Some(val) = line.strip_prefix("802-11-wireless.ssid:") {
            if !val.is_empty() {
                ssid = Some(unescape_terse(val));
            }
        } else if let Some(val) = line.strip_prefix("802-11-wireless-security.psk:")
            && !val.is_empty()
            && val != "--"
        {
            password = Some(unescape_terse(val));
        } else if let Some(val) = line.strip_prefix("802-11-wireless-security.key-mgmt:")
            && !val.is_empty()
            && val != "--"
        {
            raw_key_mgmt = Some(unescape_terse(val));
        } else if let Some(val) = line.strip_prefix("802-11-wireless.hidden:")
            && !val.is_empty()
            && val != "--"
        {
            raw_hidden = Some(unescape_terse(val));
        } else if let Some(val) = line.strip_prefix("802-11-wireless-security.pmf:")
            && !val.is_empty()
            && val != "--"
        {
            pmf = Some(unescape_terse(val));
        } else if let Some(val) = line.strip_prefix("802-1x.eap:")
            && !val.is_empty()
            && val != "--"
        {
            eap = Some(unescape_terse(val));
        } else if let Some(val) = line.strip_prefix("802-1x.phase2-auth:")
            && !val.is_empty()
            && val != "--"
        {
            phase2_auth = Some(unescape_terse(val));
        } else if let Some(val) = line.strip_prefix("802-1x.anonymous-identity:")
            && !val.is_empty()
            && val != "--"
        {
            anonymous_identity = Some(unescape_terse(val));
        } else if let Some(val) = line.strip_prefix("802-1x.identity:")
            && !val.is_empty()
            && val != "--"
        {
            eap_identity = Some(unescape_terse(val));
        } else if let Some(val) = line.strip_prefix("connection.autoconnect-priority:")
            && !val.is_empty()
            && val != "--"
        {
            raw_autoconnect_priority = Some(unescape_terse(val));
        }
    }

    // Sentinel: None means old smithd did not extract key_mgmt; Some("open") means confirmed
    // no security block (open network). Always Some for new smithd.
    let key_mgmt = Some(raw_key_mgmt.unwrap_or_else(|| "open".to_string()));

    let hidden = raw_hidden.as_deref().and_then(|v| match v {
        "yes" | "true" => Some(true),
        "no" | "false" => Some(false),
        _ => None,
    });

    let autoconnect_priority = raw_autoconnect_priority.as_deref().and_then(|v| {
        v.parse::<i32>()
            .inspect_err(|e| {
                tracing::warn!("Unparseable connection.autoconnect-priority {v:?}: {e}")
            })
            .ok()
    });

    NMProfile {
        ssid,
        password,
        key_mgmt,
        hidden,
        pmf,
        eap,
        phase2_auth,
        anonymous_identity,
        eap_identity,
        autoconnect_priority,
        ..Default::default()
    }
}

fn unescape_terse(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.peek() {
                Some(&':') => {
                    chars.next();
                    out.push(':');
                }
                Some(&'\\') => {
                    chars.next();
                    out.push('\\');
                }
                _ => out.push(ch),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn split_terse_line(line: &str, max_fields: usize) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut chars = line.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek() == Some(&':') {
            chars.next();
            current.push(':');
        } else if ch == ':' {
            fields.push(current.clone());
            current.clear();
            if fields.len() == max_fields - 1 {
                while let Some(ch) = chars.next() {
                    if ch == '\\' && chars.peek() == Some(&':') {
                        chars.next();
                        current.push(':');
                    } else {
                        current.push(ch);
                    }
                }
                break;
            }
        } else {
            current.push(ch);
        }
    }
    fields.push(current);
    fields
}

fn process_output(output: std::process::Output) -> (i32, SafeCommandRx) {
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let status_code = output.status.code().unwrap_or(-1);

    (status_code, SafeCommandRx::WifiConnect { stdout, stderr })
}

pub(super) async fn test_network(id: i32, server: &str) -> SafeCommandResponse {
    let result = perform_network_test(server).await;
    SafeCommandResponse {
        id,
        command: SafeCommandRx::TestNetwork {
            bytes_downloaded: result.bytes_downloaded,
            duration_ms: result.duration_ms,
            bytes_uploaded: result.bytes_uploaded,
            upload_duration_ms: result.upload_duration_ms,
            timed_out: result.timed_out,
        },
        status: if result.timed_out || result.error {
            -1
        } else {
            0
        },
    }
}

const NETWORK_TEST_TIMEOUT: Duration = Duration::from_secs(30);

struct NetworkTestResult {
    bytes_downloaded: usize,
    duration_ms: u64,
    bytes_uploaded: Option<usize>,
    upload_duration_ms: Option<u64>,
    timed_out: bool,
    error: bool,
}

async fn perform_network_test(server: &str) -> NetworkTestResult {
    match perform_network_test_inner(server).await {
        Ok(result) => result,
        Err(e) => {
            tracing::error!("Network test failed: {}", e);
            NetworkTestResult {
                bytes_downloaded: 0,
                duration_ms: 0,
                bytes_uploaded: None,
                upload_duration_ms: None,
                timed_out: false,
                error: true,
            }
        }
    }
}

async fn perform_network_test_inner(server_api_url: &str) -> Result<NetworkTestResult> {
    let download_url = format!("{}/network/test-file", server_api_url);
    let upload_url = format!("{}/network/test-upload", server_api_url);

    // No global timeout on client - we handle timeouts per-phase
    let client = Client::builder()
        .build()
        .context("Failed to create HTTP client")?;

    // Download test with timeout
    let download_start = Instant::now();
    let mut downloaded: usize = 0;
    let mut download_timed_out = false;

    let response = match timeout(NETWORK_TEST_TIMEOUT, client.get(&download_url).send()).await {
        Ok(Ok(resp)) => resp,
        Ok(Err(e)) => return Err(e.into()),
        Err(_) => {
            return Ok(NetworkTestResult {
                bytes_downloaded: 0,
                duration_ms: NETWORK_TEST_TIMEOUT.as_millis() as u64,
                bytes_uploaded: None,
                upload_duration_ms: None,
                timed_out: true,
                error: false,
            });
        }
    };

    if !response.status().is_success() {
        return Err(anyhow::anyhow!(
            "Server returned status: {}",
            response.status()
        ));
    }

    let mut stream = response.bytes_stream();
    use futures_util::StreamExt;

    loop {
        let remaining = NETWORK_TEST_TIMEOUT.saturating_sub(download_start.elapsed());
        if remaining.is_zero() {
            download_timed_out = true;
            break;
        }

        match timeout(remaining, stream.next()).await {
            Ok(Some(Ok(chunk))) => {
                downloaded += chunk.len();
            }
            Ok(Some(Err(e))) => return Err(e.into()),
            Ok(None) => break, // Stream finished
            Err(_) => {
                download_timed_out = true;
                break;
            }
        }
    }

    let download_duration_ms = download_start.elapsed().as_millis() as u64;

    // If download timed out, return partial results (skip upload)
    if download_timed_out {
        return Ok(NetworkTestResult {
            bytes_downloaded: downloaded,
            duration_ms: download_duration_ms,
            bytes_uploaded: None,
            upload_duration_ms: None,
            timed_out: true,
            error: false,
        });
    }

    // Upload test with timeout
    let upload_data = vec![0u8; downloaded];
    let upload_start = Instant::now();

    let upload_result = timeout(
        NETWORK_TEST_TIMEOUT,
        client.post(&upload_url).body(upload_data).send(),
    )
    .await;

    match upload_result {
        Ok(Ok(resp)) if resp.status().is_success() => {
            let upload_duration_ms = upload_start.elapsed().as_millis() as u64;
            Ok(NetworkTestResult {
                bytes_downloaded: downloaded,
                duration_ms: download_duration_ms,
                bytes_uploaded: Some(downloaded),
                upload_duration_ms: Some(upload_duration_ms),
                timed_out: false,
                error: false,
            })
        }
        Ok(Ok(resp)) => Err(anyhow::anyhow!(
            "Upload server returned status: {}",
            resp.status()
        )),
        Ok(Err(e)) => Err(e.into()),
        Err(_) => {
            // Upload timed out - return download results with upload timeout
            Ok(NetworkTestResult {
                bytes_downloaded: downloaded,
                duration_ms: download_duration_ms,
                bytes_uploaded: Some(0),
                upload_duration_ms: Some(NETWORK_TEST_TIMEOUT.as_millis() as u64),
                timed_out: true,
                error: false,
            })
        }
    }
}

// Extended network test implementation

pub(super) async fn extended_network_test(
    id: i32,
    duration_minutes: u32,
    server: &str,
) -> SafeCommandResponse {
    let result = perform_extended_network_test(duration_minutes, server).await;
    let status = if result.error.is_some() { -1 } else { 0 };
    SafeCommandResponse {
        id,
        command: SafeCommandRx::ExtendedNetworkTest {
            samples: result.samples,
            network_info: result.network_info,
            total_duration_ms: result.total_duration_ms,
            error: result.error,
        },
        status,
    }
}

struct ExtendedNetworkTestResult {
    samples: Vec<SpeedSample>,
    network_info: Option<NetworkInfo>,
    total_duration_ms: u64,
    error: Option<String>,
}

async fn perform_extended_network_test(
    duration_minutes: u32,
    server: &str,
) -> ExtendedNetworkTestResult {
    let start = Instant::now();
    let deadline = Duration::from_secs(duration_minutes as u64 * 60);
    let mut samples = Vec::new();

    // Loop existing speedtest until duration reached
    while start.elapsed() < deadline {
        let iter_start = Instant::now();
        let sample_start = Utc::now();
        let result = perform_network_test(server).await;

        let download_mbps = calculate_mbps(result.bytes_downloaded, result.duration_ms);
        let upload_mbps = result
            .bytes_uploaded
            .zip(result.upload_duration_ms)
            .map(|(bytes, ms)| calculate_mbps(bytes, ms));

        samples.push(SpeedSample {
            started_at: sample_start,
            download_bytes: result.bytes_downloaded,
            download_mbps,
            upload_bytes: result.bytes_uploaded,
            upload_mbps,
            duration_ms: result.duration_ms + result.upload_duration_ms.unwrap_or(0),
            timed_out: result.timed_out,
        });

        // Back off at least 1 second between iterations to avoid tight loops on fast failures
        let elapsed = iter_start.elapsed();
        if elapsed < Duration::from_secs(1) {
            sleep(Duration::from_secs(1) - elapsed).await;
        }
    }

    // Collect network info once at end
    let network_info = collect_network_info().await.ok();

    ExtendedNetworkTestResult {
        samples,
        network_info,
        total_duration_ms: start.elapsed().as_millis() as u64,
        error: None,
    }
}

fn calculate_mbps(bytes: usize, duration_ms: u64) -> f64 {
    if duration_ms == 0 {
        return 0.0;
    }
    let bits = bytes as f64 * 8.0;
    let seconds = duration_ms as f64 / 1000.0;
    bits / seconds / 1_000_000.0
}

// Network info collection

async fn collect_network_info() -> Result<NetworkInfo> {
    // Try WiFi first (most common on edge devices)
    if let Ok(wifi_info) = collect_wifi_info().await {
        return Ok(wifi_info);
    }

    // Try Ethernet
    if let Ok(eth_info) = collect_ethernet_info().await {
        return Ok(eth_info);
    }

    // Try LTE/modem
    if let Ok(lte_info) = collect_lte_info().await {
        return Ok(lte_info);
    }

    Err(anyhow::anyhow!("No network interface detected"))
}

async fn collect_wifi_info() -> Result<NetworkInfo> {
    // Get wireless interface name using iw dev
    let output = Command::new("iw")
        .arg("dev")
        .kill_on_drop(true)
        .output()
        .await
        .context("Failed to run iw dev")?;

    if !output.status.success() {
        return Err(anyhow::anyhow!("iw dev failed"));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let interface_name = parse_iw_interface(&stdout)?;

    // Get detailed link info
    let link_output = Command::new("iw")
        .args(["dev", &interface_name, "link"])
        .kill_on_drop(true)
        .output()
        .await
        .context("Failed to run iw link")?;

    if !link_output.status.success() {
        return Err(anyhow::anyhow!("iw link failed"));
    }

    let link_stdout = String::from_utf8_lossy(&link_output.stdout);

    // Check if connected
    if link_stdout.contains("Not connected") {
        return Err(anyhow::anyhow!("WiFi not connected"));
    }

    let info = parse_iw_link(&link_stdout);

    Ok(NetworkInfo {
        interface_type: InterfaceType::Wifi,
        interface_name,
        details: NetworkDetails::Wifi {
            ssid: info.ssid,
            signal_dbm: info.signal_dbm,
            frequency_mhz: info.frequency_mhz,
            vht_mcs: info.vht_mcs,
            vht_nss: info.vht_nss,
            channel_width_mhz: info.channel_width_mhz,
        },
    })
}

fn parse_iw_interface(output: &str) -> Result<String> {
    // Parse output like:
    // phy#0
    //     Interface wlan0
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Interface ") {
            return Ok(trimmed.strip_prefix("Interface ").unwrap_or("").to_string());
        }
    }
    Err(anyhow::anyhow!("No wireless interface found"))
}

/// The BSSID from `iw dev <iface> link` when associated, `None` on
/// "Not connected.".
pub(crate) fn associated_bssid(iw_link_stdout: &str) -> Option<String> {
    iw_link_stdout.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("Connected to ")?;
        rest.split_whitespace().next().map(str::to_owned)
    })
}

struct IwLinkInfo {
    ssid: Option<String>,
    signal_dbm: Option<i32>,
    frequency_mhz: Option<u32>,
    vht_mcs: Option<u8>,
    vht_nss: Option<u8>,
    channel_width_mhz: Option<u8>,
}

fn parse_iw_link(output: &str) -> IwLinkInfo {
    let mut ssid = None;
    let mut signal_dbm = None;
    let mut frequency_mhz = None;
    let mut vht_mcs = None;
    let mut vht_nss = None;
    let mut channel_width_mhz = None;

    for line in output.lines() {
        let trimmed = line.trim();

        // SSID: VitaCare Living - Proctor
        if let Some(val) = trimmed.strip_prefix("SSID:") {
            ssid = Some(val.trim().to_string());
        }

        // signal: -67 dBm
        if let Some(sig_str) = trimmed.strip_prefix("signal:") {
            let sig_str = sig_str.trim().replace(" dBm", "");
            signal_dbm = sig_str.parse().ok();
        }

        // freq: 5240
        if let Some(freq_str) = trimmed.strip_prefix("freq:") {
            frequency_mhz = freq_str.trim().parse().ok();
        }

        // rx bitrate: 162.0 MBit/s VHT-MCS 4 40MHz VHT-NSS 2
        // tx bitrate: 40.5 MBit/s VHT-MCS 2 40MHz VHT-NSS 1
        if trimmed.contains("VHT-MCS") {
            // Parse VHT-MCS value
            if let Some(mcs_start) = trimmed.find("VHT-MCS ") {
                let after_mcs = &trimmed[mcs_start + 8..];
                if let Some(space_idx) = after_mcs.find(' ') {
                    vht_mcs = after_mcs[..space_idx].parse().ok();
                } else {
                    vht_mcs = after_mcs.parse().ok();
                }
            }

            // Parse VHT-NSS value
            if let Some(nss_start) = trimmed.find("VHT-NSS ") {
                let after_nss = &trimmed[nss_start + 8..];
                if let Some(space_idx) = after_nss.find(' ') {
                    vht_nss = after_nss[..space_idx].parse().ok();
                } else {
                    vht_nss = after_nss.parse().ok();
                }
            }

            // Parse channel width (e.g., "40MHz")
            if let Some(mhz_idx) = trimmed.find("MHz") {
                // Look backwards for the number
                let before_mhz = &trimmed[..mhz_idx];
                let parts: Vec<&str> = before_mhz.split_whitespace().collect();
                if let Some(last) = parts.last() {
                    channel_width_mhz = last.parse().ok();
                }
            }
        }
    }

    IwLinkInfo {
        ssid,
        signal_dbm,
        frequency_mhz,
        vht_mcs,
        vht_nss,
        channel_width_mhz,
    }
}

async fn collect_ethernet_info() -> Result<NetworkInfo> {
    // Find ethernet interface via /sys/class/net
    let mut interface_name = None;

    if let Ok(mut entries) = tokio::fs::read_dir("/sys/class/net").await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().to_string();
            // Look for eth* or en* interfaces (common naming conventions)
            if name.starts_with("eth") || name.starts_with("en") {
                // Check if it has carrier (is connected)
                let carrier_path = format!("/sys/class/net/{}/carrier", name);
                if let Ok(carrier) = tokio::fs::read_to_string(&carrier_path).await
                    && carrier.trim() == "1"
                {
                    interface_name = Some(name);
                    break;
                }
            }
        }
    }

    let interface_name =
        interface_name.ok_or_else(|| anyhow::anyhow!("No ethernet interface found"))?;

    // Try ethtool first for detailed info
    let (speed_mbps, duplex, link_detected) = if let Ok(output) = Command::new("ethtool")
        .arg(&interface_name)
        .kill_on_drop(true)
        .output()
        .await
    {
        if output.status.success() {
            parse_ethtool_output(&String::from_utf8_lossy(&output.stdout))
        } else {
            // Fallback to sysfs
            get_ethernet_info_from_sysfs(&interface_name).await
        }
    } else {
        // Fallback to sysfs
        get_ethernet_info_from_sysfs(&interface_name).await
    };

    Ok(NetworkInfo {
        interface_type: InterfaceType::Ethernet,
        interface_name,
        details: NetworkDetails::Ethernet {
            speed_mbps,
            duplex,
            link_detected,
        },
    })
}

fn parse_ethtool_output(output: &str) -> (Option<u32>, Option<String>, bool) {
    let mut speed_mbps = None;
    let mut duplex = None;
    let mut link_detected = false;

    for line in output.lines() {
        let trimmed = line.trim();

        // Speed: 1000Mb/s
        if let Some(speed_str) = trimmed.strip_prefix("Speed:") {
            let speed_str = speed_str.trim().replace("Mb/s", "");
            speed_mbps = speed_str.parse().ok();
        }

        // Duplex: Full
        if let Some(val) = trimmed.strip_prefix("Duplex:") {
            duplex = Some(val.trim().to_string());
        }

        // Link detected: yes
        if trimmed.starts_with("Link detected:") {
            link_detected = trimmed.contains("yes");
        }
    }

    (speed_mbps, duplex, link_detected)
}

async fn get_ethernet_info_from_sysfs(interface_name: &str) -> (Option<u32>, Option<String>, bool) {
    let speed_path = format!("/sys/class/net/{}/speed", interface_name);
    let carrier_path = format!("/sys/class/net/{}/carrier", interface_name);
    let duplex_path = format!("/sys/class/net/{}/duplex", interface_name);

    let speed_mbps = tokio::fs::read_to_string(&speed_path)
        .await
        .ok()
        .and_then(|s| s.trim().parse().ok());

    let duplex = tokio::fs::read_to_string(&duplex_path)
        .await
        .ok()
        .map(|s| s.trim().to_string());

    let link_detected = tokio::fs::read_to_string(&carrier_path)
        .await
        .ok()
        .map(|s| s.trim() == "1")
        .unwrap_or(false);

    (speed_mbps, duplex, link_detected)
}

async fn collect_lte_info() -> Result<NetworkInfo> {
    // List modems using mmcli
    let output = Command::new("mmcli")
        .arg("-L")
        .kill_on_drop(true)
        .output()
        .await
        .context("Failed to run mmcli -L")?;

    if !output.status.success() {
        return Err(anyhow::anyhow!("mmcli -L failed"));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);

    // Parse modem index from output like:
    // /org/freedesktop/ModemManager1/Modem/0 [Quectel] EC25
    let modem_index = parse_modem_index(&stdout)?;

    // Get detailed modem info
    let detail_output = Command::new("mmcli")
        .args(["-m", &modem_index.to_string()])
        .kill_on_drop(true)
        .output()
        .await
        .context("Failed to run mmcli -m")?;

    if !detail_output.status.success() {
        return Err(anyhow::anyhow!("mmcli -m failed"));
    }

    let detail_stdout = String::from_utf8_lossy(&detail_output.stdout);
    let (operator, signal_quality, access_technology) = parse_mmcli_output(&detail_stdout);

    Ok(NetworkInfo {
        interface_type: InterfaceType::Lte,
        interface_name: format!("modem{}", modem_index),
        details: NetworkDetails::Lte {
            operator,
            signal_quality,
            access_technology,
        },
    })
}

fn parse_modem_index(output: &str) -> Result<u32> {
    // Parse output like: /org/freedesktop/ModemManager1/Modem/0 [Quectel] EC25
    for line in output.lines() {
        if line.contains("/Modem/")
            && let Some(modem_part) = line.split("/Modem/").nth(1)
        {
            if let Some(space_idx) = modem_part.find(' ') {
                if let Ok(idx) = modem_part[..space_idx].parse() {
                    return Ok(idx);
                }
            } else if let Ok(idx) = modem_part.trim().parse() {
                return Ok(idx);
            }
        }
    }
    Err(anyhow::anyhow!("No modem found"))
}

fn parse_mmcli_output(output: &str) -> (Option<String>, Option<i32>, Option<String>) {
    let mut operator = None;
    let mut signal_quality = None;
    let mut access_technology = None;

    for line in output.lines() {
        let trimmed = line.trim();

        // operator name: Verizon
        if trimmed.contains("operator name:") {
            operator = trimmed.split(':').nth(1).map(|s| s.trim().to_string());
        }

        // signal quality: 75% (recent)
        if trimmed.contains("signal quality:")
            && let Some(quality_part) = trimmed.split(':').nth(1)
        {
            let cleaned = quality_part.trim().replace('%', "");
            let quality_str = cleaned.split_whitespace().next().unwrap_or("");
            signal_quality = quality_str.parse().ok();
        }

        // access tech: lte
        if trimmed.contains("access tech:") {
            access_technology = trimmed.split(':').nth(1).map(|s| s.trim().to_string());
        }
    }

    (operator, signal_quality, access_technology)
}

async fn nmcli_delete_profile(name: &str) -> Result<()> {
    let mut cmd = Command::new("nmcli");
    cmd.args(["connection", "delete", name]);
    let output = execute_nmcli_command(cmd).await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow::anyhow!("nmcli delete {name} failed: {stderr}"));
    }
    Ok(())
}

async fn nmcli_update_priority(name: &str, priority: i32) -> Result<()> {
    let mut cmd = Command::new("nmcli");
    cmd.args([
        "connection",
        "modify",
        name,
        "connection.autoconnect",
        "yes",
        "connection.autoconnect-priority",
        &priority.to_string(),
    ]);
    let output = execute_nmcli_command(cmd).await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow::anyhow!(
            "nmcli set-priority {name} failed: {stderr}"
        ));
    }
    Ok(())
}

async fn nmcli_modify_profile(
    name: &str,
    ssid: &str,
    psk: Option<&str>,
    priority: i32,
    hidden: bool,
) -> Result<()> {
    let mut cmd = Command::new("nmcli");
    cmd.args([
        "connection",
        "modify",
        name,
        "802-11-wireless.ssid",
        ssid,
        "802-11-wireless.hidden",
        if hidden { "yes" } else { "no" },
        "connection.autoconnect",
        "yes",
        "connection.autoconnect-priority",
        &priority.to_string(),
    ]);
    if let Some(psk) = psk {
        cmd.args(["wifi-sec.key-mgmt", "wpa-psk", "wifi-sec.psk", psk]);
    } else {
        cmd.args(["wifi-sec.key-mgmt", "none", "wifi-sec.psk", ""]);
    }
    let output = execute_nmcli_command(cmd).await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow::anyhow!("nmcli modify {name} failed: {stderr}"));
    }
    Ok(())
}

async fn nmcli_create_profile(
    profile_name: &str,
    ssid: &str,
    psk: Option<&str>,
    priority: i32,
    hidden: bool,
) -> Result<()> {
    let mut cmd = Command::new("nmcli");
    cmd.args([
        "connection",
        "add",
        "type",
        "wifi",
        "con-name",
        profile_name,
        "ssid",
        ssid,
        "802-11-wireless.hidden",
        if hidden { "yes" } else { "no" },
        "autoconnect",
        "yes",
        "connection.autoconnect-priority",
        &priority.to_string(),
        "save",
        "yes",
    ]);
    if let Some(psk) = psk {
        cmd.args(["wifi-sec.key-mgmt", "wpa-psk", "wifi-sec.psk", psk]);
    }
    let output = execute_nmcli_command(cmd).await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow::anyhow!("nmcli add {profile_name} failed: {stderr}"));
    }
    Ok(())
}

/// The profile's true security type, in the same vocabulary `map_key_mgmt`
/// uses server-side — distinct from the already-degraded `credentials.key_mgmt`
/// an intent entry carries.
fn profile_security_type(p: &NMProfile) -> Option<&'static str> {
    match p.key_mgmt.as_deref() {
        Some("open") | Some("none") => Some("open"),
        Some("wpa-psk") => Some("wpa-psk"),
        Some("sae") => Some("sae"),
        Some("owe") => Some("owe"),
        Some("wpa-eap") => Some("wpa-eap"),
        _ => None,
    }
}

/// Open networks ignore PSK. For secured ones, an unreadable existing PSK
/// (`None`) is a wildcard rather than a mismatch — get_nm_wifi_profiles
/// already retries the secret read, so `None` here is a rare residual, not
/// the routine case.
fn psk_matches(existing: Option<&str>, intent: Option<&str>, is_open: bool) -> bool {
    if is_open {
        return true;
    }
    match existing {
        None => true,
        Some(x) => Some(x) == intent,
    }
}

/// True when nothing about an active profile needs to change, so
/// execute_apply_networks can just bump priority instead of touching the
/// connection. `hidden` must be checked here too: it doesn't affect ssid/psk
/// equality, so a hidden-only change was previously invisible to this check.
fn active_profile_matches(
    profile: &NMProfile,
    ssid: &str,
    hidden: bool,
    psk: Option<&str>,
) -> bool {
    let ssid_matches = profile.ssid.as_deref() == Some(ssid);
    let hidden_matches = profile.hidden.unwrap_or(false) == hidden;
    match psk {
        None => ssid_matches && hidden_matches,
        Some(psk) => ssid_matches && hidden_matches && profile.password.as_deref() == Some(psk),
    }
}

/// Finds a pre-existing NM profile that's the same network under a different
/// name, so execute_apply_networks can adopt (rename) it instead of creating
/// a duplicate. Matches on the same identity fields the DB's
/// network_find_by_content uses (ssid, hidden, security_type, psk), so
/// smithd's notion of "same network" can't diverge from the catalog's.
#[allow(clippy::too_many_arguments)]
fn select_adoption_candidate<'a>(
    current_profiles: &'a HashMap<String, NMProfile>,
    intent_profile_names: &HashSet<String>,
    claimed: &HashSet<String>,
    profile_name: &str,
    ssid: &str,
    hidden: bool,
    security_type: &str,
    intent_psk: Option<&str>,
) -> Option<&'a NMProfile> {
    let is_open = security_type == "open";
    current_profiles
        .values()
        .filter(|p| {
            p.name != profile_name
                && !intent_profile_names.contains(&p.name)
                && !claimed.contains(&p.name)
                && p.ssid.as_deref() == Some(ssid)
                && p.hidden.unwrap_or(false) == hidden
                && profile_security_type(p) == Some(security_type)
                && psk_matches(p.password.as_deref(), intent_psk, is_open)
        })
        // Prefer the active candidate (lower disruption); otherwise fall back
        // to the lexically-first name for a deterministic pick, since HashMap
        // iteration order isn't.
        .max_by_key(|p| (p.is_active, std::cmp::Reverse(p.name.clone())))
}

fn classify_connect_error(stderr: &str) -> ConditionReason {
    let lower = stderr.to_lowercase();
    if lower.contains("secrets") || lower.contains("psk") || lower.contains("authentication") {
        ConditionReason::WrongPSK
    } else if lower.contains("no network with ssid") || lower.contains("not found") {
        ConditionReason::NotInRange
    } else {
        ConditionReason::NmcliError
    }
}

async fn connectivity_guard(
    profile_name: &str,
    ssid: &str,
    psk: &str,
    priority: i32,
    hidden: bool,
) -> Result<(), ConditionReason> {
    let tmp_name = format!("tmp-{profile_name}");

    // Create temporary profile with new credentials.
    let mut add_cmd = Command::new("nmcli");
    add_cmd.args([
        "connection",
        "add",
        "type",
        "wifi",
        "con-name",
        &tmp_name,
        "ssid",
        ssid,
        "802-11-wireless.hidden",
        if hidden { "yes" } else { "no" },
        "autoconnect",
        "no",
        "connection.autoconnect-priority",
        &priority.to_string(),
        "save",
        "yes",
        "wifi-sec.key-mgmt",
        "wpa-psk",
        "wifi-sec.psk",
        psk,
    ]);
    match execute_nmcli_command(add_cmd).await {
        Ok(out) if !out.status.success() => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            tracing::error!(
                "connectivity_guard: failed to create temp profile {tmp_name}: {stderr}"
            );
            return Err(ConditionReason::NmcliError);
        }
        Err(e) => {
            tracing::error!("connectivity_guard: failed to create temp profile {tmp_name}: {e:#}");
            return Err(ConditionReason::NmcliError);
        }
        Ok(_) => {}
    }

    // Try connecting with the new credentials.
    let mut up_cmd = Command::new("nmcli");
    up_cmd.args(["c", "up", &tmp_name]);
    let connect_stderr = match execute_nmcli_command(up_cmd).await {
        Ok(output) if output.status.success() => None,
        Ok(output) => Some(String::from_utf8_lossy(&output.stderr).to_string()),
        Err(e) => {
            tracing::error!("connectivity_guard: nmcli c up {tmp_name} error: {e:#}");
            Some(String::new())
        }
    };

    if connect_stderr.is_none() {
        // New credentials work. Delete old profile first, then rename temp to the
        // canonical profile_name and re-enable autoconnect.
        if let Err(e) = nmcli_delete_profile(profile_name).await {
            tracing::error!(
                "connectivity_guard: failed to delete old profile {profile_name}: {e:#}"
            );
        }
        let mut rename_cmd = Command::new("nmcli");
        rename_cmd.args([
            "connection",
            "modify",
            &tmp_name,
            "connection.id",
            profile_name,
            "connection.autoconnect",
            "yes",
        ]);
        let rename_ok = match execute_nmcli_command(rename_cmd).await {
            Ok(out) if !out.status.success() => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                tracing::error!(
                    "connectivity_guard: failed to rename {tmp_name} to {profile_name}: {stderr}"
                );
                false
            }
            Err(e) => {
                tracing::error!(
                    "connectivity_guard: failed to rename {tmp_name} to {profile_name}: {e:#}"
                );
                false
            }
            Ok(_) => true,
        };

        if !rename_ok {
            // Old profile is already deleted; re-enable autoconnect on the temp profile so
            // the device can reconnect after reboot, then surface the failure.
            if let Err(e) = nmcli_update_priority(&tmp_name, priority).await {
                tracing::error!(
                    "connectivity_guard: failed to re-enable autoconnect on {tmp_name}: {e:#}"
                );
            }
            return Err(ConditionReason::NmcliError);
        }

        Ok(())
    } else {
        // New credentials failed — restore original connection, remove temp profile.
        let mut up_old = Command::new("nmcli");
        up_old.args(["c", "up", profile_name]);
        if let Err(e) = execute_nmcli_command(up_old).await {
            tracing::warn!("connectivity_guard: failed to reconnect {profile_name}: {e:#}");
        }

        let reason = classify_connect_error(&connect_stderr.unwrap_or_default());

        if let Err(e) = nmcli_delete_profile(&tmp_name).await {
            tracing::error!("connectivity_guard: failed to delete temp profile {tmp_name}: {e:#}");
        }

        Err(reason)
    }
}

/// Renames a profile picked by select_adoption_candidate to the intent's
/// profile_name, merging it in place instead of creating a duplicate. Same
/// connection.id rename primitive connectivity_guard already uses on a live
/// active connection. `ssid` is log-only, already verified by the caller.
async fn adopt_matching_profile(
    old_name: &str,
    new_name: &str,
    ssid: &str,
) -> Result<(), ConditionReason> {
    let mut rename_cmd = Command::new("nmcli");
    rename_cmd.args(["connection", "modify", old_name, "connection.id", new_name]);
    match execute_nmcli_command(rename_cmd).await {
        Ok(out) if out.status.success() => {
            tracing::info!(
                "execute_apply_networks: adopted existing profile {old_name} as {new_name} (same ssid {ssid})"
            );
            Ok(())
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            tracing::error!(
                "execute_apply_networks: failed to rename {old_name} to {new_name}: {stderr}"
            );
            Err(ConditionReason::NmcliError)
        }
        Err(e) => {
            tracing::error!(
                "execute_apply_networks: failed to rename {old_name} to {new_name}: {e:#}"
            );
            Err(ConditionReason::NmcliError)
        }
    }
}

async fn try_connect_to_fallback(
    active_profile_name: &str,
    networks: &[IntentNetwork],
    current_profiles: &HashMap<String, NMProfile>,
) -> bool {
    // Intent profiles first, in priority order (as delivered by the API).
    for network in networks {
        if network.profile_name == active_profile_name {
            continue;
        }
        let mut cmd = Command::new("nmcli");
        cmd.args(["c", "up", &network.profile_name]);
        if matches!(execute_nmcli_command(cmd).await, Ok(o) if o.status.success()) {
            return true;
        }
    }

    // Then any remaining NM profiles not in the intent.
    let intent_names: HashSet<&str> = networks.iter().map(|n| n.profile_name.as_str()).collect();
    for name in current_profiles.keys() {
        if name == active_profile_name || intent_names.contains(name.as_str()) {
            continue;
        }
        let mut cmd = Command::new("nmcli");
        cmd.args(["c", "up", name]);
        if matches!(execute_nmcli_command(cmd).await, Ok(o) if o.status.success()) {
            return true;
        }
    }

    false
}

pub(crate) async fn execute_apply_networks(
    id: i32,
    version: i32,
    networks: Vec<IntentNetwork>,
) -> SafeCommandResponse {
    let all_profiles = match get_nm_wifi_profiles().await {
        Ok(profiles) => profiles,
        Err(e) => {
            tracing::error!("execute_apply_networks: failed to list NM profiles: {e:#}");
            return SafeCommandResponse {
                id,
                command: SafeCommandRx::ApplyNetworksResult {
                    applied_version: version,
                    conditions: vec![],
                },
                status: -1,
            };
        }
    };
    // Keyed by NM connection name (profile_name). Last entry wins for duplicate names,
    // which can occur with pre-existing user profiles; the apply loop handles this gracefully.
    let current_profiles: HashMap<String, NMProfile> = all_profiles
        .into_iter()
        .map(|p| (p.name.clone(), p))
        .collect();

    let last_applied = match load_last_applied_networks().await {
        Ok(list) => list.into_iter().collect::<HashSet<String>>(),
        Err(e) => {
            tracing::error!("execute_apply_networks: failed to load last-applied list: {e:#}");
            return SafeCommandResponse {
                id,
                command: SafeCommandRx::ApplyNetworksResult {
                    applied_version: version,
                    conditions: vec![],
                },
                status: -1,
            };
        }
    };

    let n = networks.len();
    let intent_profile_names: HashSet<String> =
        networks.iter().map(|nw| nw.profile_name.clone()).collect();
    let mut conditions: Vec<NetworkCondition> = Vec::new();
    let mut applied_profile_names: Vec<String> = Vec::new();
    // Pre-existing profiles adopted (renamed) into an intent name this pass, so a
    // later intent entry doesn't try to adopt the same one.
    let mut claimed: HashSet<String> = HashSet::new();

    for (index, network) in networks.iter().enumerate() {
        let priority = ((n - index) * 10) as i32;
        let ssid = &network.ssid;
        let profile_name = &network.profile_name;
        let is_open = network.credentials.key_mgmt == "none";
        let psk = network.credentials.psk.as_deref();

        if !is_open && network.credentials.key_mgmt != "wpa-psk" {
            tracing::error!(
                "execute_apply_networks: unsupported key_mgmt '{}' for {profile_name}",
                network.credentials.key_mgmt
            );
            conditions.push(NetworkCondition {
                profile_name: profile_name.clone(),
                state: ConditionState::Failed,
                reason: Some(ConditionReason::NmcliError),
                message: Some(format!(
                    "unsupported key_mgmt: {}",
                    network.credentials.key_mgmt
                )),
            });
            continue;
        }

        // Reject wpa-psk networks without a PSK before branching. The nmcli helpers treat
        // a None PSK as "open", which would silently create an insecure profile.
        if !is_open && psk.is_none() {
            tracing::error!("execute_apply_networks: wpa-psk network {profile_name} has no psk");
            conditions.push(NetworkCondition {
                profile_name: profile_name.clone(),
                state: ConditionState::Failed,
                reason: Some(ConditionReason::NmcliError),
                message: Some("wpa-psk network has no psk".to_string()),
            });
            continue;
        }

        // Exact-name match first; otherwise adopt a pre-existing profile for the
        // same network under a different name, so it doesn't get duplicated.
        let exact_match = current_profiles.get(profile_name.as_str());
        let adoption_candidate = if exact_match.is_none() {
            select_adoption_candidate(
                &current_profiles,
                &intent_profile_names,
                &claimed,
                profile_name,
                ssid,
                network.hidden,
                &network.security_type,
                psk,
            )
        } else {
            None
        };

        if let Some(candidate) = adoption_candidate {
            // ssid already verified by select_adoption_candidate
            if let Err(reason) = adopt_matching_profile(&candidate.name, profile_name, ssid).await {
                conditions.push(NetworkCondition {
                    profile_name: profile_name.clone(),
                    state: ConditionState::Failed,
                    reason: Some(reason),
                    message: None,
                });
                continue;
            }
            claimed.insert(candidate.name.clone());
        }

        let resolved: Option<&NMProfile> = exact_match.or(adoption_candidate);

        let result = match resolved {
            Some(profile) if profile.is_active => {
                if is_open {
                    if active_profile_matches(profile, ssid, network.hidden, None) {
                        nmcli_update_priority(profile_name, priority)
                            .await
                            .map_err(|e| {
                                tracing::error!(
                                    "execute_apply_networks: set priority {profile_name} failed: {e:#}"
                                );
                                ConditionReason::NmcliError
                            })
                    } else {
                        nmcli_modify_profile(profile_name, ssid, psk, priority, network.hidden)
                            .await
                            .map_err(|e| {
                                tracing::error!(
                                    "execute_apply_networks: modify {profile_name} failed: {e:#}"
                                );
                                ConditionReason::NmcliError
                            })
                    }
                } else {
                    // psk is guaranteed Some by the pre-match guard above.
                    let psk = psk.expect("wpa-psk with None psk reached active branch");
                    if active_profile_matches(profile, ssid, network.hidden, Some(psk)) {
                        // Nothing changed: only update priority to avoid an unnecessary reconnect.
                        // profile.password can still come back None on a rare post-retry read
                        // flake (missing_required_psk); this check just misses and falls to
                        // connectivity_guard with the same PSK, which succeeds harmlessly.
                        nmcli_update_priority(profile_name, priority)
                            .await
                            .map_err(|e| {
                                tracing::error!(
                                    "execute_apply_networks: set priority {profile_name} failed: {e:#}"
                                );
                                ConditionReason::NmcliError
                            })
                    } else {
                        // SSID or PSK changed on an active profile: use connectivity guard to
                        // validate new credentials before committing (avoids stranding the device).
                        connectivity_guard(profile_name, ssid, psk, priority, network.hidden).await
                    }
                }
            }
            Some(_) => {
                // Inactive profile: overwrite SSID, credentials, and priority in place.
                nmcli_modify_profile(profile_name, ssid, psk, priority, network.hidden)
                    .await
                    .map_err(|e| {
                        tracing::error!(
                            "execute_apply_networks: modify {profile_name} failed: {e:#}"
                        );
                        ConditionReason::NmcliError
                    })
            }
            None => nmcli_create_profile(profile_name, ssid, psk, priority, network.hidden)
                .await
                .map_err(|e| {
                    tracing::error!("execute_apply_networks: create {profile_name} failed: {e:#}");
                    ConditionReason::NmcliError
                }),
        };

        match result {
            Ok(()) => {
                conditions.push(NetworkCondition {
                    profile_name: profile_name.clone(),
                    state: ConditionState::Applied,
                    reason: None,
                    message: None,
                });
                applied_profile_names.push(profile_name.clone());
            }
            Err(reason) => {
                conditions.push(NetworkCondition {
                    profile_name: profile_name.clone(),
                    state: ConditionState::Failed,
                    reason: Some(reason),
                    message: None,
                });
            }
        }
    }

    // Delete all NM profiles Smith previously managed that are no longer in intent.
    // Active profiles are handled last: all inactive deletions run first so that
    // the fallback-connection attempt for an active profile has the best chance of
    // succeeding without repeating the attempt for every profile in the cleanup set.
    let mut successfully_deleted: HashSet<String> = HashSet::new();
    let mut active_to_delete: Vec<String> = Vec::new();
    let mut inactive_to_delete: Vec<String> = Vec::new();

    for profile_name in last_applied.difference(&intent_profile_names) {
        match current_profiles.get(profile_name.as_str()) {
            None => {
                // Already gone from NM; mark deleted without an nmcli call.
                successfully_deleted.insert(profile_name.clone());
            }
            Some(p) if p.is_active => active_to_delete.push(profile_name.clone()),
            Some(_) => inactive_to_delete.push(profile_name.clone()),
        }
    }

    for profile_name in &inactive_to_delete {
        if nmcli_delete_profile(profile_name)
            .await
            .inspect_err(|e| {
                tracing::error!(
                    "execute_apply_networks: failed to delete removed profile {profile_name}: {e:#}"
                );
            })
            .is_ok()
        {
            successfully_deleted.insert(profile_name.clone());
        }
    }

    // For active profiles, try to connect to a fallback before deleting so the
    // device is not left without connectivity. Intent profiles are tried first
    // (in priority order), then any remaining NM profiles.
    for profile_name in &active_to_delete {
        if try_connect_to_fallback(profile_name, &networks, &current_profiles).await {
            if nmcli_delete_profile(profile_name)
                .await
                .inspect_err(|e| {
                    tracing::error!(
                        "execute_apply_networks: failed to delete active profile {profile_name}: {e:#}"
                    );
                })
                .is_ok()
            {
                successfully_deleted.insert(profile_name.clone());
            }
        } else {
            tracing::warn!(
                "execute_apply_networks: skipping deletion of active profile {profile_name}: \
                 no fallback connection succeeded"
            );
            conditions.push(NetworkCondition {
                profile_name: profile_name.clone(),
                state: ConditionState::Failed,
                reason: Some(ConditionReason::ActiveProfileKept),
                message: None,
            });
        }
    }

    // Persist: union of previous and newly applied, minus what was cleanly deleted.
    // This prevents a failed run from erasing tracking of still-existing profiles.
    let mut new_last_applied = last_applied;
    for s in applied_profile_names {
        new_last_applied.insert(s);
    }
    for s in &successfully_deleted {
        new_last_applied.remove(s);
    }
    let new_last_applied: Vec<String> = new_last_applied.into_iter().collect();
    if let Err(e) = save_last_applied_networks(&new_last_applied).await {
        tracing::error!("execute_apply_networks: failed to persist last-applied list: {e:#}");
        return SafeCommandResponse {
            id,
            command: SafeCommandRx::ApplyNetworksResult {
                applied_version: version,
                conditions,
            },
            status: -1,
        };
    }

    SafeCommandResponse {
        id,
        command: SafeCommandRx::ApplyNetworksResult {
            applied_version: version,
            conditions,
        },
        status: 0,
    }
}

/// Fixed, so a firewall rule can allow it once LAN sharing serves files on it.
const LAN_PROBE_PORT: u16 = 40474;
const LAN_PROBE_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
// The api hands a run out for a minute, so devices on a LAN start up to a
// minute apart: probing waits for peers to start listening, retries while they
// haven't, and listening outlasts the last prober.
const LAN_PROBE_START: Duration = Duration::from_secs(30);
const LAN_PROBE_UNTIL: Duration = Duration::from_secs(120);
const LAN_PROBE_RETRY: Duration = Duration::from_secs(10);
const LAN_PROBE_LISTEN: Duration = Duration::from_secs(240);

/// Whether this device and its peers can open TCP connections to each other on
/// their LAN, which client isolation or a firewall can prevent.
pub(crate) async fn probe_lan(id: i32, assignment: LanProbeAssignment) -> SafeCommandResponse {
    let started = Instant::now();
    tokio::spawn(listen_for_probes(LAN_PROBE_PORT, LAN_PROBE_LISTEN));
    sleep(LAN_PROBE_START).await;

    let deadline = started + LAN_PROBE_UNTIL;
    let probes = assignment.peers.iter().flat_map(|peer| {
        peer.addresses.iter().map(move |&address| async move {
            let target = SocketAddr::new(address, LAN_PROBE_PORT);
            let (outcome, rtt_ms) = probe_until(target, deadline).await;
            LanProbe {
                serial_number: peer.serial_number.clone(),
                address,
                outcome,
                rtt_ms,
            }
        })
    });
    let results = futures::future::join_all(probes).await;
    SafeCommandResponse {
        id,
        command: SafeCommandRx::ProbeLan {
            run: assignment.run,
            results,
        },
        status: 0,
    }
}

/// Accepts and drops connections so peers' probes complete, then closes.
async fn listen_for_probes(port: u16, open_for: Duration) {
    // Dual-stack where IPv6 is available, so peers' IPv4 and IPv6 addresses both work.
    let bound = match TcpListener::bind((Ipv6Addr::UNSPECIFIED, port)).await {
        Ok(listener) => Ok(listener),
        Err(err) if err.kind() == ErrorKind::AddrInUse => Err(err),
        Err(_) => TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await,
    };
    let listener = match bound {
        Ok(listener) => listener,
        // An earlier run's listener is still open and answers for this one.
        Err(err) if err.kind() == ErrorKind::AddrInUse => {
            tracing::info!(port, "LAN probe listener already open");
            return;
        }
        Err(err) => {
            tracing::error!(port, "Failed to open the LAN probe listener: {err}");
            return;
        }
    };
    let accept = async {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => drop(stream),
                Err(err) => {
                    tracing::warn!("LAN probe listener failed to accept: {err}");
                    sleep(Duration::from_millis(100)).await;
                }
            }
        }
    };
    tokio::select! {
        _ = sleep(open_for) => {}
        _ = accept => {}
    }
}

/// Retries while the peer isn't listening yet: it starts on its own next poll.
async fn probe_until(target: SocketAddr, deadline: Instant) -> (LanProbeOutcome, Option<u32>) {
    loop {
        let (outcome, rtt_ms) = probe(target, LAN_PROBE_CONNECT_TIMEOUT).await;
        let inconclusive = matches!(outcome, LanProbeOutcome::Refused | LanProbeOutcome::Failed);
        if !inconclusive || Instant::now() + LAN_PROBE_RETRY >= deadline {
            return (outcome, rtt_ms);
        }
        sleep(LAN_PROBE_RETRY).await;
    }
}

async fn probe(target: SocketAddr, limit: Duration) -> (LanProbeOutcome, Option<u32>) {
    let started = Instant::now();
    let outcome = match timeout(limit, TcpStream::connect(target)).await {
        Err(_) => LanProbeOutcome::TimedOut,
        Ok(Ok(_)) => LanProbeOutcome::Connected,
        Ok(Err(err)) => match err.kind() {
            ErrorKind::ConnectionRefused => LanProbeOutcome::Refused,
            ErrorKind::TimedOut => LanProbeOutcome::TimedOut,
            ErrorKind::HostUnreachable | ErrorKind::NetworkUnreachable => {
                LanProbeOutcome::Unreachable
            }
            _ => {
                tracing::warn!(%target, "LAN probe failed: {err}");
                LanProbeOutcome::Failed
            }
        },
    };
    let answered = matches!(
        outcome,
        LanProbeOutcome::Connected | LanProbeOutcome::Refused
    );
    let rtt_ms = answered.then(|| u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX));
    (outcome, rtt_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_open_port_connects_and_a_closed_one_refuses() -> anyhow::Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let open = listener.local_addr()?;
        let (outcome, rtt_ms) = probe(open, LAN_PROBE_CONNECT_TIMEOUT).await;
        assert_eq!(outcome, LanProbeOutcome::Connected);
        assert!(rtt_ms.is_some());

        let closed = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await?
            .local_addr()?;
        let (outcome, rtt_ms) = probe(closed, LAN_PROBE_CONNECT_TIMEOUT).await;
        assert_eq!(outcome, LanProbeOutcome::Refused);
        assert!(rtt_ms.is_some());
        Ok(())
    }

    #[test]
    fn active_detection_profile_with_device_is_active() {
        // Active profile: DEVICE column contains a real interface name.
        // This is the case NM 1.22.x reported incorrectly via the ACTIVE field.
        let (name, is_active, uuid) =
            parse_nm_connection_list_line("HomeWifi:802-11-wireless:wlan0:abc-123").unwrap();
        assert_eq!(name, "HomeWifi");
        assert!(is_active);
        assert_eq!(uuid, "abc-123");
    }

    #[test]
    fn active_detection_profile_with_dash_is_inactive() {
        let (name, is_active, _) =
            parse_nm_connection_list_line("OfficeWifi:802-11-wireless:--:def-456").unwrap();
        assert_eq!(name, "OfficeWifi");
        assert!(!is_active);
    }

    #[test]
    fn active_detection_profile_with_empty_device_is_inactive() {
        let (name, is_active, _) =
            parse_nm_connection_list_line("GuestWifi:802-11-wireless::ghi-789").unwrap();
        assert_eq!(name, "GuestWifi");
        assert!(!is_active);
    }

    #[test]
    fn active_detection_skips_non_wifi_connections() {
        assert!(parse_nm_connection_list_line("Wired:802-3-ethernet:eth0:jkl-000").is_none());
        assert!(parse_nm_connection_list_line("lo:loopback:lo:mno-111").is_none());
    }

    #[test]
    fn active_detection_handles_escaped_colon_in_name() {
        let (name, is_active, _) =
            parse_nm_connection_list_line("My\\:Network:802-11-wireless:wlan0:pqr-222").unwrap();
        assert_eq!(name, "My:Network");
        assert!(is_active);
    }

    #[test]
    fn active_detection_full_output_mixed_profiles() {
        // Realistic nmcli -t -f NAME,TYPE,DEVICE,UUID connection show output:
        // the active profile has a device name; inactive ones have "--".
        let output = "\
HomeWifi:802-11-wireless:wlan0:uuid-1\n\
OfficeWifi:802-11-wireless:--:uuid-2\n\
Wired connection 1:802-3-ethernet:eth0:uuid-3\n\
BackupAP:802-11-wireless:--:uuid-4";

        let entries: Vec<(String, bool, String)> = output
            .lines()
            .filter_map(parse_nm_connection_list_line)
            .collect();

        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].0, "HomeWifi");
        assert!(entries[0].1, "HomeWifi should be active (device=wlan0)");
        assert_eq!(entries[1].0, "OfficeWifi");
        assert!(!entries[1].1, "OfficeWifi should be inactive (device=--)");
        assert_eq!(entries[2].0, "BackupAP");
        assert!(!entries[2].1, "BackupAP should be inactive (device=--)");
    }

    const NM_CONNECTION_FIELDS: usize = 5;

    fn parse_nm_profile_line(line: &str) -> Option<NMProfile> {
        let fields = split_terse_line(line, NM_CONNECTION_FIELDS);
        if fields.len() < NM_CONNECTION_FIELDS || fields[1] != "802-11-wireless" {
            return None;
        }
        let ssid = if fields[2].is_empty() {
            None
        } else {
            Some(fields[2].clone())
        };
        let password = if fields[3].is_empty() || fields[3] == "--" {
            None
        } else {
            Some(fields[3].clone())
        };
        Some(NMProfile {
            name: fields[0].clone(),
            ssid,
            password,
            is_active: fields[4] == "activated",
            ..Default::default()
        })
    }

    #[test]
    fn parse_nm_profiles_filters_wifi_and_extracts_fields() {
        let output = "\
CorpWifi:802-11-wireless:CorpWifi:secretpass:activated\n\
BackupAP:802-11-wireless:BackupAP::--\n\
Wired:802-3-ethernet:::--\n\
OpenNet:802-11-wireless:OpenNet:--:--";

        let profiles: Vec<NMProfile> = output.lines().filter_map(parse_nm_profile_line).collect();

        assert_eq!(profiles.len(), 3);

        assert_eq!(profiles[0].name, "CorpWifi");
        assert_eq!(profiles[0].ssid, Some("CorpWifi".to_string()));
        assert_eq!(profiles[0].password, Some("secretpass".to_string()));
        assert!(profiles[0].is_active);

        assert_eq!(profiles[1].name, "BackupAP");
        assert_eq!(profiles[1].ssid, Some("BackupAP".to_string()));
        assert_eq!(profiles[1].password, None);
        assert!(!profiles[1].is_active);

        assert_eq!(profiles[2].name, "OpenNet");
        assert_eq!(profiles[2].password, None);
        assert!(!profiles[2].is_active);
    }

    #[test]
    fn parse_nm_profiles_handles_colon_in_ssid_and_password() {
        let profile =
            parse_nm_profile_line("My\\:Network:802-11-wireless:My\\:Network:my\\:pass:activated")
                .unwrap();
        assert_eq!(profile.name, "My:Network");
        assert_eq!(profile.ssid, Some("My:Network".to_string()));
        assert_eq!(profile.password, Some("my:pass".to_string()));
        assert!(profile.is_active);
    }

    #[test]
    fn parse_nm_profiles_skips_non_wifi() {
        assert!(parse_nm_profile_line("eth0:802-3-ethernet:::--").is_none());
    }

    #[test]
    fn nm_profile_detail_wpa2_personal() {
        let stdout = "802-11-wireless.ssid:CorpWifi\n\
802-11-wireless-security.key-mgmt:wpa-psk\n\
802-11-wireless-security.psk:secret123\n\
802-11-wireless.hidden:no\n\
802-11-wireless-security.pmf:0\n";
        let p = parse_nm_profile_detail(stdout);
        assert_eq!(p.ssid, Some("CorpWifi".to_string()));
        assert_eq!(p.password, Some("secret123".to_string()));
        assert_eq!(p.key_mgmt, Some("wpa-psk".to_string()));
        assert_eq!(p.hidden, Some(false));
        assert_eq!(p.pmf, Some("0".to_string()));
        assert_eq!(p.eap, None);
    }

    #[test]
    fn nm_profile_detail_open_network_explicit_key_mgmt() {
        let stdout = "802-11-wireless.ssid:GuestWifi\n\
802-11-wireless-security.key-mgmt:none\n\
802-11-wireless.hidden:no\n";
        let p = parse_nm_profile_detail(stdout);
        assert_eq!(p.key_mgmt, Some("none".to_string()));
        assert_eq!(p.password, None);
    }

    #[test]
    fn missing_required_psk_true_for_wpa_psk_without_password() {
        let profile = NMProfile {
            key_mgmt: Some("wpa-psk".to_string()),
            password: None,
            ..Default::default()
        };
        assert!(missing_required_psk(&profile));
    }

    #[test]
    fn missing_required_psk_false_for_wpa_psk_with_password() {
        let profile = NMProfile {
            key_mgmt: Some("wpa-psk".to_string()),
            password: Some("secret123".to_string()),
            ..Default::default()
        };
        assert!(!missing_required_psk(&profile));
    }

    #[test]
    fn missing_required_psk_true_for_sae_without_password() {
        let profile = NMProfile {
            key_mgmt: Some("sae".to_string()),
            password: None,
            ..Default::default()
        };
        assert!(missing_required_psk(&profile));
    }

    #[test]
    fn missing_required_psk_false_for_open_without_password() {
        let profile = NMProfile {
            key_mgmt: Some("open".to_string()),
            password: None,
            ..Default::default()
        };
        assert!(!missing_required_psk(&profile));
    }

    #[test]
    fn missing_required_psk_false_for_wpa_eap_without_identity() {
        // wpa-eap is deliberately out of scope for this retry (requirements.md
        // FR4): the diagnosed failure and its fix are scoped to wpa-psk/sae only.
        let profile = NMProfile {
            key_mgmt: Some("wpa-eap".to_string()),
            password: None,
            eap_identity: None,
            ..Default::default()
        };
        assert!(!missing_required_psk(&profile));
    }

    #[test]
    fn missing_required_psk_false_for_unknown_key_mgmt() {
        let profile = NMProfile {
            key_mgmt: None,
            password: None,
            ..Default::default()
        };
        assert!(!missing_required_psk(&profile));
    }

    #[test]
    fn nm_profile_detail_open_network_no_security_block_sets_sentinel() {
        // No 802-11-wireless-security lines at all: sentinel "open" must be set.
        let stdout = "802-11-wireless.ssid:FreeWifi\n\
802-11-wireless.hidden:no\n";
        let p = parse_nm_profile_detail(stdout);
        assert_eq!(p.key_mgmt, Some("open".to_string()));
        assert_eq!(p.password, None);
    }

    #[test]
    fn nm_profile_detail_key_mgmt_dash_sets_sentinel() {
        // key-mgmt field present but value is "--": treat as no security block.
        let stdout = "802-11-wireless.ssid:FreeWifi\n\
802-11-wireless-security.key-mgmt:--\n";
        let p = parse_nm_profile_detail(stdout);
        assert_eq!(p.key_mgmt, Some("open".to_string()));
    }

    #[test]
    fn nm_profile_detail_hidden_yes_no_parsing() {
        let yes = parse_nm_profile_detail("802-11-wireless.hidden:yes\n");
        assert_eq!(yes.hidden, Some(true));
        let no = parse_nm_profile_detail("802-11-wireless.hidden:no\n");
        assert_eq!(no.hidden, Some(false));
        let missing = parse_nm_profile_detail("802-11-wireless.ssid:X\n");
        assert_eq!(missing.hidden, None);
        let dash = parse_nm_profile_detail("802-11-wireless.hidden:--\n");
        assert_eq!(dash.hidden, None);
    }

    #[test]
    fn nm_profile_detail_eap_enterprise_fields() {
        let stdout = "802-11-wireless.ssid:CorpEAP\n\
802-11-wireless-security.key-mgmt:wpa-eap\n\
802-11-wireless.hidden:no\n\
802-11-wireless-security.pmf:1\n\
802-1x.eap:peap\n\
802-1x.phase2-auth:mschapv2\n\
802-1x.anonymous-identity:anon@corp.com\n\
802-1x.identity:user@corp.com\n";
        let p = parse_nm_profile_detail(stdout);
        assert_eq!(p.key_mgmt, Some("wpa-eap".to_string()));
        assert_eq!(p.pmf, Some("1".to_string()));
        assert_eq!(p.eap, Some("peap".to_string()));
        assert_eq!(p.phase2_auth, Some("mschapv2".to_string()));
        assert_eq!(p.anonymous_identity, Some("anon@corp.com".to_string()));
        assert_eq!(p.eap_identity, Some("user@corp.com".to_string()));
    }

    #[test]
    fn nm_profile_detail_absent_eap_fields_are_none() {
        let stdout = "802-11-wireless.ssid:X\n\
802-1x.eap:--\n\
802-1x.phase2-auth:--\n\
802-1x.anonymous-identity:--\n\
802-1x.identity:--\n";
        let p = parse_nm_profile_detail(stdout);
        assert_eq!(p.eap, None);
        assert_eq!(p.phase2_auth, None);
        assert_eq!(p.anonymous_identity, None);
        assert_eq!(p.eap_identity, None);
    }

    #[test]
    fn nm_profile_detail_autoconnect_priority_present() {
        let stdout = "802-11-wireless.ssid:CorpWifi\n\
connection.autoconnect-priority:500\n";
        let p = parse_nm_profile_detail(stdout);
        assert_eq!(p.autoconnect_priority, Some(500));
    }

    #[test]
    fn nm_profile_detail_autoconnect_priority_absent() {
        let p = parse_nm_profile_detail("802-11-wireless.ssid:CorpWifi\n");
        assert_eq!(p.autoconnect_priority, None);
    }

    #[test]
    fn nm_profile_detail_autoconnect_priority_dash() {
        let p = parse_nm_profile_detail("connection.autoconnect-priority:--\n");
        assert_eq!(p.autoconnect_priority, None);
    }

    #[test]
    fn nm_profile_detail_autoconnect_priority_non_numeric() {
        let p = parse_nm_profile_detail("connection.autoconnect-priority:not-a-number\n");
        assert_eq!(p.autoconnect_priority, None);
    }

    fn wifi_net(ssid: Option<&str>, bssid: &str, signal: i32) -> WifiNetwork {
        WifiNetwork {
            ssid: ssid.map(String::from),
            bssid: bssid.to_string(),
            signal: Some(signal),
            rate: Some(100),
            security: Some("WPA2".to_string()),
            channel: Some(6),
        }
    }

    #[test]
    fn merge_resolves_empty_ssid_bssid_from_probe() {
        let broadcast = vec![wifi_net(None, "AA:AA:AA:AA:AA:AA", 40)];
        let probes = vec![vec![wifi_net(Some("Hidden"), "AA:AA:AA:AA:AA:AA", 40)]];
        let merged = merge_scan_results(broadcast, probes);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].ssid, Some("Hidden".to_string()));
    }

    #[test]
    fn merge_appends_probe_only_bssid() {
        let broadcast = vec![wifi_net(Some("Visible"), "AA:AA:AA:AA:AA:AA", 60)];
        let probes = vec![vec![wifi_net(Some("Hidden"), "BB:BB:BB:BB:BB:BB", 30)]];
        let merged = merge_scan_results(broadcast, probes);
        assert_eq!(merged.len(), 2);
        assert!(
            merged
                .iter()
                .any(|n| n.bssid == "BB:BB:BB:BB:BB:BB" && n.ssid == Some("Hidden".to_string()))
        );
    }

    #[test]
    fn merge_first_probe_wins_on_conflicting_bssid() {
        let probes = vec![
            vec![wifi_net(Some("First"), "CC:CC:CC:CC:CC:CC", 50)],
            vec![wifi_net(Some("Second"), "CC:CC:CC:CC:CC:CC", 55)],
        ];
        let merged = merge_scan_results(vec![], probes);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].ssid, Some("First".to_string()));
    }

    #[test]
    fn merge_never_overwrites_broadcast_resolved_ssid() {
        let broadcast = vec![wifi_net(Some("Real"), "DD:DD:DD:DD:DD:DD", 70)];
        let probes = vec![vec![wifi_net(Some("Other"), "DD:DD:DD:DD:DD:DD", 20)]];
        let merged = merge_scan_results(broadcast, probes);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].ssid, Some("Real".to_string()));
    }

    #[test]
    fn parse_wifi_scan_normal_ap() {
        let net =
            parse_wifi_scan_line("CorpWifi:AA\\:46\\:8D\\:29\\:A7\\:16:82:130 Mbit/s:WPA2:11")
                .unwrap();
        assert_eq!(net.ssid, Some("CorpWifi".to_string()));
        assert_eq!(net.bssid, "AA:46:8D:29:A7:16");
        assert_eq!(net.signal, Some(82));
        assert_eq!(net.rate, Some(130));
        assert_eq!(net.security, Some("WPA2".to_string()));
        assert_eq!(net.channel, Some(11));
    }

    #[test]
    fn parse_wifi_scan_hidden_ap_keeps_bssid() {
        let net =
            parse_wifi_scan_line(":AA\\:BB\\:CC\\:DD\\:EE\\:FF:60:270 Mbit/s:WPA2:36").unwrap();
        assert_eq!(net.ssid, None);
        assert_eq!(net.bssid, "AA:BB:CC:DD:EE:FF");
        assert_eq!(net.channel, Some(36));
    }

    #[test]
    fn parse_wifi_scan_open_network_has_no_security() {
        let net =
            parse_wifi_scan_line("CafeNet:11\\:22\\:33\\:44\\:55\\:66:45:54 Mbit/s:--:6").unwrap();
        assert_eq!(net.ssid, Some("CafeNet".to_string()));
        assert_eq!(net.security, None);
    }

    #[test]
    fn parse_wifi_scan_ssid_with_escaped_colon() {
        let net =
            parse_wifi_scan_line("My\\:Net:AA\\:BB\\:CC\\:DD\\:EE\\:FF:70:130 Mbit/s:WPA1 WPA2:1")
                .unwrap();
        assert_eq!(net.ssid, Some("My:Net".to_string()));
        assert_eq!(net.security, Some("WPA1 WPA2".to_string()));
    }

    #[test]
    fn parse_wifi_scan_fractional_rate_rounds() {
        let net =
            parse_wifi_scan_line("OldNet:AA\\:BB\\:CC\\:DD\\:EE\\:FF:30:5.5 Mbit/s:WEP:3").unwrap();
        assert_eq!(net.rate, Some(6));
    }

    #[test]
    fn parse_wifi_scan_skips_bad_rows() {
        // Both SSID and BSSID empty.
        assert!(parse_wifi_scan_line("::60:270 Mbit/s:WPA2:36").is_none());
        // Unparseable signal.
        assert!(
            parse_wifi_scan_line("Net:AA\\:BB\\:CC\\:DD\\:EE\\:FF:high:54 Mbit/s:WPA2:6").is_none()
        );
        // Too few fields.
        assert!(parse_wifi_scan_line("Net:AA\\:BB\\:CC\\:DD\\:EE\\:FF:60").is_none());
        assert!(parse_wifi_scan_line("").is_none());
    }

    fn nm_profile(
        name: &str,
        ssid: &str,
        key_mgmt: &str,
        password: Option<&str>,
        hidden: bool,
        is_active: bool,
    ) -> NMProfile {
        NMProfile {
            name: name.to_string(),
            ssid: Some(ssid.to_string()),
            password: password.map(str::to_string),
            key_mgmt: Some(key_mgmt.to_string()),
            hidden: Some(hidden),
            is_active,
            ..Default::default()
        }
    }

    #[test]
    fn active_profile_matches_open_same_ssid_and_hidden() {
        let profile = nm_profile("n", "OpenNet", "open", None, false, true);
        assert!(active_profile_matches(&profile, "OpenNet", false, None));
    }

    #[test]
    fn active_profile_matches_open_hidden_mismatch_is_not_a_match() {
        // Same SSID both ways, but hidden state flips: must not read as unchanged.
        let profile = nm_profile("n", "OpenNet", "open", None, true, true);
        assert!(!active_profile_matches(&profile, "OpenNet", false, None));
        let profile = nm_profile("n", "OpenNet", "open", None, false, true);
        assert!(!active_profile_matches(&profile, "OpenNet", true, None));
    }

    #[test]
    fn active_profile_matches_secured_same_ssid_psk_and_hidden() {
        let profile = nm_profile("n", "HC-Teton", "wpa-psk", Some("secret"), false, true);
        assert!(active_profile_matches(
            &profile,
            "HC-Teton",
            false,
            Some("secret")
        ));
    }

    #[test]
    fn active_profile_matches_secured_hidden_mismatch_is_not_a_match() {
        let profile = nm_profile("n", "HC-Teton", "wpa-psk", Some("secret"), true, true);
        assert!(!active_profile_matches(
            &profile,
            "HC-Teton",
            false,
            Some("secret")
        ));
    }

    #[test]
    fn active_profile_matches_secured_psk_mismatch_is_not_a_match() {
        let profile = nm_profile("n", "HC-Teton", "wpa-psk", Some("old"), false, true);
        assert!(!active_profile_matches(
            &profile,
            "HC-Teton",
            false,
            Some("new")
        ));
    }

    #[test]
    fn profile_security_type_maps_known_key_mgmt() {
        assert_eq!(
            profile_security_type(&nm_profile("n", "s", "open", None, false, false)),
            Some("open")
        );
        assert_eq!(
            profile_security_type(&nm_profile("n", "s", "none", None, false, false)),
            Some("open")
        );
        assert_eq!(
            profile_security_type(&nm_profile("n", "s", "wpa-psk", None, false, false)),
            Some("wpa-psk")
        );
        assert_eq!(
            profile_security_type(&nm_profile("n", "s", "sae", None, false, false)),
            Some("sae")
        );
        assert_eq!(
            profile_security_type(&nm_profile("n", "s", "owe", None, false, false)),
            Some("owe")
        );
        assert_eq!(
            profile_security_type(&nm_profile("n", "s", "wpa-eap", None, false, false)),
            Some("wpa-eap")
        );
    }

    #[test]
    fn profile_security_type_unknown_key_mgmt_is_none() {
        let mut p = nm_profile("n", "s", "wep", None, false, false);
        assert_eq!(profile_security_type(&p), None);
        p.key_mgmt = None;
        assert_eq!(profile_security_type(&p), None);
    }

    #[test]
    fn psk_matches_open_ignores_psk() {
        assert!(psk_matches(Some("a"), Some("b"), true));
        assert!(psk_matches(None, None, true));
    }

    #[test]
    fn psk_matches_secured_none_is_wildcard() {
        assert!(psk_matches(None, Some("secret"), false));
    }

    #[test]
    fn psk_matches_secured_equal_matches() {
        assert!(psk_matches(Some("secret"), Some("secret"), false));
    }

    #[test]
    fn psk_matches_secured_unequal_does_not_match() {
        assert!(!psk_matches(Some("old"), Some("new"), false));
    }

    #[test]
    fn select_adoption_candidate_finds_matching_profile_under_different_name() {
        let mut current_profiles = HashMap::new();
        current_profiles.insert(
            "hazeldene-house-new".to_string(),
            nm_profile(
                "hazeldene-house-new",
                "HC-Teton",
                "wpa-psk",
                Some("secret"),
                false,
                false,
            ),
        );
        let intent_profile_names = HashSet::new();
        let claimed = HashSet::new();

        let candidate = select_adoption_candidate(
            &current_profiles,
            &intent_profile_names,
            &claimed,
            "HC-Teton",
            "HC-Teton",
            false,
            "wpa-psk",
            Some("secret"),
        );

        assert_eq!(
            candidate.map(|p| p.name.as_str()),
            Some("hazeldene-house-new")
        );
    }

    #[test]
    fn select_adoption_candidate_excludes_profile_owned_by_another_intent_entry() {
        let mut current_profiles = HashMap::new();
        current_profiles.insert(
            "other-owner".to_string(),
            nm_profile(
                "other-owner",
                "HC-Teton",
                "wpa-psk",
                Some("secret"),
                false,
                false,
            ),
        );
        let mut intent_profile_names = HashSet::new();
        intent_profile_names.insert("other-owner".to_string());
        let claimed = HashSet::new();

        let candidate = select_adoption_candidate(
            &current_profiles,
            &intent_profile_names,
            &claimed,
            "HC-Teton",
            "HC-Teton",
            false,
            "wpa-psk",
            Some("secret"),
        );

        assert!(candidate.is_none());
    }

    #[test]
    fn select_adoption_candidate_excludes_already_claimed_profile() {
        let mut current_profiles = HashMap::new();
        current_profiles.insert(
            "already-claimed".to_string(),
            nm_profile(
                "already-claimed",
                "HC-Teton",
                "wpa-psk",
                Some("secret"),
                false,
                false,
            ),
        );
        let intent_profile_names = HashSet::new();
        let mut claimed = HashSet::new();
        claimed.insert("already-claimed".to_string());

        let candidate = select_adoption_candidate(
            &current_profiles,
            &intent_profile_names,
            &claimed,
            "HC-Teton",
            "HC-Teton",
            false,
            "wpa-psk",
            Some("secret"),
        );

        assert!(candidate.is_none());
    }

    #[test]
    fn select_adoption_candidate_excludes_ssid_mismatch() {
        let mut current_profiles = HashMap::new();
        current_profiles.insert(
            "other-net".to_string(),
            nm_profile(
                "other-net",
                "SomeOtherSSID",
                "wpa-psk",
                Some("secret"),
                false,
                false,
            ),
        );

        let candidate = select_adoption_candidate(
            &current_profiles,
            &HashSet::new(),
            &HashSet::new(),
            "HC-Teton",
            "HC-Teton",
            false,
            "wpa-psk",
            Some("secret"),
        );

        assert!(candidate.is_none());
    }

    #[test]
    fn select_adoption_candidate_excludes_hidden_mismatch() {
        let mut current_profiles = HashMap::new();
        current_profiles.insert(
            "hidden-net".to_string(),
            nm_profile(
                "hidden-net",
                "HC-Teton",
                "wpa-psk",
                Some("secret"),
                true,
                false,
            ),
        );

        let candidate = select_adoption_candidate(
            &current_profiles,
            &HashSet::new(),
            &HashSet::new(),
            "HC-Teton",
            "HC-Teton",
            false,
            "wpa-psk",
            Some("secret"),
        );

        assert!(candidate.is_none());
    }

    #[test]
    fn select_adoption_candidate_never_adopts_sae_or_owe() {
        // sae/owe are refused upstream, so a surviving intent entry's
        // security_type is never sae/owe, and this must never match one.
        let mut current_profiles = HashMap::new();
        current_profiles.insert(
            "wpa3-net".to_string(),
            nm_profile("wpa3-net", "HC-Teton", "sae", Some("secret"), false, false),
        );

        let candidate = select_adoption_candidate(
            &current_profiles,
            &HashSet::new(),
            &HashSet::new(),
            "HC-Teton",
            "HC-Teton",
            false,
            "wpa-psk",
            Some("secret"),
        );

        assert!(candidate.is_none());
    }

    #[test]
    fn select_adoption_candidate_excludes_psk_mismatch_for_secured_network() {
        let mut current_profiles = HashMap::new();
        current_profiles.insert(
            "wrong-psk".to_string(),
            nm_profile(
                "wrong-psk",
                "HC-Teton",
                "wpa-psk",
                Some("old-secret"),
                false,
                false,
            ),
        );

        let candidate = select_adoption_candidate(
            &current_profiles,
            &HashSet::new(),
            &HashSet::new(),
            "HC-Teton",
            "HC-Teton",
            false,
            "wpa-psk",
            Some("new-secret"),
        );

        assert!(candidate.is_none());
    }

    #[test]
    fn select_adoption_candidate_includes_unreadable_psk_as_wildcard() {
        let mut current_profiles = HashMap::new();
        current_profiles.insert(
            "unreadable-psk".to_string(),
            nm_profile("unreadable-psk", "HC-Teton", "wpa-psk", None, false, false),
        );

        let candidate = select_adoption_candidate(
            &current_profiles,
            &HashSet::new(),
            &HashSet::new(),
            "HC-Teton",
            "HC-Teton",
            false,
            "wpa-psk",
            Some("secret"),
        );

        assert_eq!(candidate.map(|p| p.name.as_str()), Some("unreadable-psk"));
    }

    #[test]
    fn select_adoption_candidate_open_network_ignores_psk() {
        let mut current_profiles = HashMap::new();
        current_profiles.insert(
            "open-net".to_string(),
            nm_profile("open-net", "OpenGuest", "open", None, false, false),
        );

        let candidate = select_adoption_candidate(
            &current_profiles,
            &HashSet::new(),
            &HashSet::new(),
            "OpenGuest",
            "OpenGuest",
            false,
            "open",
            None,
        );

        assert_eq!(candidate.map(|p| p.name.as_str()), Some("open-net"));
    }

    #[test]
    fn select_adoption_candidate_tie_break_prefers_active() {
        let mut current_profiles = HashMap::new();
        current_profiles.insert(
            "inactive-one".to_string(),
            nm_profile(
                "inactive-one",
                "HC-Teton",
                "wpa-psk",
                Some("secret"),
                false,
                false,
            ),
        );
        current_profiles.insert(
            "active-one".to_string(),
            nm_profile(
                "active-one",
                "HC-Teton",
                "wpa-psk",
                Some("secret"),
                false,
                true,
            ),
        );

        let candidate = select_adoption_candidate(
            &current_profiles,
            &HashSet::new(),
            &HashSet::new(),
            "HC-Teton",
            "HC-Teton",
            false,
            "wpa-psk",
            Some("secret"),
        );

        assert_eq!(candidate.map(|p| p.name.as_str()), Some("active-one"));
    }

    #[test]
    fn select_adoption_candidate_tie_break_falls_back_to_lexically_first_name() {
        let mut current_profiles = HashMap::new();
        current_profiles.insert(
            "zzz-profile".to_string(),
            nm_profile(
                "zzz-profile",
                "HC-Teton",
                "wpa-psk",
                Some("secret"),
                false,
                false,
            ),
        );
        current_profiles.insert(
            "aaa-profile".to_string(),
            nm_profile(
                "aaa-profile",
                "HC-Teton",
                "wpa-psk",
                Some("secret"),
                false,
                false,
            ),
        );

        let candidate = select_adoption_candidate(
            &current_profiles,
            &HashSet::new(),
            &HashSet::new(),
            "HC-Teton",
            "HC-Teton",
            false,
            "wpa-psk",
            Some("secret"),
        );

        assert_eq!(candidate.map(|p| p.name.as_str()), Some("aaa-profile"));
    }

    #[test]
    fn associated_bssid_from_iw_link() {
        let connected = "Connected to 36:70:4e:4e:60:01 (on wlP1p1s0)\n\tSSID: Teton\n\tfreq: 2437\n\tsignal: -31 dBm\n";
        assert_eq!(
            associated_bssid(connected).as_deref(),
            Some("36:70:4e:4e:60:01")
        );
        assert_eq!(associated_bssid("Not connected.\n"), None);
        assert_eq!(associated_bssid(""), None);
    }
}
