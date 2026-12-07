//! The restart channel end to end: with smithd frozen, a Restart still reaches
//! smith-rescue, the device container reboots, and the api records the reboot.
//!
//!     cargo test -p smith-e2e -- --ignored --test-threads=1

use anyhow::{Context as _, Result, bail, ensure};
use smith_e2e::{
    Ctx, enqueue, ensure_device_online, seed_minimum, wait_for_api, wait_for_response, wait_until,
};
use sqlx::Row;
use std::time::Duration;

/// Fast path when smithd wakes smith-rescue (20 s /home tick + reboot + 10 s boot retry).
const WAKE_REBOOT_TIMEOUT: Duration = Duration::from_secs(120);
/// Timer fallback when smithd is frozen (with SMITH_RESCUE_POLL_INTERVAL_SECS=15
/// on HEAD, or 60 s on released smith-rescue).
const REBOOT_TIMEOUT: Duration = Duration::from_secs(300);
/// smithd polls /home at least every 20 s, so a stale last_ping means it is frozen.
const FROZEN_AFTER: Duration = Duration::from_secs(45);

/// Set in the job that runs the head api against the head device: there both
/// have the restart channel, so a missing one is a failure, not a skip.
const REQUIRE_RESTART_CHANNEL: &str = "E2E_REQUIRE_RESTART_CHANNEL";

/// A skip when a version-skew job runs a released image without the restart
/// channel; a failure when the job requires it.
fn skip(reason: &str) -> Result<()> {
    if std::env::var_os(REQUIRE_RESTART_CHANNEL).is_some() {
        bail!("{reason}, but {REQUIRE_RESTART_CHANNEL} is set");
    }
    println!("skipping: {reason}");
    Ok(())
}

/// `command_queue.target_boot` does not exist in a released api image.
async fn has_restart_channel(ctx: &Ctx) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM information_schema.columns
                        WHERE table_name = 'command_queue' AND column_name = 'target_boot')",
    )
    .fetch_one(&ctx.db)
    .await
    .context("checking for command_queue.target_boot")
}

/// A device image built from a release before smith-rescue does not have it.
async fn has_smith_rescue(ctx: &Ctx, device_id: i32) -> Result<bool> {
    let id = enqueue(
        ctx,
        device_id,
        r#"{"FreeForm":{"cmd":"test -x /usr/bin/smith-rescue"}}"#,
    )
    .await?;
    let (_, status) = wait_for_response(ctx, id).await?;
    Ok(status == 0)
}

/// The device's boot id, read through smithd.
async fn device_boot(ctx: &Ctx, device_id: i32) -> Result<String> {
    let id = enqueue(
        ctx,
        device_id,
        r#"{"FreeForm":{"cmd":"cat /proc/sys/kernel/random/boot_id"}}"#,
    )
    .await?;
    let (response, status) = wait_for_response(ctx, id).await?;
    ensure!(status == 0, "reading the boot id failed: {response}");
    let boot = response["FreeForm"]["stdout"]
        .as_str()
        .context("no stdout in the boot id response")?
        .trim()
        .to_string();
    ensure!(!boot.is_empty(), "empty boot id");
    Ok(boot)
}

/// Wait for `smith-rescue` to poll `/smith/restart` at least once so
/// `device.has_restart_channel` is true and `/home` leaves Restarts to it.
async fn wait_for_restart_channel(ctx: &Ctx, device_id: i32) -> Result<()> {
    wait_until(
        "smith-rescue to poll /smith/restart",
        WAKE_REBOOT_TIMEOUT,
        || async {
            let ready: bool =
                sqlx::query_scalar("SELECT has_restart_channel FROM device WHERE id = $1")
                    .bind(device_id)
                    .fetch_one(&ctx.db)
                    .await
                    .context("reading has_restart_channel")?;
            Ok(ready.then_some(()))
        },
    )
    .await
}

