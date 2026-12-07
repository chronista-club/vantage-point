pub mod conn;
pub mod control;
pub mod health_probe;
pub mod launcher;
pub mod pollers;
pub mod restart;
pub mod subscriptions;
pub mod wire;

pub use control::DaemonControl;
pub use health_probe::HealthProbe;

pub fn default_daemon_port() -> u16 {
    vp_paths::default_daemon_port()
}
