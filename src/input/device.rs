use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    num::NonZeroU64,
    path::PathBuf,
    sync::atomic::AtomicU64,
    vec::Vec,
};

use anyhow::Context;
use evdev::{AbsoluteAxisCode, Device, EventSummary, InputEvent, InputId, KeyCode};

use crate::{app::PadFilterType, input::state::InputStateInner};


type DeviceHash = u64;

#[derive(Clone, PartialEq, Copy)]
pub enum DeviceType {
    Gamepad,
    Keyboard,
    Mouse,
    Other,
}

#[derive(Clone)]
pub enum PadButton {
    Left,
    Right,
    Up,
    Down,
    ABtn,
    BBtn,
    XBtn,
    YBtn,
    StartBtn,
    SelectBtn,

    AKey,
    RKey,
    XKey,
    ZKey,

    RightClick,
}

// Just using a shared counter because why not
// Starts at 1 to ignore the non-zero issue.
static BOTH_SHARED_ID_COUNTER: AtomicU64 = AtomicU64::new(1);

pub type DeviceID = NonZeroU64;
pub type UserID = u64;

// Maybe merge into compute_device_hash_dev
fn compute_device_hash(unique: String, input_id: InputId, name: String) -> DeviceHash {
    use std::collections::hash_map::DefaultHasher;
    let mut hasher = DefaultHasher::new();
    (unique, input_id, name).hash(&mut hasher);
    hasher.finish()
}

fn compute_device_hash_dev(dev: &Device) -> DeviceHash {
    compute_device_hash(
        dev.unique_name().unwrap_or("UNKNOWN").to_string(),
        dev.input_id(),
        dev.name().unwrap_or("UNKNOWN").to_string(),
    )
}

pub struct DeviceReference {
    pub device_id: DeviceID,
    pub user_id: UserID,

    is_alive: bool,
}

impl DeviceReference {
    pub fn new(state: &mut InputStateInner, dev_path: PathBuf) -> anyhow::Result<Self> {
        let out = Self::new_nofix(state, dev_path);
        state.fix_users();
        out
    }

    pub fn new_nofix(state: &mut InputStateInner, dev_path: PathBuf) -> anyhow::Result<Self> {
        let dev_obj = state
            .devices
            .get(&dev_path)
            .context("Failed to get device")?;

        Ok(Self::new_orphan_nofix(
            state,
            dev_obj.device_id,
            dev_obj.fancyname(),
            dev_obj.hash,
        ))
    }

    pub fn new_orphan_nofix(
        state: &mut InputStateInner,
        device_id: Option<DeviceID>,
        name: String,
        hash: DeviceHash,
    ) -> Self {
        let device_id = device_id.unwrap_or_else(|| {
            NonZeroU64::new(
                BOTH_SHARED_ID_COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
            )
            .unwrap()
        });

        let target = state
            .targets
            .entry(device_id)
            .or_insert_with(|| TargetDevice {
                users: HashMap::new(),
                target_name: name,
                target_hash: hash,
                device_id: device_id,
                grabbed: false,
            });

        let user_id = BOTH_SHARED_ID_COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        target.users.insert(user_id, (false, None, None));

        Self {
            device_id: device_id,
            user_id: user_id,
            is_alive: true,
        }
    }

    pub fn set_input_callback(
        &mut self,
        state: &mut InputStateInner,
        callback: Option<Box<dyn FnMut(Vec<InputEvent>) + Send>>,
    ) {
        let Some(tar) = state.targets.get_mut(&self.device_id) else {
            return;
        };
        let Some(user) = tar.users.get_mut(&self.user_id) else {
            return;
        };

        user.1 = callback;
    }

    pub fn set_dev_change_callback(
        &mut self,
        state: &mut InputStateInner,
        callback: Option<Box<dyn FnMut(PathBuf, bool) + Send>>,
    ) {
        let Some(tar) = state.targets.get_mut(&self.device_id) else {
            return;
        };
        let Some(user) = tar.users.get_mut(&self.user_id) else {
            return;
        };

        user.2 = callback;
    }

    pub fn set_grabbed(&mut self, state: &mut InputStateInner, grabbed: bool) {
        self.set_grabbed_nofix(state, grabbed);
        state.fix_users();
    }

    pub fn set_grabbed_nofix(&mut self, state: &mut InputStateInner, grabbed: bool) {
        let Some(tar) = state.targets.get_mut(&self.device_id) else {
            return;
        };
        let Some(user) = tar.users.get_mut(&self.user_id) else {
            return;
        };

        user.0 = grabbed;
    }

    pub fn pre_drop(&mut self, state: &mut InputStateInner) {
        self.pre_drop_nofix(state);
        state.fix_users();
    }

    pub fn pre_drop_nofix(&mut self, state: &mut InputStateInner) {
        state
            .targets
            .get_mut(&self.device_id)
            .and_then(|target| target.users.remove(&self.user_id));

        self.is_alive = false;
    }
}

impl Drop for DeviceReference {
    fn drop(&mut self) {
        // TODO figure out a better way to do this while not causing a locking issue.
        // Maybe keep a copy of the ARC so we *can* drop properly, and log this before we maybe hang due to lock contention?
        // Maybe check if the lock is held, and if so, panic instead of hanging?
        if self.is_alive {
            eprintln!(
                "Attempt to drop DeviceReference before calling pre_drop! May be caused by shutdown."
            );
        }
    }
}

