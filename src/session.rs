use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::{Arc, Mutex, RwLock};

use eframe::egui::{self, Color32};
use evdev::InputEvent;
use winit::monitor::MonitorHandle;

use crate::app::PartyConfig;
use crate::audio_video::egl::EglApi;
use crate::audio_video::gamescope::{GamescopeWaylandState, InstanceStreamView};
use crate::audio_video::helper_egui::EguiHelperSender;
use crate::audio_video::pipewire::{
    PipewireCommand, PipewireID, PipewireInstance, PipewireVideoStream,
};
use crate::handler::Handler;
use crate::input::{DeviceRefrence, InputStateInner};
use crate::launch::launch_game_data;
use crate::layout::{Layout, WindowPosition};
use crate::profiles::next_temp_name;
use crate::unshare::RemoteNamespace;
use crate::util::next_instance_color;
use pipewire as pw;

use std::time::{Duration, Instant};

#[derive(PartialEq)]
pub enum InstanceAction {
    None,
    Edit(InstanceId),
    Remove(InstanceId),
    Swap(InstanceId, InstanceId),
}

pub enum InstanceInputEvt {
    RemoveDev(String),
    AddDev(String),
    InputEvt(InputEvent),
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct InstanceLaunchIndex {
    pub display_idx: DisplayLaunchIndex,
    pub instance_idx: usize,
    pub display_instance_count: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct InstanceId(pub u64);

pub struct InstanceLaunched {
    pub handler: Handler,
    pub party_conf: PartyConfig,
    pub index: InstanceLaunchIndex,

    pub last_error_dont_retry: Option<InstanceLaunchedStatus>,

    pub start_instant: Instant, // Time to wait for to start gamescope. (any time past this we are running)
    pub refresh_rate: u32,
    pub gamescope_proc: Option<(RemoteNamespace, OwnedFd, Instant)>,
    pub stream_view: Option<InstanceStreamView>,

    pub input_handler: Arc<Mutex<InputStateInner>>,

    pub egl: Arc<EglApi>,
    pub pw_sender: pw::channel::Sender<PipewireCommand>,
    pub pw_streams: Arc<RwLock<HashMap<PipewireID, Arc<RwLock<PipewireVideoStream>>>>>,
    pub egui_helper_cmd: EguiHelperSender,

    pub ctx: egui::Context,
    pub viewport_id: egui::ViewportId,

    pub starting_position: WindowPosition,

    pub input_events: Arc<Mutex<Vec<InstanceInputEvt>>>,

    pub preview_frame: Option<(std::time::Instant, String)>,
}

#[derive(PartialEq, Clone)]
pub enum InstanceLaunchedStatus {
    NotStarted,
    StartTimeout(u64),
    WaitingFD,
    Ready,
    Failed,
    Exited,
}

impl std::fmt::Display for InstanceLaunchedStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let status_str = match self {
            Self::NotStarted => "Not started properly",
            Self::StartTimeout(timeout) => &format!("Waiting {}s...", timeout),
            Self::WaitingFD => "Waiting for gamescope to respond",
            Self::Failed => "Failed to start",
            Self::Exited => "Exited",

            Self::Ready => "Ready waiting for frames!",
        };
        write!(f, "{}", status_str)
    }
}

pub struct Instance {
    pub id: InstanceId,
    pub devices: Vec<DeviceRefrence>,
    pub profname: String,
    pub audio_device: Option<String>,
    pub color: Color32,
    pub custom_launch_arg: String,

    pub launch_data: Option<InstanceLaunched>,
}

// Fn is_alive (used to prevent rendering in layout, but without removing form display vec)
use nix::ioctl_read_bad;
use nix::libc::FIONREAD;
use std::os::unix::io::RawFd;
ioctl_read_bad!(fionread, FIONREAD, nix::libc::c_int);
fn bytes_available(fd: RawFd) -> nix::Result<i32> {
    let mut n: nix::libc::c_int = 0;
    unsafe {
        fionread(fd, &mut n)?;
    }
    Ok(n)
}

