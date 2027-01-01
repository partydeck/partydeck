use std::{
    collections::HashMap,
    os::fd::{AsFd, OwnedFd},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        mpsc::{Sender, channel},
    },
    thread::{self, JoinHandle},
    vec::Vec,
};

use anyhow::Context;
use evdev::{Device, InputEvent};
use nix::{
    poll::{PollFd, PollFlags, PollTimeout, poll},
    unistd::dup,
};

use crate::{app::toasts, input::device::{DeviceID, InternalDevice, TargetDevice}};


const INPUT_POLL_TIMEOUT_MS: i32 = 5000;

pub struct InputStateInner {
    pub devices: HashMap<PathBuf, InternalDevice>,
    pub targets: HashMap<DeviceID, TargetDevice>,
}

impl InputStateInner {
    pub fn devices_ordered(&self) -> Vec<(&PathBuf, &InternalDevice)> {
        let mut out = self
            .devices
            .iter()
            .collect::<Vec<(&PathBuf, &InternalDevice)>>();
        out.sort_by(|a, b| a.1.name().cmp(&b.1.name()));
        out
    }

    fn new() -> Self {
        Self {
            devices: HashMap::new(),
            targets: HashMap::new(),
        }
    }

    fn fetch_and_dispatch_events(&mut self, path: PathBuf) -> anyhow::Result<()> {
        let dev = self.devices.get_mut(&path).context("Device missing")?; // Just ignore for now.

        let events = dev
            .device
            .fetch_events()
            .and_then(|i| Ok(i.collect::<Vec<InputEvent>>()))
            .context("Fetching device events")?; // Just ignore for now.

        if events.is_empty() {
            return Ok(());
        }

        if let Some(device_id) = dev.device_id {
            if let Some(target) = self.targets.get_mut(&device_id) {
                for user in target.users.values_mut() {
                    if let Some(cb) = &mut user.1 {
                        cb(events.clone())
                    };
                }
            }
        }

        dev.gui_poll(events);

        Ok(())
    }

    pub fn fix_users(&mut self) {
        let bound_targets = self
            .devices
            .values()
            .filter_map(|dev| dev.device_id)
            .collect::<Vec<DeviceID>>();

        self.targets
            .retain(|_device_id, target| !target.users.is_empty());

        for dev in self.devices.values_mut() {
            if let Some(device_id) = dev.device_id {
                // Demote a device if users disappear.
                if !self.targets.keys().any(|x| *x == device_id) {
                    dev.device_id = None
                }
            }

            if dev.device_id.is_none() {
                // Find someone to promote to this device.
                // loop over targets and find one matching our settings that is not already in bound_targets.contains

                for target in self.targets.iter_mut() {
                    if !bound_targets.contains(target.0) && target.1.target_hash == dev.hash {
                        dev.device_id = Some(*target.0);

                        target.1.users.iter_mut().for_each(|u| {
                            if let Some(cb) = &mut u.1.2 {
                                cb(dev.path.clone(), true);
                            }
                        });
                        break;
                    }
                }
            }

            // Update device grab status here for new devices
            if let Some(device_id) = dev.device_id {
                if let Some(target) = self.targets.get(&device_id) {
                    let _ = if target.grabbed {
                        dev.device.grab()
                    } else {
                        dev.device.ungrab()
                    };
                }
            }
        }

        for target in self.targets.values_mut() {
            let users_holding_grab = target.users.values().any(|g| g.0);
            if users_holding_grab != target.grabbed {
                target.grabbed = users_holding_grab;

                for dev in self.devices.values_mut() {
                    if dev.device_id != Some(target.device_id) {
                        continue;
                    }
                    let _ = if target.grabbed {
                        dev.device.grab()
                    } else {
                        dev.device.ungrab()
                    };
                }

                // Update connected devices
            }
        }
        // Not sure if I should do "grab / regrab logic here, but I think so". We just make fix_users called every time we grab, ungrab, new dev, rm dev, new user, rm user.
    }

    pub fn add_device_obj(&mut self, path: PathBuf, dev: Device) {
        self.add_device_obj_nofix(path, dev);
        self.fix_users();
    }
    pub fn add_device_obj_nofix(&mut self, path: PathBuf, dev: Device) {
        self.devices
            .insert(path.clone(), InternalDevice::new(path, dev));
    }

    pub fn remove_device_obj(&mut self, path: &PathBuf) {
        self.remove_device_obj_nofix(path);
        self.fix_users();
    }
    pub fn remove_device_obj_nofix(&mut self, path: &PathBuf) {
        let dev = self.devices.remove(path);

        if let Some(dev) = dev
            && let Some(dev_id) = dev.device_id
            && let Some(target) = self.targets.get_mut(&dev_id)
        {
            target.users.iter_mut().for_each(|u| {
                if let Some(cb) = &mut u.1.2 {
                    cb(path.clone(), false);
                }
            });
        }
    }
}

pub struct InputState {
    inner: Arc<Mutex<InputStateInner>>,
    shutdown_tx: Sender<()>,
    _thread: JoinHandle<()>,
}