pub struct InternalDevice {
    pub hash: DeviceHash,
    pub device_id: Option<DeviceID>,

    pub path: PathBuf,
    pub device: Device,

    has_button_held: bool,
    latest_gui_pad: Option<PadButton>,
}

impl InternalDevice {
    pub(crate) fn new(path: PathBuf, dev: Device) -> Self {
        let hash = compute_device_hash_dev(&dev);
        Self {
            hash,
            device_id: None,
            path,
            device: dev,
            has_button_held: false,
            latest_gui_pad: None,
        }
    }

    pub fn name(&self) -> String {
        self.device.name().unwrap_or_else(|| "").to_string()
    }

    pub fn device_type(&self) -> DeviceType {
        let device_type = match self.device.supported_keys() {
            Some(keys) => {
                if keys.contains(KeyCode::BTN_SOUTH) {
                    DeviceType::Gamepad
                } else if keys.contains(KeyCode::BTN_LEFT) {
                    DeviceType::Mouse
                } else if keys.contains(KeyCode::KEY_SPACE) {
                    DeviceType::Keyboard
                } else {
                    DeviceType::Other
                }
            }
            None => DeviceType::Other,
        };
        device_type
    }

    pub fn emoji(&self) -> String {
        match self.device_type() {
            DeviceType::Gamepad => "🎮",
            DeviceType::Keyboard => "🖮",
            DeviceType::Mouse => "🖱",
            DeviceType::Other => "",
        }
        .to_string()
    }

    pub fn fancyname(&self) -> String {
        let name = self.name();
        let name_str = name.as_str();

        match self.device.input_id().vendor() {
            0x045e => "Xbox Controller",
            0x054c => "PS Controller",
            0x057e => "NT Pro Controller",
            0x28de => "Steam Input",
            _ => name_str,
        }
        .to_string()
    }

    pub fn path(&self) -> &str {
        self.path.to_str().unwrap_or_default()
    }

    pub fn label(&self) -> String {
        let emoji = self.emoji();
        let fancyname = self.fancyname();
        let path_id = self.path().trim_start_matches("/dev/input/event");
        format!("{} {} ({})", emoji, fancyname, path_id)
    }

    pub fn enabled(&self, filter: &PadFilterType) -> bool {
        let vendor = self.device.input_id().vendor();
        match filter {
            PadFilterType::All => true,
            PadFilterType::NoSteamInput => vendor != 0x28de,
            PadFilterType::OnlySteamInput => vendor == 0x28de,
        }
    }

    pub fn gui_poll(&mut self, events: Vec<InputEvent>) {
        let mut btn: Option<PadButton> = None;

        for event in events {
            let summary = event.destructure();

            match summary {
                EventSummary::Key(_, _, 1) => {
                    self.has_button_held = true;
                }
                EventSummary::Key(_, _, 0) => {
                    self.has_button_held = false;
                }
                _ => {}
            }

            btn = match summary {
                EventSummary::Key(_, KeyCode::BTN_SOUTH, 1) => Some(PadButton::ABtn),
                EventSummary::Key(_, KeyCode::BTN_EAST, 1) => Some(PadButton::BBtn),
                EventSummary::Key(_, KeyCode::BTN_NORTH, 1) => Some(PadButton::YBtn),
                EventSummary::Key(_, KeyCode::BTN_WEST, 1) => Some(PadButton::XBtn),
                EventSummary::Key(_, KeyCode::BTN_START, 1) => Some(PadButton::StartBtn),
                EventSummary::Key(_, KeyCode::BTN_SELECT, 1) => Some(PadButton::SelectBtn),
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_HAT0X, -1) => {
                    Some(PadButton::Left)
                }
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_HAT0X, 1) => {
                    Some(PadButton::Right)
                }
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_HAT0Y, -1) => {
                    Some(PadButton::Up)
                }
                EventSummary::AbsoluteAxis(_, AbsoluteAxisCode::ABS_HAT0Y, 1) => {
                    Some(PadButton::Down)
                }
                //keyboard
                EventSummary::Key(_, KeyCode::KEY_A, 1) => Some(PadButton::AKey),
                EventSummary::Key(_, KeyCode::KEY_R, 1) => Some(PadButton::RKey),
                EventSummary::Key(_, KeyCode::KEY_X, 1) => Some(PadButton::XKey),
                EventSummary::Key(_, KeyCode::KEY_Z, 1) => Some(PadButton::ZKey),
                //mouse
                EventSummary::Key(_, KeyCode::BTN_RIGHT, 1) => Some(PadButton::RightClick),
                _ => btn,
            };
        }

        self.latest_gui_pad = btn;
    }

    pub fn has_button_held(&self) -> bool {
        return self.has_button_held;
    }

    pub fn latest_gui_pad(&self) -> Option<PadButton> {
        return self.latest_gui_pad.clone();
    }
}

pub struct TargetDevice {
    // Bool of grabbed, then input events we have to handle
    pub users: HashMap<
        UserID,
        (
            bool,
            Option<Box<dyn FnMut(Vec<InputEvent>) + Send>>,
            Option<Box<dyn FnMut(PathBuf, bool) + Send>>,
        ),
    >,

    pub target_name: String, // Only used for display
    pub target_hash: DeviceHash,

    pub device_id: DeviceID,

    pub(crate) grabbed: bool, // Last status
}