impl Instance {
    pub fn edit_ui(&mut self, ui: &mut egui::Ui, tile_rect: egui::Rect) -> InstanceAction {
        let mut action: InstanceAction = InstanceAction::None;
        ui.scope_builder(
            egui::UiBuilder::new()
                .id_salt(self.id)
                .max_rect(tile_rect)
                .sense(egui::Sense::hover())
                .layout(egui::Layout::top_down(egui::Align::LEFT)),
            |ui| {
                let frame = egui::Frame::default()
                    .corner_radius(2)
                    .stroke(egui::Stroke::new(2.0, Color32::GRAY));

                let dropped_payload = ui.dnd_drop_zone::<InstanceId, ()>(frame, |ui| {
                    let dnd_id = ui.make_persistent_id("setup_instance");

                    dnd_drag_source(ui, dnd_id, self.id, |ui| {
                        egui::Frame::NONE
                            .fill(Color32::from_gray(20))
                            .corner_radius(2)
                            .stroke(egui::Stroke::new(2.0, self.color))
                            .show(ui, |ui| {
                                // Reserve the frame's content rect, then put the
                                // row in a clipped child that does not feed its
                                // overflow back into the frame's layout.
                                let content_size = ui.available_size();
                                let (content_rect, _) =
                                    ui.allocate_exact_size(content_size, egui::Sense::hover());

                                let mut content_ui = ui.new_child(
                                    egui::UiBuilder::new()
                                        .max_rect(content_rect)
                                        .layout(egui::Layout::top_down(egui::Align::LEFT)),
                                );
                                content_ui.shrink_clip_rect(content_rect);

                                content_ui.horizontal(|ui| {
                                    ui.style_mut().spacing.item_spacing.x = 3.0;

                                    let move_handle = ui.button("\u{01F5D7}").on_hover_text("Move");
                                    ui.interact(move_handle.rect, dnd_id, egui::Sense::drag())
                                        .on_hover_cursor(egui::CursorIcon::Grab);

                                    if ui.button("\u{01F5D1}").on_hover_text("Remove").clicked() {
                                        action = InstanceAction::Remove(self.id);
                                    }

                                    if ui.button("✏").on_hover_text("Edit").clicked() {
                                        action = InstanceAction::Edit(self.id);
                                    }

                                    ui.add(egui::Label::new(self.profname.clone()).truncate());
                                });
                            });
                    });
                });

                if let Some(dropped) = dropped_payload.1 {
                    if *dropped != self.id {
                        action = InstanceAction::Swap(*dropped, self.id);
                    }
                }
            },
        );

        action
    }

    pub fn start_instance(
        &mut self,
        next_timeout: &mut Instant,
        instance_index: InstanceLaunchIndex,
        upper_launch_data: &DisplayLaunched,
        position: WindowPosition,
        input_handler: Arc<Mutex<InputStateInner>>,
        handler: Handler,
        party_conf: PartyConfig,
    ) {
        if self.launch_data.is_some() {
            return;
        }

        if let Some(delay) = handler.pause_between_starts {
            *next_timeout += Duration::from_secs_f64(delay);
        }

        self.launch_data = Some(InstanceLaunched {
            handler,
            party_conf,
            index: instance_index,

            last_error_dont_retry: None,
            start_instant: next_timeout.clone(),
            refresh_rate: upper_launch_data.refresh_rate,
            gamescope_proc: None,

            input_handler,

            egl: upper_launch_data.egl.clone(),
            pw_sender: upper_launch_data.pw_sender.clone(),
            pw_streams: upper_launch_data.pw_streams.clone(),
            egui_helper_cmd: upper_launch_data.egui_helper_cmd.clone(),
            
            ctx: upper_launch_data.ctx.clone(),
            viewport_id: upper_launch_data.viewport_id.clone(),
            stream_view: None,

            starting_position: position,

            input_events: Arc::new(Mutex::new(Vec::new())),

            preview_frame: None,
        });
    }