impl InputState {
    pub fn new(toasts: toasts::Toasts) -> anyhow::Result<Self> {
        let inner = Arc::new(Mutex::new(InputStateInner::new()));
        let (shutdown_tx, shutdown_rx) = channel();
        let thread_inner = Arc::clone(&inner);

        let thread = thread::spawn(move || {
            // create udev monitor in thread
            let monitor = udev::MonitorBuilder::new()
                .and_then(|b| b.match_subsystem("input"))
                .and_then(|b| b.listen())
                .unwrap();

            // scan existing devices
            if let Ok(mut guard) = thread_inner.lock() {
                for devpath in evdev::enumerate().collect::<Vec<(PathBuf, Device)>>() {
                    if let Ok(device) = Device::open(&devpath.0) {
                        let _ = device.set_nonblocking(true);
                        guard.add_device_obj_nofix(devpath.0.clone(), device);
                    }
                }
                guard.fix_users();
            }

            // run loop
            loop {
                // check shutdown
                match shutdown_rx.try_recv() {
                    Ok(()) | Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                }

                // non-blocking iterate
                while let Some(event) = monitor.iter().next() {
                    match event.action().and_then(|a| a.to_str()) {
                        Some("add") => {
                            if let Some(devnode) = event.devnode() {
                                if let Ok(device) = Device::open(devnode) {
                                    // Ignore the virtual device we create, just a quick fix, may not be how we should do this.
                                    #[cfg(feature = "remote")]
                                    if device.name()
                                        == Some(
                                            crate::remote::connection::PARTYDECK_REMOTE_DEV_NAME,
                                        )
                                    {
                                        continue;
                                    }

                                    let _ = device.set_nonblocking(true);

                                    toasts.push(
                                        toasts::Severity::Info,
                                        "Device connected",
                                        format!(
                                            "New device: {}",
                                            device.name().unwrap_or("Unnamed")
                                        ),
                                    );

                                    if let Ok(mut guard) = thread_inner.lock() {
                                        guard.add_device_obj(devnode.to_path_buf(), device);
                                    }
                                }
                            }
                        }
                        Some("remove") => {
                            if let Some(devnode) = event.devnode() {
                                if let Ok(mut guard) = thread_inner.lock() {
                                    if let Some(d) = guard.devices.get(&devnode.to_path_buf()) {
                                        toasts.push(
                                            toasts::Severity::Info,
                                            "Device removed",
                                            format!(
                                                "Device: {}",
                                                d.device.name().unwrap_or("Unnamed")
                                            ),
                                        );
                                    }

                                    guard.remove_device_obj(&devnode.to_path_buf());
                                }
                            }
                        }
                        _ => {}
                    }
                }

                // snapshot monitor fd if present
                let monitor_fd = monitor.as_fd();

                let mut fds: Vec<(PathBuf, OwnedFd)> = Vec::new();
                let mut poll_fds: Vec<PollFd> = Vec::new();

                if let Ok(guard) = thread_inner.lock() {
                    // Build FD snapshot
                    for dev in guard.devices.iter() {
                        let fd = dup(dev.1.device.as_fd()).unwrap();
                        fds.push((dev.0.clone(), fd));
                    }

                    // Build poll vector: optional monitor fd first
                    poll_fds.push(PollFd::new(monitor_fd, PollFlags::POLLIN));

                    for &(_, ref fd) in fds.iter() {
                        poll_fds.push(PollFd::new(fd.as_fd(), PollFlags::POLLIN));
                    }

                    // Blocking poll with timeout
                }

                // Poll importantly done without keeping the guard lock so we dont block main thread.
                let _ = poll(
                    &mut poll_fds,
                    PollTimeout::try_from(INPUT_POLL_TIMEOUT_MS as i32).unwrap(),
                )
                .unwrap();

                if let Ok(mut guard) = thread_inner.lock() {
                    // For devices that fired, map index -> path and dispatch
                    for (idx, poll_fd) in poll_fds.iter().enumerate().skip(1) {
                        // Skip monitor FD
                        if let Some(revents) = poll_fd.revents() {
                            if revents.intersects(
                                PollFlags::POLLIN | PollFlags::POLLERR | PollFlags::POLLHUP,
                            ) {
                                // map idx-device_start_idx -> fds index
                                let fds_idx = idx - 1; // Skip monitor FD
                                if let Some((path, _fd)) = fds.get(fds_idx) {
                                    // find device entry by path and dispatch

                                    if guard.fetch_and_dispatch_events(path.clone()).is_err() {
                                        // Todo remove device because it gon :(
                                    }
                                }
                            }
                        }
                    }

                    // TODO REMOVE THIS SHOULD NOT BE NEEDED, LEFT IN CASE I FORGOT SOMEWHERE ELSE.
                    // guard.fix_users();
                }
            }
        });

        Ok(Self {
            inner,
            shutdown_tx,
            _thread: thread,
        })
    }

    pub fn inner(&mut self) -> std::sync::MutexGuard<'_, InputStateInner> {
        self.inner.lock().unwrap()
    }

    pub fn clone_inner(&mut self) -> Arc<Mutex<InputStateInner>> {
        self.inner.clone()
    }
}
impl Drop for InputState {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(());
    }
}