/// Queue a Restart, wait for the API to record the boot-id transition, and
/// verify the device comes back on that new boot.
async fn reboot_and_verify(
    ctx: &Ctx,
    device_id: i32,
    boot_before: &str,
    timeout: Duration,
) -> Result<()> {
    let restart = enqueue(ctx, device_id, r#""Restart""#).await?;
    let (message, status) = wait_until("the api to record the reboot", timeout, || async {
        let row = sqlx::query(
            "SELECT response->'Restart'->>'message' AS message, status
                 FROM command_response WHERE command_id = $1",
        )
        .bind(restart)
        .fetch_optional(&ctx.db)
        .await
        .context("polling the Restart result")?;
        Ok(row.map(|row| {
            (
                row.get::<Option<String>, _>("message"),
                row.get::<i32, _>("status"),
            )
        }))
    })
    .await?;
    ensure!(status == 0, "Restart finished with status {status}");
    let message = message.unwrap_or_default();
    ensure!(
        message.contains(boot_before),
        "the result does not name the boot that ended: {message}"
    );

    // The new boot runs a fresh smithd that answers commands again.
    ensure_device_online(ctx).await?;
    let boot_after = device_boot(ctx, device_id).await?;
    ensure!(boot_after != boot_before, "the device did not reboot");
    ensure!(
        message.contains(&boot_after),
        "the result does not name the new boot: {message}"
    );
    Ok(())
}

/// Clear any `SMITH_RESCUE_POLL_INTERVAL_SECS` override and restart
/// `smith-rescue` so it starts a fresh default 30-minute timer.
async fn reset_rescue_interval(ctx: &Ctx, device_id: i32) -> Result<()> {
    let reset = enqueue(
        ctx,
        device_id,
        r#"{"FreeForm":{"cmd":"touch /etc/smith/environment && sed -i '/^SMITH_RESCUE_POLL_INTERVAL_SECS=/d' /etc/smith/environment && systemctl restart smith-rescue"}}"#,
    )
    .await?;
    let (_, status) = wait_for_response(ctx, reset).await?;
    ensure!(status == 0, "restoring smith-rescue environment failed");
    Ok(())
}

#[tokio::test]
#[ignore = "requires running compose stack; use make test.e2e"]
async fn a_restart_wakes_smith_rescue_through_smithd() -> Result<()> {
    let ctx = Ctx::connect().await?;
    wait_for_api(&ctx).await?;
    seed_minimum(&ctx).await?;
    let device_id = ensure_device_online(&ctx).await?;

    if !has_restart_channel(&ctx).await? {
        return skip("the api under test has no restart channel");
    }
    if !has_smith_rescue(&ctx, device_id).await? {
        return skip("the device under test has no smith-rescue");
    }
    // Clear has_restart_channel before restarting smith-rescue so
    // wait_for_restart_channel proves the fresh process has already installed
    // its SIGUSR1 handler, completed its startup poll, and entered its 30-minute sleep.
    sqlx::query("UPDATE device SET has_restart_channel = false WHERE id = $1")
        .bind(device_id)
        .execute(&ctx.db)
        .await
        .context("clearing has_restart_channel before restart")?;
    reset_rescue_interval(&ctx, device_id).await?;
    wait_for_restart_channel(&ctx, device_id).await?;
    let boot_before = device_boot(&ctx, device_id).await?;

    // Completing well inside WAKE_REBOOT_TIMEOUT proves smithd woke smith-rescue via SIGUSR1.
    reboot_and_verify(&ctx, device_id, &boot_before, WAKE_REBOOT_TIMEOUT).await
}

#[tokio::test]
#[ignore = "requires running compose stack; use make test.e2e"]
async fn a_restart_reboots_a_device_whose_smithd_is_frozen() -> Result<()> {
    let ctx = Ctx::connect().await?;
    wait_for_api(&ctx).await?;
    seed_minimum(&ctx).await?;
    let device_id = ensure_device_online(&ctx).await?;

    if !has_restart_channel(&ctx).await? {
        return skip("the api under test has no restart channel");
    }
    if !has_smith_rescue(&ctx, device_id).await? {
        return skip("the device under test has no smith-rescue");
    }
    wait_for_restart_channel(&ctx, device_id).await?;

    // Shorten the background timer so the frozen-smithd fallback does not wait
    // out the 30-minute production interval during e2e.
    let set_interval = enqueue(
        &ctx,
        device_id,
        r#"{"FreeForm":{"cmd":"touch /etc/smith/environment && sed -i '/^SMITH_RESCUE_POLL_INTERVAL_SECS=/d' /etc/smith/environment && echo SMITH_RESCUE_POLL_INTERVAL_SECS=15 >> /etc/smith/environment && systemctl restart smith-rescue"}}"#,
    )
    .await?;
    let (_, status) = wait_for_response(&ctx, set_interval).await?;
    ensure!(status == 0, "configuring smith-rescue poll interval failed");

    let boot_before = device_boot(&ctx, device_id).await?;

    // SIGSTOP leaves smithd running but stuck: no poll loop, no executor.
    enqueue(
        &ctx,
        device_id,
        r#"{"FreeForm":{"cmd":"kill -STOP $(systemctl show --property=MainPID --value smithd)"}}"#,
    )
    .await?;
    let result = async {
        wait_until("smithd to stop polling /home", REBOOT_TIMEOUT, || async {
            let stale: bool = sqlx::query_scalar(
                "SELECT last_ping < now() - make_interval(secs => $2) FROM device WHERE id = $1",
            )
            .bind(device_id)
            .bind(FROZEN_AFTER.as_secs_f64())
            .fetch_one(&ctx.db)
            .await
            .context("reading last_ping")?;
            Ok(stale.then_some(()))
        })
        .await?;

        reboot_and_verify(&ctx, device_id, &boot_before, REBOOT_TIMEOUT).await
    }
    .await;

    // Restore the default environment when smithd is reachable (skip if the
    // reboot failed and smithd is still SIGSTOPped, to avoid a 90 s hang).
    let smithd_online: bool = sqlx::query_scalar(
        "SELECT COALESCE(last_ping > now() - interval '30 seconds', false) FROM device WHERE id = $1",
    )
    .bind(device_id)
    .fetch_one(&ctx.db)
    .await
    .unwrap_or(false);
    let cleanup = if result.is_ok() || smithd_online {
        reset_rescue_interval(&ctx, device_id).await
    } else {
        Ok(())
    };
    match (result, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(err), _) => Err(err),
        (Ok(()), Err(err)) => Err(err),
    }
}