    pub fn running_ui(&mut self, ui: &mut egui::Ui, tile_rect: egui::Rect, display_sizing: MonitorSizeOptions) {
        ui.scope_builder(
            egui::UiBuilder::new()
                .id_salt(self.id)
                .max_rect(tile_rect)
                .sense(egui::Sense::hover())
                .layout(egui::Layout::top_down(egui::Align::LEFT)),
            |ui| {
                ui.set_width(tile_rect.width());
                ui.set_height(tile_rect.height());

                let update_response = self.post_launch_update();
                if update_response != InstanceLaunchedStatus::Ready {
                    if matches!(
                        update_response,
                        InstanceLaunchedStatus::StartTimeout(_) | InstanceLaunchedStatus::WaitingFD
                    ) {
                        ui.request_repaint_after_secs(0.1);
                    }

                    ui.centered_and_justified(|ui| ui.label(update_response.to_string()));
                    return;
                }

                if let Some(instance) = &mut self.launch_data
                    && let Some(stream_view) = &mut instance.stream_view
                {
                    let _ = stream_view
                        .ui(
                            ui,
                            egui::Vec2::new(ui.available_width(), ui.available_height()),
                            matches!(display_sizing, MonitorSizeOptions::Dynamic)
                        )
                        .inspect_err(|e| eprintln!("Ignoring error: {e}"));
                }
            },
        );
    }

