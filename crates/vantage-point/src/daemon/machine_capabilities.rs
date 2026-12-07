use std::sync::Arc;
use tokio::sync::RwLock;

use crate::capability::{RepoManagerCapability, UpdateCapability};
#[cfg(feature = "midi")]
use crate::devices::DeviceRegistry;

pub struct MachineCapabilities {
    pub repo_manager: Arc<RwLock<RepoManagerCapability>>,

    pub update: Arc<RwLock<UpdateCapability>>,

    #[cfg(feature = "midi")]
    pub devices: Option<Arc<RwLock<DeviceRegistry>>>,
    #[cfg(feature = "midi")]
    pub(crate) midi_task: Option<crate::midi_use::MidiUseTask>,
}

impl MachineCapabilities {
    pub fn new(
        repo_manager: Arc<RwLock<RepoManagerCapability>>,
        update: Arc<RwLock<UpdateCapability>>,
    ) -> Self {
        Self {
            repo_manager,
            update,
            #[cfg(feature = "midi")]
            devices: None,
            #[cfg(feature = "midi")]
            midi_task: None,
        }
    }

    #[cfg(feature = "midi")]
    pub async fn with_devices(
        repo_manager: Arc<RwLock<RepoManagerCapability>>,
        update: Arc<RwLock<UpdateCapability>>,
    ) -> Self {
        // daemon の MIDI で最初に呼ぶ。最初の CoreMIDI client を run loop 付き専用 thread で作らないと、
        // lnx-server が lease ごとに生やす仮想 port が見えない。
        crate::coremidi_notify::start();

        let mut wc = Self::new(repo_manager, update);

        let event_bus = Arc::new(crate::capability::eventbus::EventBus::new());
        let devices = DeviceRegistry::new(event_bus);
        tracing::info!("devices 🧲 registry ready (登録元 = lnx-server の snapshot)");
        let devices = Arc::new(RwLock::new(devices));
        wc.midi_task = Some(crate::midi_use::start(Arc::downgrade(&devices)));
        wc.devices = Some(devices);

        wc
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn daemon_capabilities_new_smoke() {
        let pmc = Arc::new(RwLock::new(RepoManagerCapability::new()));
        let upd = Arc::new(RwLock::new(UpdateCapability::new()));

        let wc = MachineCapabilities::new(pmc, upd);
        let _ = wc.repo_manager.read().await;
        let _ = wc.update.read().await;

        #[cfg(feature = "midi")]
        assert!(
            wc.devices.is_none(),
            "new() では devices は None (with_devices() を使うと Some)"
        );
    }
}
