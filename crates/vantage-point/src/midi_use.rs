use crate::devices::DeviceRegistry;
use crate::roto_setup_sync::Status;
use crate::roto_surface::{RotoSurface, leds_for_pins, ready};
use lnx_client::{
    Client, Endpoint, Hello, Quiesced, SetEnabled,
    protocol::{PROTOCOL_VERSION, Phase},
};
use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

// SDK の個別 timeout は connect future 全体を覆わないため、VP 側にも復帰期限を置く。
const TASK_STOP_TIMEOUT: Duration = Duration::from_secs(12);
const CLIENT_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) struct MidiUseTask {
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<Option<Arc<Client>>>,
    registry: Weak<RwLock<DeviceRegistry>>,
}

impl MidiUseTask {
    pub(crate) async fn shutdown(mut self) {
        self.shutdown.cancel();
        let client = match tokio::time::timeout(TASK_STOP_TIMEOUT, &mut self.task).await {
            Ok(Ok(client)) => client,
            Ok(Err(error)) => {
                tracing::warn!(%error, "lnx task failed during shutdown");
                None
            }
            Err(_) => {
                tracing::warn!("lnx task shutdown timed out; aborting");
                self.task.abort();
                let _ = self.task.await;
                None
            }
        };
        shutdown_connection(&self.registry, client).await;
    }
}

pub(crate) fn start(registry: Weak<RwLock<DeviceRegistry>>) -> MidiUseTask {
    // endpoint.json の場所は再接続のたびに引き直す（lnx-server 再起動・App Group 切替への追従）。
    start_with_resolver(registry, Client::default_endpoint_path)
}

#[cfg(test)]
fn start_with_path(registry: Weak<RwLock<DeviceRegistry>>, path: Option<PathBuf>) -> MidiUseTask {
    start_with_resolver(registry, move || path.clone())
}

