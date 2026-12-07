# GitLab Runner Orchestrator for Scaleway

Automatic provisioning of Scaleway Instances as GitLab CI runners - **pay only when you need it**.

## Features

- **Automatic server creation** when pipelines are pending/running
- **Zone fallback** - tries a priority list of Scaleway zones and reserves an IPv4 before creating an instance
- **Cost-aware deletion** - the instance is terminated once the minimum lifetime has elapsed and no jobs remain
- **Configurable root volume** - sized for Docker layer and build caches (default 50 GB)
- **Polls all projects** - one runner for the entire GitLab instance
- **State persistence** - survives restarts without data loss
- **CSV logging** - documents all server starts/stops with reason and duration
- **Rotating log files** - daily rotation

## Architecture

```mermaid
flowchart TB
    subgraph main [Main Loop]
        Poll[Polling Loop]
        Poll --> FetchProjects[GitLab: Fetch all projects]
        FetchProjects --> CheckPipelines[Per project: Pending/Running pipelines?]
        CheckPipelines -->|Yes + No server| LogStart[CSV: Log reason]
        LogStart --> ReserveIP[Scaleway: Reserve IPv4 in next zone]
        ReserveIP -->|Zone unavailable| ReserveIP
        ReserveIP --> CreateServer[Scaleway: Create stopped instance]
        CreateServer --> CloudInit[Scaleway: Apply cloud-init]
        CloudInit --> PowerOn[Scaleway: Power on]
        CheckPipelines -->|No everywhere + Server exists| CheckDelete[Check min lifetime]
        CheckDelete -->|Elapsed| LogStop[CSV: Log usage]
        LogStop --> Terminate[Scaleway: Terminate + delete volumes]
    end

    subgraph config [Config]
        ConfigToml[config/config.toml]
        RunnerToml[config/runner.toml]
    end

    subgraph logs [Logging]
        CSV[logs/runner_usage.csv]
        LogFile[logs/orchestrator.log]
    end

    ConfigToml --> main
    RunnerToml --> CloudInit
    main --> CSV
    main --> LogFile
```

## Quick Start

### 1. Build the binary

```bash
cargo build --release
```

### 2. Create configuration

On first start, `config/config.example.toml` is automatically created. Copy and customize it:

```bash
cp config/config.example.toml config/config.toml
# Edit config/config.toml with your Scaleway and GitLab credentials
```

