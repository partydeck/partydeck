use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use eframe::egui;

use crate::app::screens::Screen;
use crate::app::state::AppState;
use crate::app::toasts::Toasts;
use crate::audio_video::pipewire::PipewireCommand;
use crate::handler::Handler;
use crate::session::{DisplayLaunchIndex, MonitorSelection, Session};

pub struct SessionScreen {
    session_data: Arc<Mutex<Session>>,
    handler: Handler,
    has_started: bool,
}

impl SessionScreen {
    pub fn new(session_data: Session, handler: Handler) -> Self {
        Self {
            session_data: Arc::new(Mutex::new(session_data)),
            has_started: false,
            handler,
        }
    }
}

impl Screen for SessionScreen {
    fn ui(&mut self, state: &mut AppState, ui: &mut egui::Ui) {
        let debug_overlays_enabled = state.options.debug_overlays;

        let session_data_arc = self.session_data.clone();
        let mut session_data = self.session_data.lock().unwrap();

        if !self.has_started {
            #[cfg(feature = "remote")]
            state
                .remote_con
                .update_session_data(Some(self.session_data.clone()));

            self.has_started = true;
            let next_timeout = &mut Instant::now();

            let total_number_of_instances = session_data.displays.iter().fold(0, |p, d| p+d.instances.len());
            let total_number_of_displays = session_data.displays.len();
            let mut total_instances_launched_before = 0;

            for (display_idx, display) in session_data.displays.iter_mut().enumerate() {
                let title = format!("PartyDeck - {}", display_idx + 1);
                
                let Some(ref pipewire_st) = state.pipewire else {
                    return; //TODO replace this
                };

                display.start_display(
                    ui,
                    next_timeout,
                    egui::ViewportId::from_hash_of(&title),
                    DisplayLaunchIndex {
                        display_idx,
                        total_number_of_instances,
                        total_number_of_displays,
                        total_instances_launched_before,
                    },
                    state.egl.clone(),
                    pipewire_st,
                    state.egui_helper.ch.clone(),

                    display.get_edit_monitor_size(&state.monitors),
                    state.input_state.clone_inner(),
                    self.handler.clone(),
                    state.options.clone(),
                );

                total_instances_launched_before += display.instances.len();
            }
            println!("Starting display!");
        }

        ui.label("Running :D!");
        if ui.button("Murder the games").clicked() {
            for display in session_data.displays.iter_mut() {
                display.instances.iter_mut().for_each(|i| i.kill_game());
            }
        }

        let mut has_alive_session = false;
        for (idx, display) in session_data.displays.iter_mut().enumerate() {
            if !display.is_alive() {
                continue;
            }

            has_alive_session = true;
            
            let cloned_session_data_arc = session_data_arc.clone();
            let toasts = state.toasts.clone();
            let title = format!("PartyDeck - {}", idx + 1);

            let mut viewport_builder =  egui::ViewportBuilder::default()
                .with_title(&title);

            if let MonitorSelection::Native(monitor_idx) = display.monitor_type {
                viewport_builder = viewport_builder.with_monitor(monitor_idx);
            }

            let viewport_timing_info = Mutex::new(ViewportExtraInfo {
                idx: 0,
                previous_fps: [0.0;64],
                previous_cpu: [0;64],
            });

            ui.ctx().show_viewport_deferred(
                egui::ViewportId::from_hash_of(&title),
                viewport_builder,
                move |ui, _class| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ui, |ui| {
                            let mut vp_lock = viewport_timing_info.lock().unwrap();

                            let start_instant = Instant::now();

                            display_ui(ui, cloned_session_data_arc.clone(), &toasts, idx);

                            if debug_overlays_enabled {
                                let fps = ui.input(|i| {
                                    if i.unstable_dt > 0.0 {1.0/i.unstable_dt} else {0.0}
                                });
                                let cpu_time = start_instant.elapsed().as_nanos() as u32;

                                let idx = vp_lock.idx;
                                vp_lock.previous_cpu[idx as usize] = cpu_time;
                                vp_lock.previous_fps[idx as usize] = fps;
                                vp_lock.idx = (idx+1)%64;

                                ui.debug_painter().text(
                                    egui::Pos2 { x: 0.0, y: 0.0 }, 
                                    egui::Align2::LEFT_TOP, 
                                    format!(
                                        "FPS: {:.2}, CPU: {:.0}ns",
                                        vp_lock.previous_fps.iter().fold(0.0, |sum, &a| sum + f64::from(a))/64.0, 
                                        vp_lock.previous_cpu.iter().fold(0.0, |sum, &a| sum + f64::from(a))/64.0, 
                                    ),
                                    egui::FontId::proportional(16.0), 
                                    egui::Color32::RED
                                );
                            }
                        });
                },
            );
        }

        // Move audio devices, I shouldn't have this code here probably, but it works.
        if let Some(pw) = &state.pipewire
            && let Ok(streams) = pw.audio_streams.read()
            && let Ok(sinks) = pw.audio_sinks.read()
        {
            let mut sinks_by_discription = HashMap::new();
            for sink in sinks.values() {
                sinks_by_discription.insert(sink.description.clone(), sink.id);
            }

            'stream_break: for stream in streams.values() {
                let Some(stream_pid) = stream.pid else {
                    continue;
                };

                for display in &session_data.displays {
                    for inst in &display.instances {
                        let Some(ld) = &inst.launch_data else {
                            continue;
                        };
                        let Some(ns) = &ld.gamescope_proc else {
                            continue;
                        };
                        if matches!(ns.0.is_pid_inside_container(stream_pid), Ok(true)) {
                            let target_route = inst
                                .audio_device
                                .as_ref()
                                .and_then(|dev| sinks_by_discription.get(dev).cloned());
                            if target_route != None
                                && target_route != stream.routed_to.map(|route| route.0)
                            {
                                let _ = pw
                                    .channel
                                    .send(PipewireCommand::Move(stream.id, target_route));
                                // println!("Moved pw channel!");
                            }
                            continue 'stream_break;
                        }
                    }
                }
            }
        }

        if !has_alive_session {
            let mut input_state = state.input_state.inner();
            session_data.displays.iter_mut().for_each(|d| {
                d.instances.iter_mut().for_each(|i| {
                    i.devices.iter_mut().for_each(|dev| {
                        dev.pre_drop(&mut input_state);
                    })
                })
            });

            #[cfg(feature = "remote")]
            state.remote_con.update_session_data(None);
            state.pending_route = Some(super::Route::Home)
        }

        // Display help / usage stastics for the main window here. Also stop button.
    }

    fn should_capture_ctrl_c(&mut self) -> bool {
        true
    }
}

fn display_ui(ui: &mut egui::Ui, session_data: Arc<Mutex<Session>>, _toasts: &Toasts, idx: usize) {
    let mut session_data = session_data.lock().unwrap();
    let display = &mut session_data.displays[idx];
    display.display_ui(ui);

    if !display.is_alive() {
        ui.request_repaint_of(egui::ViewportId::ROOT);
    } // TODO can be optimized into display_ui func.
    if ui.input(|i| i.viewport().close_requested()) {
        for inst in display.instances.iter_mut() {
            inst.kill_game();
        }
        ui.request_repaint_of(egui::ViewportId::ROOT);
    }
}

// Currently debug only.
pub struct ViewportExtraInfo {
    pub idx: u8,
    pub previous_fps: [f32; 64],
    pub previous_cpu: [u32; 64],
}