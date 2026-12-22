pub mod bokka_acp;
pub mod bokka_acp_mcp;
pub mod bokka_acp_profiles;
pub mod capability;
pub mod cli;
pub mod commands;
pub mod config;
pub mod creo;
pub mod daemon;
pub mod db;
#[cfg(feature = "midi")]
pub mod devices;
#[cfg(feature = "midi")]
mod roto_midi;
#[cfg(feature = "midi")]
mod roto_setup;
#[cfg(feature = "midi")]
mod roto_setup_files;
#[cfg(feature = "midi")]
mod roto_setup_lnx;
#[cfg(feature = "midi")]
mod roto_setup_state;
#[cfg(feature = "midi")]
mod roto_setup_sync;
#[cfg(feature = "midi")]
mod roto_surface;
#[cfg(feature = "midi")]
pub use lnx_gear::gear_input;
#[cfg(feature = "midi")]
pub use lnx_gear::gear_profile;
pub mod conversation;
#[cfg(feature = "midi")]
pub mod coremidi_notify;
pub mod discovery;
pub mod flow;
pub mod host;
pub mod lane;
pub mod mcp;
pub mod observation;
pub mod panic_hook;
pub mod platform;
pub mod protocol;
pub mod repo;
pub mod repos_file;
pub mod resolve;
pub mod settings_file;
mod world;
#[cfg(feature = "midi")]
pub use lnx_gear::roto_palette;
pub mod daemon_client;
pub mod node;
pub mod screenshot;
pub mod spawn_env;
pub mod terminal;
#[cfg(test)]
pub(crate) mod test_env;
pub mod trace_log;
pub mod usage;

#[cfg(feature = "midi")]
mod midi_access;
#[cfg(feature = "midi")]
pub mod midi_use;
#[cfg(feature = "midi")]
pub mod nanokontrol_sysex;