    pub fn post_launch_update(&mut self) -> InstanceLaunchedStatus {
        let now = Instant::now();

        let Some(ref mut launch_data) = self.launch_data else {
            return InstanceLaunchedStatus::NotStarted;
        };

        if let Some(ref last_err) = launch_data.last_error_dont_retry {
            launch_data.stream_view = None; // Triggers drop of the view, so we dont keep getting callbacks.
            return last_err.clone();
        }

        if launch_data.start_instant > now {
            return InstanceLaunchedStatus::StartTimeout(
                (launch_data.start_instant - now).as_secs(),
            );
        }

        if launch_data.gamescope_proc.is_none() {
            if let Err(launch_fail_msg) = self.launch_game(now) {
                eprintln!("Gamescope launch failed: {:?}", launch_fail_msg);
                let Some(ref mut launch_data) = self.launch_data else {
                    return InstanceLaunchedStatus::NotStarted;
                };
                launch_data.last_error_dont_retry = Some(InstanceLaunchedStatus::Failed);
                return InstanceLaunchedStatus::Failed;
            }
        }

        // Todo fix this I dont want to attempt to unwrap multiple times if possible, but self.launch_game borrows :|
        let Some(ref mut launch_data) = self.launch_data else {
            return InstanceLaunchedStatus::NotStarted;
        };

        let Some(ref mut launch_proc) = launch_data.gamescope_proc else {
            return InstanceLaunchedStatus::Failed;
        };

        if !matches!(launch_proc.0.child_pidfd.try_wait(), Ok(None)) {
            launch_data.last_error_dont_retry = Some(InstanceLaunchedStatus::Exited);

            if let Ok(mut input_handler) = launch_data.input_handler.lock() {
                for ele in &mut self.devices {
                    ele.set_grabbed(&mut input_handler, false);
                }
            }

            return InstanceLaunchedStatus::Exited;
        }

        if launch_data.stream_view.is_none() {
            if now > launch_proc.2 {
                eprintln!("Timeout waiting failed :(");
                launch_data.last_error_dont_retry = Some(InstanceLaunchedStatus::Failed);
                return InstanceLaunchedStatus::Failed;
            }

            let Ok(bytes_avalib) = bytes_available(launch_proc.1.as_raw_fd()) else {
                eprintln!("Byte length failed to request..?");
                launch_data.last_error_dont_retry = Some(InstanceLaunchedStatus::Failed);
                return InstanceLaunchedStatus::Failed;
            };

            if bytes_avalib <= 0 {
                return InstanceLaunchedStatus::WaitingFD;
            }

            let Ok(fd) = launch_proc.1.try_clone() else {
                eprintln!("Failed to clone launch proc fd for reading.");
                launch_data.last_error_dont_retry = Some(InstanceLaunchedStatus::Failed);
                return InstanceLaunchedStatus::Failed;
            };

            let mut file = File::from(fd);
            let mut temp_buf_vec = vec![0; bytes_avalib as usize];
            let buf = temp_buf_vec.as_mut_slice();
            if let Some(file_read_failed) = file.read_exact(buf).err() {
                eprintln!("Gamescope file read failed: {}", file_read_failed);
                launch_data.last_error_dont_retry = Some(InstanceLaunchedStatus::Failed);
                return InstanceLaunchedStatus::Failed;
            }

            let readyfd_str_buf = String::from_utf8_lossy(buf);

            let split_readyfd_buf = readyfd_str_buf.split_whitespace().collect::<Vec<_>>();

            let Some(wl_display) = split_readyfd_buf.get(1) else {
                eprintln!("Gamescope FD invlid response");
                launch_data.last_error_dont_retry = Some(InstanceLaunchedStatus::Failed);
                return InstanceLaunchedStatus::Failed;
            };

            let Ok(xdg_runtime_dir) = std::env::var("XDG_RUNTIME_DIR") else {
                launch_data.last_error_dont_retry = Some(InstanceLaunchedStatus::Failed);
                return InstanceLaunchedStatus::Failed;
            }; // Follow as I think gamescope does.
            let wayland_socket_path = std::path::PathBuf::from(xdg_runtime_dir).join(wl_display);

            let Ok(wayland_state) = GamescopeWaylandState::new(&wayland_socket_path)
                .inspect_err(|e| {
                    eprintln!("Failed to connect to wayland server ({wayland_socket_path:#?}): {e}")
                })
            else {
                launch_data.last_error_dont_retry = Some(InstanceLaunchedStatus::Failed);
                return InstanceLaunchedStatus::Failed;
            };

            let Ok(stream_view) = InstanceStreamView::new(
                &launch_data.egl.clone(),
                wayland_state,
                launch_data.pw_sender.clone(),
                launch_data.pw_streams.clone(),
                launch_data.egui_helper_cmd.clone(),
                launch_data.viewport_id,
            )
            .inspect_err(|e| eprintln!("Failed to start instance view: {e}")) else {
                launch_data.last_error_dont_retry = Some(InstanceLaunchedStatus::Failed);
                return InstanceLaunchedStatus::Failed;
            };

            launch_data.stream_view = Some(stream_view);
        }

        for evt in launch_data.input_events.lock().unwrap().drain(..) {
            match evt {
                InstanceInputEvt::RemoveDev(path) => {
                    if launch_proc.0.unbind_device(path.to_string()).is_err() {
                        launch_data.last_error_dont_retry = Some(InstanceLaunchedStatus::Failed);
                        return InstanceLaunchedStatus::Failed;
                    }
                }
                InstanceInputEvt::AddDev(path) => {
                    if launch_proc.0.bind_device(path.to_string()).is_err() {
                        launch_data.last_error_dont_retry = Some(InstanceLaunchedStatus::Failed);
                        return InstanceLaunchedStatus::Failed;
                    }
                }
                InstanceInputEvt::InputEvt(input_event) => {
                    let Some(ref mut stream) = launch_data.stream_view else {
                        continue;
                    };
                    if stream
                        .inject_input(input_event)
                        .inspect_err(|e| eprintln!("Failed to send input evt: {e}"))
                        .is_err()
                    {
                        launch_data.last_error_dont_retry = Some(InstanceLaunchedStatus::Failed);
                        return InstanceLaunchedStatus::Failed;
                    }
                }
            }
        }

        InstanceLaunchedStatus::Ready
    }

