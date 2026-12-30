use crate::paths::*;

use std::error::Error;
use std::fs::File;
use std::io::BufReader;

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, PartialEq, Default)]
pub enum PadFilterType {
    All,
    #[default]
    NoSteamInput,
    OnlySteamInput,
}

fn default_true() -> bool {
    true
}

fn default_websocket_server() -> String {
    "wss://partydeck-remote.pages.dev/websocket".to_string()
}

#[derive(Serialize, Deserialize, Clone)]
pub struct PartyConfig {
    #[serde(default = "default_true")]
    pub gamescope_fix_lowres: bool,
    #[serde(default)]
    pub proton_version: String,
    #[serde(default = "default_true")]
    pub proton_separate_pfxs: bool,
    #[serde(default = "default_true")]
    pub proton_wow64: bool,
    #[serde(default)]
    pub pad_filter_type: PadFilterType,
    #[serde(default)]
    pub allow_multiple_instances_on_same_device: bool,
    #[serde(default = "default_true")]
    pub profile_unique_dirs: bool,
    #[serde(default)]
    pub disable_mount_gamedirs: bool,
    #[serde(default)]
    pub check_for_updates: bool,
    #[serde(default = "default_websocket_server")]
    pub websocket_server: String,
    #[serde(default)]
    pub debug_overlays: bool,
}

impl Default for PartyConfig {
    fn default() -> Self {
        PartyConfig {
            gamescope_fix_lowres: true,
            proton_version: "".to_string(),
            proton_separate_pfxs: true,
            proton_wow64: true,
            pad_filter_type: PadFilterType::NoSteamInput,
            allow_multiple_instances_on_same_device: false,
            profile_unique_dirs: true,
            disable_mount_gamedirs: false,
            check_for_updates: true,
            websocket_server: default_websocket_server(),
            debug_overlays: false,
        }
    }
}

pub fn load_cfg() -> PartyConfig {
    let path = PATH_PARTY.join("settings.json");

    if let Ok(file) = File::open(path) {
        if let Ok(config) = serde_json::from_reader::<_, PartyConfig>(BufReader::new(file)) {
            return config;
        }
    }

    // Return default settings if file doesn't exist or has error
    return PartyConfig::default();
}

pub fn save_cfg(config: &PartyConfig) -> Result<(), Box<dyn Error>> {
    let path = PATH_PARTY.join("settings.json");
    let file = File::create(path)?;
    serde_json::to_writer_pretty(file, config)?;
    Ok(())
}