You need a Scaleway IAM API secret key and the Project ID that should own the runners. See the [Scaleway IAM documentation](https://www.scaleway.com/en/docs/iam/how-to/create-api-keys/) for creating a key.

### 3. Create runner configuration

Create `config/runner.toml` with your GitLab Runner configuration.
You can register the GitLab Runner with the following command:

```bash
docker run -it -v /var/run/docker.sock:/var/run/docker.sock -v ./config:/etc/gitlab-runner gitlab/gitlab-runner:latest register --url https://gitlab.example.com --token YOUR_TOKEN
```

**IMPORTANT:**
Under `[runners.docker]` there is a `pull_policy` setting.
Set it to:

```toml
pull_policy = ["if-not-present"]
```

Otherwise the runner will do too many `docker image pull` requests and your IP will be banned!

### 4. Start

```bash
cargo run --release
# or
./target/release/gitlab_scaleway
```

### Docker image

A prebuilt image is published to GitHub Container Registry on every push to `master`:

```bash
docker run -d --restart always \
  -v ./config:/app/config \
  ghcr.io/wascartech/gitlab_scaleway:latest
```

Version tags (`v1.2.3`) publish `:1.2.3` and `:1.2` tags as well.

## Configuration

### config/config.toml

```toml
[gitlab]
url = "https://gitlab.example.com"
token = "glpat-xxxxxxxxxxxxxxxxxxxx"  # read_api scope

[scaleway]
token = "xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx"   # IAM API secret key
project_id = "xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx"
# Availability Zones in priority order. The runner is created in the first
# zone that can provide a reserved IPv4 address.
# Valid zones: fr-par-1/2/3, nl-ams-1/2/3, pl-waw-1/2/3, it-mil-1
zones = ["fr-par-1", "fr-par-2", "fr-par-3", "pl-waw-1"]
# The legacy single-zone form is still accepted:
# zone = "fr-par-1"
server_type = "PRO2-XS"
image = "ubuntu_noble"
ssh_public_key = "ssh-ed25519 AAAA... user@host"  # optional
volume_size_gb = 50              # minimum 10
volume_type = "sbs_volume"       # or "l_ssd" on DEV1/GP1 types
volume_iops = 15000              # optional: 5000 (default) or 15000, sbs_volume only

[runner]
name = "flexi-runner"
min_lifetime_minutes = 20
poll_interval_seconds = 30
# Whether the runner should accept jobs without tags
run_untagged = true
# Whether the runner should only run jobs on protected branches
protected = false
```

### Zone fallback

`zones` is a priority list. For each provisioning attempt the orchestrator:

1. reserves a flexible IPv4 in the zone;
2. creates the instance with that IP attached (`dynamic_ip_required = false`);
3. waits for it to boot and confirms that an IPv4 address is present.

A zone that cannot reserve an address (pool exhausted, quota, capacity) is skipped without creating an instance. If a later step fails, the attempt is terminated and its volumes and IP are released before the next zone is tried. If the server itself cannot be terminated, it is recorded in state and the fallback stops, so no untracked instance is left behind. When every zone fails, the error is logged and the next poll tries again.

Reserved IPs are owned by the orchestrator: they are recorded in `config/state.json` and released after the runner is terminated. Failed releases are kept in the pending cleanup list and retried on every poll. The `gitlab-runner` tag identifies these IPs.

The state file records the zone each runner was created in, so deletion always targets the right region. Upgrading from a single-zone state file is automatic: the orchestrator searches the configured zones for the recorded server on first start. **Keep the previous zone in `zones` for that first run**, otherwise the old server cannot be found.

Marketplace image labels such as `ubuntu_noble` work in every zone. A local image UUID only exists in one zone, so it defeats the fallback; use a label if you want the full list to be usable.

### Recovery from a stuck runner

The orchestrator re-checks the server recorded in `config/state.json` on every poll, not only at startup. If the recorded server has disappeared from Scaleway, its volumes and reserved IPs are released, the state is cleared, and the next poll provisions a new runner with the normal zone fallback. A recorded server that exists but cannot serve jobs (`stopped`, or `running` without an IPv4) is terminated and replaced; `starting`/`stopping`/`locked` servers are left alone.

This closes a deadlock: when a provisioning attempt could not be cleaned up, the server was recorded in state and the fallback stopped. Pending jobs then kept the orchestrator away from the idle-deletion path, so it waited forever on a server that no longer existed. Restarting the process still works as a manual recovery: startup verification reconciles `state.json` with Scaleway and cleans up recorded resources.

### Runner Options

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `run_untagged` | boolean | `true` | If `true`, the runner will accept jobs that don't have any tags. If `false`, the runner will only accept jobs that match its tags. |
| `protected` | boolean | `false` | If `true`, the runner will only run jobs on protected branches. If `false`, the runner will run jobs on all branches. |

### Storage

Scaleway's OS image default root volume is only about 10 GB, which is too small for Docker layer caches and build caches. `volume_size_gb` controls the root volume size; **50 GB or more is recommended** for CI workloads.

`volume_type` selects the storage backend:

- `sbs_volume` (default) - network Block Storage. Works with all current instance ranges. Terminating an instance only *detaches* a `sbs_volume`, so the orchestrator waits until the instance is fully deleted and the volume reports `available`, then deletes it through the Block Storage API. Deletes are retried, and any volume that still cannot be removed is recorded in `config/state.json` and retried on every poll and at startup.
- `l_ssd` - local SSD, only available on Development (DEV1) and first-generation General Purpose (GP1) instance types. It is deleted automatically when the instance is terminated.

`volume_iops` selects the Block Storage performance class for `sbs_volume` roots: `5000` (default) or `15000` IOPS. The Instance API cannot set IOPS at creation time, so the orchestrator applies it through the Block Storage API once the instance is created. 15K requires the instance type to expose at least **3 GiB/s of block bandwidth**; otherwise 5000 IOPS is used. The setting is ignored for `l_ssd`.

### SSH access

If `ssh_public_key` is set, the orchestrator attaches it to the instance using an `AUTHORIZED_KEY` tag, matching how Scaleway injects per-instance keys. Leave it unset to rely solely on account-level keys.

## Debug vs Release

| Feature          | Debug     | Release                          |
| ---------------- | --------- | -------------------------------- |
| Polling interval | 5s        | 30s (from config)                |
| Server deletion  | Immediate | After min. lifetime              |

## Billing

Scaleway CPU Instances are billed **per hour while powered on**, with a minimum of 60 minutes per start/stop period. Storage volumes and reserved IPv4 addresses are billed separately. The orchestrator owns both: it releases the reserved IP and deletes the volumes when the runner is terminated, retrying failures across poll cycles so no billable resource is leaked.

Because of the 60-minute minimum block, terminating an idle instance at `min_lifetime_minutes = 20` costs the same as waiting until 55 minutes. Setting `min_lifetime_minutes = 60` keeps the instance available for the full paid block to absorb follow-up jobs. The orchestrator terminates the instance once no jobs remain and the minimum lifetime has elapsed. Cleanup waits for the termination to complete and for Block Storage volumes to detach before deleting them.

## Logs

- `logs/orchestrator.log` - Detailed logs (daily rotation)
- `logs/runner_usage.csv` - Server usage documentation

### CSV Format

```csv
timestamp,event,server_id,project,pipeline_id,reason,duration_minutes
2026-01-14T10:30:00Z,START,2e0394ea-120c-4a15-ad78-053f844d486c,mygroup/myproject,9876,pipeline_pending,
2026-01-14T11:15:00Z,STOP,2e0394ea-120c-4a15-ad78-053f844d486c,,,all_pipelines_done,45
```

## Migrating from the Hetzner version

- Rewrite `config/config.toml`: replace the `[hetzner]` section with `[scaleway]` (see above).
- Delete any existing `config/state.json`. The old numeric server ID is not compatible; the orchestrator ignores an unreadable state file and starts fresh.
- `config/runner.toml` is unchanged.

## Upgrading from a single-zone setup

A `zone = "..."` configuration keeps working as a one-element list. If you switch to `zones`, keep the previous zone in the list for the first run: `state.json` from older versions has no recorded zone, so the existing runner is found by searching the configured zones. Once found, its zone is saved and later restarts use it directly. Old pending volume IDs are migrated automatically and retried in every configured zone.