    pub fn launch_game(&mut self, now: Instant) -> anyhow::Result<()> {
        launch_game_data(self, now)
    }

    pub fn is_alive_or_starting(&mut self) -> bool {
        let Some(ref mut ld) = self.launch_data else {
            return true;
        };
        let is_alive = ld.last_error_dont_retry.is_none();
        if !is_alive {
            ld.stream_view = None;
        }

        is_alive
    }

    pub fn kill_game(&mut self) {
        let Some(ref mut ld) = self.launch_data else {
            return;
        };
        ld.last_error_dont_retry = Some(InstanceLaunchedStatus::Exited);

        let Some(ref mut prgm) = ld.gamescope_proc else {
            return;
        };
        let _ = prgm.0.child_pidfd.signal(nix::sys::signal::Signal::SIGKILL);

        ld.stream_view = None;
    }
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct DisplayLaunchIndex {
    pub display_idx: usize,
    pub total_number_of_instances: usize,
    pub total_number_of_displays: usize,
    pub total_instances_launched_before: usize,
}

pub struct DisplayLaunched {
    pub egl: Arc<EglApi>,
    pub pw_sender: pw::channel::Sender<PipewireCommand>,
    pub pw_streams: Arc<RwLock<HashMap<PipewireID, Arc<RwLock<PipewireVideoStream>>>>>,
    pub egui_helper_cmd: EguiHelperSender,
    pub ctx: egui::Context,
    pub viewport_id: egui::ViewportId,
    pub refresh_rate: u32,
    pub index: DisplayLaunchIndex,
}


#[derive(PartialEq, Clone)]
pub enum MonitorSelection {
    Native(usize),
    Windowed,
}
impl Default for MonitorSelection {
    fn default() -> Self {
        Self::Native(0)
    }
}

#[derive(Default, PartialEq, Clone)]
pub enum MonitorSizeOptions {
    #[default]
    Monitor,
    Override(MonitorSize),
    Dynamic, // Use egui frame size, updating gamescope on our resize. (we use MoniorSize here for sizing.)
}

#[derive(PartialEq, Clone)]
pub struct MonitorSize {
    pub width: u32,
    pub height: u32,
}
impl Default for MonitorSize {
    fn default() -> Self {
        Self { width: 1920, height: 1080 }
    }
}

pub struct Display {
    pub monitor_type: MonitorSelection,
    pub monitor_size: MonitorSizeOptions,
    pub monitor_refresh_rate: u32,
    pub layout: Layout,
    pub instances: Vec<Instance>,

