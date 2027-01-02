use std::sync::{Arc, Mutex};

use eframe::egui;
use winit::monitor::MonitorHandle;

use crate::app::PartyConfig;
use crate::audio_video::egl::EglApi;
use crate::audio_video::egui_helper::EguiHelperSender;
use crate::audio_video::pipewire::PipewireInstance;
use crate::handler::Handler;
use crate::input::state::InputStateInner;
use crate::layout::{Layout, WindowPosition};
use crate::session::instance::{Instance, InstanceAction, InstanceLaunchIndex};
use std::time::Instant;


#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct DisplayLaunchIndex {
    pub display_idx: usize,
    pub total_number_of_instances: usize,
    pub total_number_of_displays: usize,
    pub total_instances_launched_before: usize,
}

pub struct DisplayLaunched {
    pub egl: Arc<EglApi>,
    pub pw_reference: PipewireInstance,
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
    Monitor,
    Override(MonitorSize),
    #[default]
    Dynamic, // Use egui frame size, updating gamescope on our resize. (we use MonitorSize here for sizing.)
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

pub struct SessionDisplay {
    pub monitor_type: MonitorSelection,
    pub monitor_size: MonitorSizeOptions,
    pub monitor_refresh_rate: u32,
    pub layout: Layout,
    pub instances: Vec<Instance>,

    pub launch_data: Option<DisplayLaunched>, // If this is not none, will run all of the container_ui
}
impl Default for SessionDisplay {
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

impl SessionDisplay {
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
            pw_reference: pw.clone(),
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
