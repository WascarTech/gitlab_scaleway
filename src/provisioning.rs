//! Zone fallback provisioning.
//!
//! Reserves an IPv4 in each candidate zone before creating an Instance, so a
//! zone that cannot provide an address is skipped without creating (and
//! billing) an unreachable server.

use anyhow::{bail, Result};
use tracing::{error, info, warn};

use crate::config::ScalewayConfig;
use crate::scaleway::{
    classify_creation_failure, creation_outcome_unknown, server_has_public_ipv4, server_volume_ids,
    CreationFailure, ScalewayClient, ScalewayError, Server,
};
use crate::state::{OrchestratorState, ZonedId};

/// A fully provisioned runner.
pub struct ProvisionedRunner {
    pub zone: String,
    pub server: Server,
    pub ip_ids: Vec<String>,
}

enum AttemptError {
    NextZone(String),
    Abort(anyhow::Error),
}

/// Provisions a runner in the first zone that can provide an address.
pub async fn create_with_fallback(
    client: &ScalewayClient,
    config: &ScalewayConfig,
    runner_name: &str,
    cloud_init: &str,
    state: &mut OrchestratorState,
) -> Result<ProvisionedRunner> {
    crate::config::validate_zones(&config.zones).map_err(|e| anyhow::anyhow!(e))?;
    crate::scaleway::validate_config(config).map_err(|e| anyhow::anyhow!(e))?;

    let mut failures: Vec<(String, String)> = Vec::new();

    for (index, zone) in config.zones.iter().enumerate() {
        info!(
            "Provisioning attempt {}/{} in zone {}",
            index + 1,
            config.zones.len(),
            zone
        );

        match try_zone(client, zone, runner_name, cloud_init, state).await {
            Ok(runner) => {
                info!("Runner will run in zone {}", runner.zone);
                return Ok(runner);
            }
            Err(AttemptError::NextZone(reason)) => {
                warn!("Zone {} unavailable: {}", zone, reason);
                failures.push((zone.clone(), reason));
            }
            Err(AttemptError::Abort(error)) => return Err(error),
        }
    }

    bail!("{}", format_attempt_failures(&failures))
}

/// Formats the per-zone reasons for an all-zones-failed error.
fn format_attempt_failures(failures: &[(String, String)]) -> String {
    let details = failures
        .iter()
        .map(|(zone, reason)| format!("{}: {}", zone, reason))
        .collect::<Vec<_>>()
        .join("; ");
    format!("Could not provision runner in any zone ({})", details)
}

async fn try_zone(
    client: &ScalewayClient,
    zone: &str,
    runner_name: &str,
    cloud_init: &str,
    state: &mut OrchestratorState,
) -> Result<ProvisionedRunner, AttemptError> {
    // Never create a second server while one with the configured name already
    // exists in this zone. This catches a server left by an earlier ambiguous
    // create request before it can become a duplicate.
    match client.find_server_by_name(zone, runner_name).await {
        Ok(Some(existing)) => {
            // A server with our name already lives in this zone, so creating a
            // second one here is refused. That is a reason to skip this zone, not
            // to abandon the whole provisioning: another zone can still host the
            // runner, and refusing the fallback left the pool empty for hours.
            return Err(AttemptError::NextZone(format!(
                "a server named '{}' already exists in this zone (ID: {})",
                runner_name, existing.id
            )));
        }
        Ok(None) => {}
        Err(e) => return Err(AttemptError::Abort(anyhow::Error::new(e))),
    }

    // Reserve the address first: this fails cheaply in a zone without IPv4.
    let ip = match client.create_ip(zone).await {
        Ok(ip) => ip,
        Err(e) => return Err(classify_failure(e)),
    };

    let server = match client
        .create_server_stopped(zone, runner_name, &ip.id)
        .await
    {
        Ok(server) => server,
        Err(e) => {
            // A transport error or a 5xx may still mean the server was created.
            // Re-query before releasing the IP and deciding to move on.
            if creation_outcome_unknown(&e) {
                match client.find_server_by_name(zone, runner_name).await {
                    Ok(Some(existing)) => {
                        warn!(
                            "Server creation in zone {} reported an error but a server exists; \
                             cleaning it up: {}",
                            zone, e
                        );
                        return Err(handle_failed_attempt(
                            client,
                            state,
                            zone,
                            &existing,
                            &ip.id,
                            &format!("creation reported an error but the server exists: {}", e),
                        )
                        .await);
                    }
                    Ok(None) => {}
                    Err(lookup_error) => {
                        state.add_pending_ips(vec![ZonedId {
                            zone: Some(zone.to_string()),
                            id: ip.id.clone(),
                        }]);
                        return Err(AttemptError::Abort(anyhow::anyhow!(
                            "Create server in zone {} failed ({}) and the existence check also \
                             failed ({}); not starting another server",
                            zone,
                            e,
                            lookup_error
                        )));
                    }
                }
            }
            release_ip(client, state, zone, &ip.id).await;
            return Err(classify_failure(e));
        }
    };

    match client.prepare_server(zone, &server, cloud_init).await {
        Ok(server) => {
            if !server_has_public_ipv4(&server) {
                warn!(
                    "Server {} in zone {} has no public IPv4 after power-on",
                    server.id, zone
                );
                return Err(handle_failed_attempt(
                    client,
                    state,
                    zone,
                    &server,
                    &ip.id,
                    "no public IPv4 assigned",
                )
                .await);
            }

            Ok(ProvisionedRunner {
                zone: zone.to_string(),
                server,
                ip_ids: vec![ip.id],
            })
        }
        Err(e) => {
            warn!(
                "Failed to prepare server {} in zone {}: {}",
                server.id, zone, e
            );
            Err(handle_failed_attempt(
                client,
                state,
                zone,
                &server,
                &ip.id,
                &format!("server preparation failed: {}", e),
            )
            .await)
        }
    }
}