    pub launch_data: Option<DisplayLaunched>, // If this is not none, will run all of the container_ui
}
impl Default for Display {
    fn default() -> Self {
        Self { 
            monitor_type: Default::default(), 
            monitor_size: Default::default(), 
            monitor_refresh_rate: 60, 
            layout: Default::default(), 
            instances: Default::default(), 
            launch_data: Default::default() 
        }
    }
}

impl Display {
    pub fn get_edit_monitor_size(&self, monitors: &Vec<MonitorHandle>) -> MonitorSize {
        match &self.monitor_size {
            MonitorSizeOptions::Monitor | MonitorSizeOptions::Dynamic => {
                match self.monitor_type {
                    MonitorSelection::Native(mon_idx) => {
                        monitors.get(mon_idx).map(|mon| {
                            MonitorSize {
                                height: mon.size().height,
                                width: mon.size().width,
                            }
                        }).unwrap_or_default()
                    },
                    MonitorSelection::Windowed => MonitorSize::default(),
                }
            },
            MonitorSizeOptions::Override(size) => size.clone(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.instances.is_empty()
    }

    pub fn window_positions(&self, width: u32, height: u32) -> Vec<WindowPosition> {
        self.layout.windows(self.instances.len(), width, height)
    }

    pub fn editor_ui(
        &mut self,
        ui: &mut egui::Ui,
        egui_width: f32,
        egui_height: f32,
        target_res: MonitorSize,
    ) -> InstanceAction {
        let top_left_cursor = ui.cursor().left_top().to_vec2();
        let layout = self.window_positions(target_res.width, target_res.height);
        let mut action: InstanceAction = InstanceAction::None;
        for (instance_idx, window) in layout.iter().enumerate() {
            let instance = &mut self.instances[instance_idx];
            let tile_rect = egui::Rect::from_min_size(
                egui::pos2(
                    window.x as f32 * egui_width / target_res.width as f32,
                    window.y as f32 * egui_height / target_res.height as f32,
                ) + top_left_cursor,
                egui::vec2(
                    window.w as f32 * egui_width / target_res.width as f32,
                    window.h as f32 * egui_height / target_res.height as f32,
                ),
            );

            let new_action = instance.edit_ui(ui, tile_rect);
            if action == InstanceAction::None {
                action = new_action;
            }
        }

        action
    }

    pub fn start_display(
        &mut self,
        ui: &mut egui::Ui,
        next_timeout: &mut Instant,
        viewport_id: egui::ViewportId,
        display_index: DisplayLaunchIndex,
        egl: Arc<EglApi>,
        pw: &PipewireInstance,
        egui_helper_cmd: EguiHelperSender,
        mon_size: MonitorSize,
        input_handler: Arc<Mutex<InputStateInner>>,
        handler: Handler,
        party_conf: PartyConfig,
    ) {
        let new_launch_data = DisplayLaunched {
            egl: egl,
            pw_sender: pw.channel.clone(),
            pw_streams: pw.video_streams.clone(),
            egui_helper_cmd: egui_helper_cmd.clone(),
            ctx: ui.ctx().clone(),
            viewport_id,
            refresh_rate: self.monitor_refresh_rate,
            index: display_index.clone(),
        };

        let layout = self.window_positions(mon_size.width, mon_size.height);

        let display_instance_count = self.instances.len();

        self.instances
            .iter_mut().enumerate()
            .zip(layout)
            .for_each(|((inst_index, inst), position)| {
                inst.start_instance(
                    next_timeout,
                    InstanceLaunchIndex { // Todo, I dont like how this is passed.
                        display_idx: display_index.clone(),
                        instance_idx: inst_index,
                        display_instance_count,
                    },
                    &new_launch_data,
                    position,
                    input_handler.clone(),
                    handler.clone(),
                    party_conf.clone(),
                )
            });

        self.launch_data = Some(new_launch_data);

    }

    pub fn display_ui(&mut self, ui: &mut egui::Ui) {
        let height = ui.available_height();
        let width = ui.available_width();
        let pixels_scale = ui.pixels_per_point();
        let target_res = (
            (width * pixels_scale) as u32,
            (height * pixels_scale) as u32,
        );
        let top_left_cursor = ui.cursor().left_top().to_vec2();
        let layout = self.window_positions(target_res.0, target_res.1);

        for (instance_idx, window) in layout.iter().enumerate() {
            let instance = &mut self.instances[instance_idx];
            let tile_rect = egui::Rect::from_min_size(
                egui::pos2(
                    window.x as f32 * width / target_res.0 as f32,
                    window.y as f32 * height / target_res.1 as f32,
                ) + top_left_cursor,
                egui::vec2(
                    window.w as f32 * width / target_res.0 as f32,
                    window.h as f32 * height / target_res.1 as f32,
                ),
            );

            instance.running_ui(ui, tile_rect, self.monitor_size.clone());
        }
    }

    pub fn is_alive(&mut self) -> bool {
        self.instances.iter_mut().any(|i| i.is_alive_or_starting())
    }
}

pub struct Session {
    pub displays: Vec<Display>,
    pub selected: usize,
    next_instance_id: u64,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            displays: vec![Display::default()],
            selected: 0,
            next_instance_id: 0,
        }
    }
}

impl Session {
    fn all_instances(&self) -> impl Iterator<Item = &Instance> {
        self.displays.iter().flat_map(|display| &display.instances)
    }