fn start_with_resolver(
    registry: Weak<RwLock<DeviceRegistry>>,
    resolve_path: impl Fn() -> Option<PathBuf> + Send + 'static,
) -> MidiUseTask {
    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    let weak = registry.clone();
    let task = tokio::spawn(async move {
        while !stop.is_cancelled() {
            let path = resolve_path();
            let result = run(&weak, path.as_deref(), &stop).await;
            if stop.is_cancelled() {
                return result.ok().flatten();
            }
            let Some(devices) = weak.upgrade() else {
                break;
            };
            {
                let mut state = devices.write().await;
                state.midi_client = None;
                state.midi_error = result.err().map(|e| e.to_string());
                state.apply_midi_snapshot(None).await;
            }
            drop(devices);
            tokio::select! {
                _ = stop.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
        }
        None
    });
    MidiUseTask {
        shutdown,
        task,
        registry,
    }
}

async fn project_needs_you(
    registry: &Weak<RwLock<DeviceRegistry>>,
    surfaces: &mut BTreeMap<String, RotoSurface>,
    statuses: &[Status],
    addresses: &[Option<String>; 8],
) {
    surfaces.retain(|id, _| statuses.iter().any(|s| s.device == *id));
    let Some(devices) = registry.upgrade() else {
        return;
    };
    let lanes = devices.read().await.lane_registry();
    let desired = match lanes {
        Some(lanes) => {
            let lanes = lanes.read().await;
            leds_for_pins(addresses, lanes.values().flatten())
        }
        None => [false; 8],
    };
    for status in statuses {
        let port = devices
            .read()
            .await
            .midi_access
            .read()
            .expect("MIDI access poisoned")
            .outputs_for(&status.device)
            .into_iter()
            .next();
        let surface = surfaces.entry(status.device.clone()).or_default();
        let msgs = surface.reconcile(ready(status) && port.is_some(), desired);
        if let Some(port) = port
            && !msgs.is_empty()
        {
            let msgs: Vec<Vec<u8>> = msgs.iter().map(|m| m.to_vec()).collect();
            devices.read().await.send_output(&port, &msgs).await;
        }
    }
}

async fn run(
    registry: &Weak<RwLock<DeviceRegistry>>,
    path: Option<&std::path::Path>,
    shutdown: &CancellationToken,
) -> anyhow::Result<Option<Arc<Client>>> {
    if shutdown.is_cancelled() {
        return Ok(None);
    }
    let path = path.ok_or_else(|| anyhow::anyhow!("HOME unavailable"))?;
    let endpoint: Endpoint = serde_json::from_slice(&std::fs::read(path)?)?;
    let (client, mut snapshot) = Client::connect(
        &endpoint,
        Hello {
            protocol_version: PROTOCOL_VERSION,
            client_id: "vp".into(),
            display_name: "Vantage Point".into(),
            auth_token: String::new(),
            native_midi: true,
            initial_enabled_profiles: vec![],
        },
    )
    .await?;
    let client = Arc::new(client);
    let mut setups = crate::roto_setup_sync::Sync::new(client.clone(), &vp_paths::vp_state_dir());
    let mut surfaces: BTreeMap<String, RotoSurface> = BTreeMap::new();
    let mut acknowledged = HashSet::new();
    let result: anyhow::Result<()> = async {
        'session: while !shutdown.is_cancelled() {
            let Some(devices) = registry.upgrade() else {
                break;
            };
            {
                let mut state = devices.write().await;
                state.midi_client = Some(client.clone());
                state.midi_error = None;
                state.apply_midi_snapshot(Some(snapshot.clone())).await;
            }
            drop(devices);
            for device in &snapshot.gears {
                if device.state.phase == Phase::Releasing
                    && let Some(lease) = &device.state.lease
                    && lease.session_id == snapshot.session_id
                    && !acknowledged.contains(&lease.token)
                {
                    let request = Quiesced {
                        gear_id: device.state.gear_id.clone(),
                        lease_token: lease.token.clone(),
                    };
                    tokio::select! {
                        _ = shutdown.cancelled() => break 'session,
                        result = client.quiesced(&request) => { result?; }
                    }
                    acknowledged.insert(lease.token.clone());
                }
            }
            let statuses = crate::roto_setup_lnx::statuses(&snapshot);
            setups.tick(&statuses).await;
            project_needs_you(registry, &mut surfaces, &statuses, setups.pin_addresses()).await;
            if let Some(devices) = registry.upgrade() {
                devices.read().await.project_script_leds().await;
            }
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
            snapshot = tokio::select! {
                _ = shutdown.cancelled() => break,
                result = client.snapshot() => result?,
            };
        }
        Ok(())
    }
    .await;
    drop(setups);
    if shutdown.is_cancelled() {
        return Ok(Some(client));
    }
    if let Some(devices) = registry.upgrade() {
        let mut state = devices.write().await;
        state.midi_client = None;
        state.apply_midi_snapshot(None).await;
    }
    match close_with_timeout(client.close()).await {
        Ok(()) => tracing::info!("lnx client closed"),
        Err(error) => tracing::warn!(%error, "lnx client close failed"),
    }
    result.map(|()| None)
}

async fn shutdown_connection(registry: &Weak<RwLock<DeviceRegistry>>, client: Option<Arc<Client>>) {
    let registered = if let Some(devices) = registry.upgrade() {
        let mut state = devices.write().await;
        state.release_fleet().await;
        state.midi_snapshot = None;
        state.midi_client.take()
    } else {
        None
    };
    if let Some(client) = client.or(registered) {
        match close_with_timeout(client.close()).await {
            Ok(()) => tracing::info!("lnx client closed"),
            Err(error) => tracing::warn!(%error, "lnx client close failed during shutdown"),
        }
    }
}

async fn close_with_timeout(
    close: impl std::future::Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<()> {
    tokio::time::timeout(CLIENT_CLOSE_TIMEOUT, close)
        .await
        .map_err(|_| anyhow::anyhow!("lnx client close timed out after 2s"))?
}

pub async fn set_device(
    registry: &Arc<RwLock<DeviceRegistry>>,
    request: SetEnabled,
) -> anyhow::Result<()> {
    let client = {
        let state = registry.read().await;
        state
            .midi_client
            .clone()
            .ok_or_else(|| anyhow::anyhow!("MIDI サービスに接続していません"))?
    };
    client.set_enabled(&request).await?;
    Ok(())
}

#[cfg(test)]
mod tests;