/// Cleans up a failed attempt and then hands over to the next zone.
///
/// A cleanup failure must not cancel the fallback. The usual reason an attempt
/// fails after the server exists is a zone without capacity (a 412 out of stock
/// on power-on), which is precisely what trying another zone is for. Refusing to
/// fall back because Scaleway would not delete the unstartable server left the
/// pool with no runner at all until an operator noticed.
///
/// Nothing is lost by moving on: the volumes and the IP are queued for retry in
/// the state, and the server id is logged at error level so a leftover instance
/// can be reaped.
async fn handle_failed_attempt(
    client: &ScalewayClient,
    state: &mut OrchestratorState,
    zone: &str,
    server: &Server,
    ip_id: &str,
    reason: &str,
) -> AttemptError {
    if !cleanup_attempt(client, state, zone, server, ip_id).await {
        error!(
            "Server {} in zone {} could not be cleaned up after a provisioning failure \
             ({}); its volumes and IP are queued for retry, trying the next zone",
            server.id, zone, reason
        );
    }
    AttemptError::NextZone(reason.to_string())
}

/// Terminates the server and releases its volumes and IP.
///
/// Returns false when the server itself could not be deleted. The volumes and the
/// IP are queued for retry in both cases: a server that still exists keeps its
/// volumes attached, so their deletion fails now and succeeds once the server is
/// gone, and losing track of them is what leaks a paid IP for ever.
async fn cleanup_attempt(
    client: &ScalewayClient,
    state: &mut OrchestratorState,
    zone: &str,
    server: &Server,
    ip_id: &str,
) -> bool {
    let mut cleaned = true;
    if let Err(e) = client.terminate_server(zone, &server.id).await {
        error!(
            "Could not terminate server {} in zone {}: {}",
            server.id, zone, e
        );
        cleaned = false;
    }

    let volumes: Vec<ZonedId> = server_volume_ids(server)
        .into_iter()
        .map(|id| ZonedId {
            zone: Some(zone.to_string()),
            id,
        })
        .collect();
    let failed = client.delete_volumes(&volumes).await;
    state.add_pending_volumes(failed);

    let ips = vec![ZonedId {
        zone: Some(zone.to_string()),
        id: ip_id.to_string(),
    }];
    let failed = client.delete_ips(&ips).await;
    state.add_pending_ips(failed);

    cleaned
}

/// Releases the reserved IP of an attempt that never created a server.
async fn release_ip(
    client: &ScalewayClient,
    state: &mut OrchestratorState,
    zone: &str,
    ip_id: &str,
) {
    let ip = ZonedId {
        zone: Some(zone.to_string()),
        id: ip_id.to_string(),
    };
    let failed = client.delete_ips(std::slice::from_ref(&ip)).await;
    state.add_pending_ips(failed);
}

fn classify_failure(error: ScalewayError) -> AttemptError {
    match classify_creation_failure(&error) {
        CreationFailure::NextZone => AttemptError::NextZone(error.to_string()),
        CreationFailure::Abort => AttemptError::Abort(anyhow::Error::new(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_attempt_failures_lists_each_zone() {
        let failures = vec![
            ("fr-par-1".to_string(), "no capacity".to_string()),
            ("fr-par-2".to_string(), "no public IPv4".to_string()),
        ];
        assert_eq!(
            format_attempt_failures(&failures),
            "Could not provision runner in any zone \
             (fr-par-1: no capacity; fr-par-2: no public IPv4)"
        );
    }
}