    fn all_instances_mut(&mut self) -> impl Iterator<Item = &mut Instance> {
        self.displays
            .iter_mut()
            .flat_map(|display| &mut display.instances)
    }

    pub fn instance_mut_by_id(&mut self, id: InstanceId) -> Option<&mut Instance> {
        self.all_instances_mut().find(|instance| instance.id == id)
    }

    pub fn selected_display(&mut self) -> &mut Display {
        &mut self.displays[self.selected]
    }

    pub fn selected_display_mut(&mut self) -> &mut Display {
        &mut self.displays[self.selected]
    }

    pub fn add_instance(&mut self) -> InstanceId {
        let profname = next_temp_name(&self.used_profile_names(None));
        let id = InstanceId(self.next_instance_id);
        self.next_instance_id += 1;
        let display = self.selected_display_mut();
        let used: Vec<Color32> = display
            .instances
            .iter()
            .map(|instance| instance.color)
            .collect();
        let color = next_instance_color(&used);
        display.instances.push(Instance {
            id,
            devices: Vec::new(),
            audio_device: None,
            profname,
            color,
            custom_launch_arg: String::new(),
            launch_data: None,
        });
        id
    }

    pub fn remove_instance(&mut self, in_state: &mut InputStateInner, id: InstanceId) {
        for display in &mut self.displays {
            if let Some(i) = display
                .instances
                .iter()
                .position(|instance| instance.id == id)
            {
                let mut instance = display.instances.remove(i);
                instance
                    .devices
                    .iter_mut()
                    .for_each(|d| d.pre_drop_nofix(in_state));
                in_state.fix_users();
                break;
            }
        }
        self.condense_empty();
    }

    pub fn swap(&mut self, a: InstanceId, b: InstanceId) {
        let instances = &mut self.displays[self.selected].instances;
        if let (Some(ia), Some(ib)) = (
            instances.iter().position(|instance| instance.id == a),
            instances.iter().position(|instance| instance.id == b),
        ) {
            instances.swap(ia, ib);
        }
    }

    pub fn used_profile_names(&self, exclude: Option<InstanceId>) -> HashSet<String> {
        self.all_instances()
            .filter(|instance| Some(instance.id) != exclude)
            .map(|instance| instance.profname.clone())
            .collect()
    }

    pub fn remove_selected_display(&mut self) {
        self.displays.remove(self.selected);
        self.selected = self.selected.min(self.displays.len() - 1);
    }

    fn condense_empty(&mut self) {
        let mut i = 0;
        while i < self.displays.len() {
            if i != self.selected && self.displays[i].is_empty() {
                self.displays.remove(i);
                if i < self.selected {
                    self.selected -= 1;
                }
            } else {
                i += 1;
            }
        }
    }

    pub fn can_launch(&self) -> bool {
        self.all_instances().next().is_some()
    }
}

fn dnd_drag_source<R>(
    ui: &mut egui::Ui,
    id: egui::Id,
    payload: InstanceId,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    let is_being_dragged = ui.ctx().is_being_dragged(id);

    if is_being_dragged {
        egui::DragAndDrop::set_payload(ui.ctx(), payload);

        let layer_id = egui::LayerId::new(egui::Order::Tooltip, id);
        let egui::InnerResponse { inner, response } =
            ui.scope_builder(egui::UiBuilder::new().layer_id(layer_id), add_contents);

        if let Some(pointer_pos) = ui.ctx().pointer_interact_pos() {
            let delta = pointer_pos - response.rect.left_top() - egui::vec2(12.0, 12.0);
            ui.ctx().transform_layer_shapes(
                layer_id,
                egui::emath::TSTransform::from_translation(delta),
            );
        }

        egui::InnerResponse::new(inner, response)
    } else {
        ui.scope(add_contents)
    }
}
