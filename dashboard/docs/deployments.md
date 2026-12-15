---
title: Deployments
description: Roll out new releases canary-first, verify they're healthy, then confirm across the distribution.
---

Deployments are how you roll out new releases to your fleet. Stable releases use a canary-first approach: Smith automatically selects devices, you verify they're healthy, then confirm a full rollout to all remaining devices in the distribution.

## Core concepts

- **Package list** — a named, versioned set of packages that defines what software runs on your devices.
- **Release** — a published snapshot of a package list, immutable once created. Every deployment targets a specific release.
- **Distribution** — a logical group of devices that shares a target release. Devices belong to exactly one distribution.
- **Canary devices** — the small subset of devices that receive a release first, before the rest of the fleet.
- **Release candidate (RC)** — a release flagged so it can never roll out fleet-wide. It only reaches the devices selected for it unless explicitly promoted to a stable release.
- **LTS** — a release designated as one to keep devices on long-term. The flag is a record of that decision, so every version ever designated keeps its mark and the history stays readable.
- **Follow latest** — a per-device flag deciding whether fleet-wide rollouts move that device. Devices that do not follow latest stay where they are until an operator targets them explicitly.

## How a deployment works

1. **Create a release** from a package list.
2. **Create a deployment** targeting that release. Smith automatically assigns canaries for a stable release. For a release candidate, select target devices by IDs or labels.
3. **Canary devices update** to the new release.
4. **Verify health** — check that canary devices are running correctly (services healthy, online, no regressions).
5. **Confirm full rollout** — the remaining devices in the distribution update in staggered groups (see [Staggered rollouts](#staggered-rollouts)). Or, if something looks wrong, yank the release before it spreads.

## Walkthrough: RC to full rollout

This example walks through a complete release cycle using a release candidate for early validation, then promoting it to a stable release and rolling it out automatically to the whole fleet.

### Step 1 — Create a new package list revision

Open the **Package Lists** section in the dashboard and update your package list with the new set of packages. Save the revision — this becomes the source of truth for what will be installed on devices.

### Step 2 — Publish a release candidate

From the package list, publish a new release and mark it as a **release candidate**. Give it a meaningful name, such as `v1.5.0-rc.1`.

Because it is an RC, Smith will never automatically roll it out beyond its selected devices — this flag is a hard guardrail.

### Step 3 — Deploy the RC to a fixed set of devices

Create a deployment for the RC release and target a specific set of devices by their IDs. For this example, choose three devices from a known-good lab bench:

- `device-lab-01`
- `device-lab-02`
- `device-lab-03`

These devices will receive the RC build. The rest of the fleet is unaffected.

### Step 4 — Validate the RC

Monitor the selected test devices in the dashboard. Look for:

- All watchdog-monitored services reporting healthy.
- Devices staying online (last ping within the expected window).
- No unexpected reboots or error logs.

Let the RC run on these devices for as long as your process requires — hours, days, or longer. There is no time pressure because a full rollout is blocked by design.

### Step 5 — Promote the RC to a stable release

Once you are satisfied with the RC, choose **Promote** on its release page or deployment page. This creates a stable release with the same packages and services, named after the RC without its `-rc` suffix unless you change it. The new release starts as a draft; publish it to make it eligible for fleet-wide rollout.

The devices already running the RC continue running it uninterrupted — promotion does not trigger any updates on its own.

### Step 6 — Create a new deployment with automatic canary selection

Now publish a new deployment targeting the promoted stable release, this time using **automatic canary selection**. Smith will pick up to 10 canary devices from the distribution, prioritizing:

1. Devices with all watchdog services healthy.
2. Devices with higher network speed test scores.
3. Devices with the most recent last ping.

This means the healthiest, best-connected devices in your fleet receive the update first — maximizing the chance of catching issues before they reach everything else.

### Step 7 — Confirm full rollout

After verifying the automatic canary devices are healthy, confirm the full rollout from the deployment detail page. All remaining devices in the distribution will update to the new release, in staggered groups over up to 95 minutes. The deployment page follows their progress.

## Staggered rollouts

Confirming a full rollout does not move every device at once. When a whole site downloads a release together, its network can saturate and devices drop offline, so the devices are split into up to 20 groups that open 5 minutes apart: a full fleet rollout takes about 95 minutes from confirm to the last group. Smaller sets get one device per group.

- **Who goes first** is pseudo-random, derived from the device and the release, so it changes with every release and never follows device ids (a site's devices are provisioned in a row) or network quality.
- **Groups open on time only.** Nothing halts automatically and no group waits for the previous one to finish; the canary remains the risk gate, and yanking a release remains the way to stop a bad one.
- **A waiting device stays on its current release.** It shows as *Scheduled, eligible at HH:MM* on its device page, and it is neither pending nor outdated until its group opens. The 30 minute grace before an update counts as stuck starts when the group opens.
- **The latest action wins.** Setting a device's release by hand, a rollback, or a newer rollout replaces any pending schedule for that device.

The deployment page shows a **Phase 3: Staggered rollout** section after confirm, with how many devices are scheduled, eligible and updated, when the next group opens and when the last one does. **Finish now** opens every remaining group at once; it asks for confirmation because some departments may have trouble updating all their devices together, and it is meant for emergencies only. Finishing early is posted to the deployment Slack channel.

### Completion

A deployment stays in progress until its rollout completes: once no device is waiting for its group or online without the release yet, or at its timeout, whichever comes first. The timeout is twice the stagger window after confirm, and at least an hour. Offline devices don't hold a rollout open. Devices that haven't updated by then are marked **Timed out**; they keep their target and update when they can, but the deployment's result doesn't change. A release candidate's deployment completes the same way, starting when it is created.

The distribution page marks a release as **Deploying** while its deployment is in progress, from canaries to completion.

### Deploy to Selected

Deploying a release directly to selected devices from the device list follows the same rule above 15 devices: the selection is staggered over up to 95 minutes, and the deploy dialog says so before you submit. **Deploy all at once** skips the stagger after the same emergency confirmation. Selections of 15 devices or fewer update right away. The CLI uses the same default.

```text
PUT  /devices/release                              { "target_release_id": 42, "devices": [...], "all_at_once": false }
GET  /deployments/stagger-policy                   # threshold, group count and interval
GET  /releases/{release_id}/deployment/rollout-progress
POST /releases/{release_id}/deployment/finish-now
```

Single-device target changes and rollbacks are never staggered.

## Device selection

Stable releases always use automatic canary selection: up to 10 online, up-to-date devices, prioritizing health, network quality, and network spread. Manual canary selection is rejected by the API.

Release candidates require an explicit selection, either device IDs or labels. These are test devices, not a canary gate for a full rollout. An RC cannot be confirmed fleet-wide.

The API keeps the existing `canary_device_ids` and `canary_device_labels` field names for compatibility; they are accepted only for release candidates. Provide one non-empty selector.

```text
sm releases deploy <stable_release_id>
sm releases deploy <rc_release_id> --devices 1,2,3
sm releases deploy <rc_release_id> --labels stage=testing
```

## Release candidates

The `release_candidate` flag blocks `confirm_full_rollout` entirely. It is not a soft warning — there is no override. Use it when:

- A build should be validated on a small set before being eligible for fleet-wide distribution.
- You are running long-duration A/B tests on specific hardware.
- An experimental build should never reach production automatically.

To reach the full fleet, an RC must be explicitly promoted to a stable release first.

## Device eligibility

A device is eligible for *automatic* canary selection when it is:

- **Online** — last ping within 3 minutes.
- **Up-to-date** — currently running its target release (not mid-update).
- **In the same distribution** — belongs to the distribution the release targets.
- **Following latest** — `follow_latest` is true.

Release-candidate selection by device ID or label ignores `follow_latest`, so pinned test devices can receive candidates. Selected devices must still be online, up-to-date, and in the release’s distribution.

## LTS releases

Marking a release LTS records that it is a version you commit to keeping devices on — the build a device is flashed with in the factory, so you can tell later what shipped on which version.

```text
POST /releases/{id}   { "lts": true }
sm releases lts <release_id>            # or --clear to remove the mark
```

A release cannot be marked LTS while it is a draft, yanked, or a release candidate: a draft was never published, a yank withdrew it, and an RC is by definition not fleet-wide material.

The flag is kept on every release that ever had it, so the list of LTS versions is a history rather than a single pointer. To resolve which one is currently in force — what a flashing process should install — ask for the distribution's current LTS release, which returns the most recently designated one that is still published and not withdrawn:

```text
GET /distributions/{distribution_id}/releases/lts
```

## Pinning devices off rollouts

The dashboard shows pinned devices in the device list and their pinned target release in the device header. Use **Actions → Pin device / Unpin device** to change this setting. Pinning preserves the assigned target, which can differ from the installed release; it does not cancel an update to that target. Unpinning assigns the designated latest release of the installed distribution when one exists. This can immediately target an older version or replace a target from another distribution.

`confirm_full_rollout` retargets every device in the distribution **except** those with `follow_latest = false`. This is a hard skip, not a warning: a fleet-wide rollout cannot move a pinned device.

New devices are pinned by default, so a freshly flashed device stays on the release it shipped with until someone decides otherwise. Devices that existed before the flag was introduced were backfilled as following latest, so the existing fleet's behaviour is unchanged.

Move devices between the two states in bulk, either by id or by label:

```text
PUT /devices/follow-latest
{ "follow_latest": true, "devices": [1, 2, 3] }
{ "follow_latest": false, "labels": ["site=oslo", "stage=field"] }
```

Exactly one of `devices` or `labels` must be given. A device must carry **every** label listed to match — unlike canary label selection, which matches any. The narrower rule is deliberate: this endpoint decides whether a device receives rollouts at all, so a selector should never match more than intended. Archived devices are excluded from label matching. The response reports how many devices changed.

The device listing accepts `follow_latest` as a filter, so you can see what is pinned before and after a bulk move.

The CLI wraps this by device id: `sm pin` / `sm unpin` take the usual device selection (ids, `-l`, `-s`), and `sm pin --release <id>` sets the target release before pinning. `sm get d --pinned` lists pinned devices.

## Best practices

- Use RCs for any build that needs validation before reaching the full fleet — the hard rollout block removes the risk of accidentally confirming too early.
- Run network speed tests on your devices so Smith has connectivity data to factor into automatic selection.
- Check the deploy modal before confirming — it shows per-device network quality and service health so you can spot outliers.
- Monitor canary devices for a meaningful window before confirming, not just the first few minutes after the update lands.
- Check what is pinned (`GET /devices?follow_latest=false`) before a large rollout, so the set of devices staying behind is one you chose rather than one you inherited.
