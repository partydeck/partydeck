use std::path::PathBuf;

use eframe::egui::{self, Color32, RichText, Ui};

use crate::app::config::save_cfg;
use crate::app::screens::{Panels, Route, Screen};
use crate::app::state::AppState;
use crate::input::device::{DeviceReference, DeviceType};
use crate::layout::LayoutKind;
use crate::profiles::{next_temp_name, scan_profiles};
use crate::session::{instance::{InstanceAction, InstanceId}, display::{SessionDisplay, MonitorSelection, MonitorSize, MonitorSizeOptions}};

#[cfg(feature = "remote")]
use crate::remote::websocket::WebsocketConnectionStatus;
use crate::util::string_clip_len;

pub struct InstancesScreen {
    edit_modal: Option<InstanceId>,
    show_right_panel: bool,
    show_bottom_panel: bool,
}

impl Screen for InstancesScreen {
    fn panels(&self, state: &AppState) -> Panels {
        Panels {
            right: self.show_right_panel,
            bottom: self.show_bottom_panel.then_some(180.0),
            ..Panels::standard(state)
        }
    }
    fn bottom_panel(&mut self, state: &mut AppState, ui: &mut Ui) {
        self.controls(state, ui);
    }

    fn ui(&mut self, state: &mut AppState, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.heading("Instances");

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(state.can_launch(), egui::Button::new("Launch"))
                    .clicked()
                {
                    self.launch(state);
                }
                ui.toggle_value(&mut self.show_right_panel, "🎮")
                    .on_hover_text("Right panel");
                ui.toggle_value(&mut self.show_bottom_panel, "🛠")
                    .on_hover_text("Display controls");

                #[cfg(feature = "remote")]
                {
                    let button_response = ui.button("\u{01F5A7}");
                    egui::Popup::menu(&button_response)
                        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                        .align(egui::RectAlign {
                            parent: egui::Align2::LEFT_BOTTOM,
                            child: egui::Align2::CENTER_TOP,
                        })
                        .show(|ui| {
                            let remote_state = state.remote_con.inner.lock().unwrap();
                            ui.label("Remote connection");

                            let button_text = match remote_state.status {
                                WebsocketConnectionStatus::Connected => "Disconnect",
                                WebsocketConnectionStatus::Disconnected => "Connect",
                                WebsocketConnectionStatus::Connecting => "Connecting...",
                                WebsocketConnectionStatus::Disconnecting => "Disconnecting...",
                            };

                            if ui.button(button_text).clicked() {
                                if let Some(action) = match remote_state.status {
                                    WebsocketConnectionStatus::Connected => {
                                        Some(crate::remote::websocket::RemoteCommand::Disconnect)
                                    }
                                    WebsocketConnectionStatus::Disconnected => {
                                        Some(crate::remote::websocket::RemoteCommand::Connect(
                                            state.options.websocket_server.clone(),
                                        ))
                                    }
                                    WebsocketConnectionStatus::Connecting => None,
                                    WebsocketConnectionStatus::Disconnecting => None,
                                } {
                                    let _ = state.remote_con.channel.send(action);
                                }
                            };

                            if let Some(code) = &remote_state.code {
                                ui.label(format!("Code: {code}",)); // Not connected, Connecting..., Current code: XXXXXX
                            }

                            let clients = remote_state
                                .client_count
                                .load(std::sync::atomic::Ordering::Relaxed);
                            if clients > 0 {
                                ui.label(format!("Clients: {clients}"));

                                if ui.button("Kick clients").clicked() {
                                    let _ = state.remote_con.channel.send(
                                        crate::remote::websocket::RemoteCommand::KickAll
                                    );
                                }
                            }
                        })
                }
            });
        });

        ui.separator();

        egui::Panel::left("display_nav_left")
            .resizable(false)
            .exact_size(35.0)
            .show_separator_line(false)
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                ui.centered_and_justified(|ui| {
                    ui.set_height(25.0);
                    ui.set_width(25.0);
                    let is_first = state.session.selected == 0;

                    let label = if is_first { "\u{01F6AB}" } else { "⬅" };
                    if ui.button(label).clicked() && !is_first {
                        state.session.selected -= 1;
                    }
                });
            });

        egui::Panel::right("display_nav_right")
            .resizable(false)
            .exact_size(35.0)
            .show_separator_line(false)
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                ui.centered_and_justified(|ui| {
                    ui.set_height(25.0);
                    ui.set_width(25.0);
                    let is_last = state.session.selected + 1 == state.session.displays.len();
                    let can_create_display = !state.session.selected_display().is_empty();
                    let label = if is_last {
                        if can_create_display {
                            "✚"
                        } else {
                            "\u{01F6AB}"
                        }
                    } else {
                        "➡"
                    };
                    if ui.button(label).clicked() {
                        if is_last {
                            if can_create_display {
                                state.session.displays.push(SessionDisplay::default());
                                state.session.selected += 1;
                            }
                        } else {
                            state.session.selected += 1;
                        }
                    }
                });
            });

        self.preview(state, ui);
        self.edit_modal(state, ui);
    }
}

impl InstancesScreen {
    pub fn new(state: &mut AppState) -> Self {
        state.profiles = scan_profiles(false);
        let visible = !state.mode.is_lite();
        Self {
            edit_modal: None,
            show_right_panel: visible,
            show_bottom_panel: visible,
        }
    }

    fn clear_selections(&mut self) {
        self.edit_modal = None;
    }

    fn launch(&mut self, state: &mut AppState) {
        // We shouldnt use active_handler, we should have that be part of this instances session. Should be &self.handler
        let Some(handler) = state.mode.active_handler() else {
            return;
        };
        let handler = handler.clone();
        let cfg = state.options.clone();
        let _ = save_cfg(&cfg);
        state.pending_route = Some(Route::Session(std::mem::take(&mut state.session), handler));
    }

    fn open_new_instance(&mut self, state: &mut AppState) {
        self.edit_modal = Some(state.session.add_instance());
    }

    fn remove_selected_display(&mut self, state: &mut AppState) {
        state.session.remove_selected_display();
        self.clear_selections();
    }

    fn preview(&mut self, state: &mut AppState, ui: &mut Ui) {
        ui.centered_and_justified(|ui| {
            let target_res = state
                .session
                .selected_display()
                .get_edit_monitor_size(&state.monitors);
            let aspect_ratio = target_res.width as f32 / target_res.height as f32;

            const FRAME_MARGIN: f32 = 2.0;
            let available = ui.available_size();
            let max_content_width = (available.x - FRAME_MARGIN * 2.0).max(0.0);
            let max_content_height = (available.y - FRAME_MARGIN * 2.0).max(0.0);
            let content_height = (max_content_width / aspect_ratio).min(max_content_height);
            let content_width = content_height * aspect_ratio;

            let (outer_rect, _) = ui.allocate_exact_size(
                egui::vec2(
                    content_width + FRAME_MARGIN * 2.0,
                    content_height + FRAME_MARGIN * 2.0,
                ),
                egui::Sense::hover(),
            );
            
            // Not sure if this is needed
            ui.painter().rect_filled(
                outer_rect,
                egui::CornerRadius::same(2),
                Color32::from_gray(80),
            );

            let content_rect = outer_rect.shrink(FRAME_MARGIN);
            let mut content_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(content_rect)
                    .layout(egui::Layout::top_down(egui::Align::LEFT)),
            );
            content_ui.shrink_clip_rect(content_rect);

            let display: &mut SessionDisplay = state.session.selected_display();
            if display.is_empty() {
                let mut remove_display = false;
                content_ui.vertical_centered(|ui| {
                    ui.add_space((ui.available_height() / 2.0 - 15.0).max(0.0));
                    ui.label("No instances, click \"New instance\" to add.");
                    if state.session.displays.len() > 1
                        && ui.button("Remove display").clicked()
                    {
                        remove_display = true;
                    }
                });
                if remove_display {
                    self.remove_selected_display(state);
                }
            } else {
                let action =
                    display.editor_ui(&mut content_ui, content_width, content_height, target_res);
                self.apply_instance_action(state, action);
            }
        });
    }

    fn apply_instance_action(&mut self, state: &mut AppState, action: InstanceAction) {
        match action {
            InstanceAction::None => {}
            InstanceAction::Edit(id) => self.edit_modal = Some(id),
            InstanceAction::Remove(id) => {
                state
                    .session
                    .remove_instance(&mut state.input_state.inner(), id);
                self.clear_selections();
            }
            InstanceAction::Swap(a, b) => state.session.swap(a, b),
        }
    }

    fn controls(&mut self, state: &mut AppState, ui: &mut Ui) {
        let selected = state.session.selected;
        ui.add_space(4.0);
        ui.label(format!(
            "Display {}/{}",
            selected + 1,
            state.session.displays.len()
        ));
        ui.separator();

        if ui.button("New instance").clicked() {
            self.open_new_instance(state);
        }

        ui.horizontal(|ui| {
            ui.label("Layout type:");
            let mut layout_kind = state.session.selected_display().layout.kind();
            egui::ComboBox::from_id_salt("setup_layout_kind")
                .selected_text(layout_kind.to_string())
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut layout_kind,
                        LayoutKind::Game,
                        LayoutKind::Game.to_string(),
                    );
                    ui.selectable_value(
                        &mut layout_kind,
                        LayoutKind::Flat,
                        LayoutKind::Flat.to_string(),
                    );
                });
            state
                .session
                .selected_display_mut()
                .layout
                .set_kind(layout_kind);
        });




        ui.horizontal(|ui| {
            let selected_display = state.session.selected_display();
            let mut monitor_type = selected_display.monitor_type.clone();
            let mut refresh_rate = selected_display.monitor_refresh_rate.clone();

            ui.label("🖵 Monitor");
            egui::ComboBox::from_id_salt("setup_display_monitor")
                .selected_text(
                    match monitor_type {
                        MonitorSelection::Native(idx) => state.monitors.get(idx).and_then(|mon| mon.name()).unwrap_or("Unknown".to_owned()),
                        MonitorSelection::Windowed => "Windowed".to_owned(),
                    }
                )
                .show_ui(ui, |ui| {
                    for (i, m) in state.monitors.iter().enumerate() {
                        ui.selectable_value(
                            &mut monitor_type,
                            MonitorSelection::Native(i),
                            m.name().unwrap_or("Unknown".to_owned()),
                        );
                    }
                    ui.selectable_value(
                        &mut monitor_type,
                        MonitorSelection::Windowed,
                        "Windowed",
                    );
                });

            ui.add_space(10.0);
            ui.label("FPS cap: ");
            ui.add(
                egui::DragValue::new(&mut refresh_rate)
                    .range(1..=2000)
                    .speed(20),
            );

            state.session.selected_display_mut().monitor_type = monitor_type;
            state.session.selected_display_mut().monitor_refresh_rate = refresh_rate;
        });



        ui.horizontal(|ui| {
            let selected_display = state.session.selected_display();
            let monitor_type = selected_display.monitor_type.clone();
            let mut monitor_size = selected_display.monitor_size.clone();

            ui.label("🖵 Size");
            egui::ComboBox::from_id_salt("setup_display_monitor_size")
                .selected_text(
                    match monitor_size {
                        MonitorSizeOptions::Monitor => "Monitor Size",
                        MonitorSizeOptions::Override { .. } => "Override",
                        MonitorSizeOptions::Dynamic => "Dynamic",
                    }
                )
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut monitor_size,
                        MonitorSizeOptions::Monitor,
                        "Monitor Size",
                    );

                    // TODO fix this lol, this is ugly
                    let selected_value_override = if let MonitorSizeOptions::Override{..} = &monitor_size {
                        monitor_size.clone()
                    } else {
                        MonitorSizeOptions::Override(match monitor_type {
                            MonitorSelection::Native(monitor_idx) => state.monitors.get(monitor_idx).map(|mon| {
                                MonitorSize {
                                    height: mon.size().height,
                                    width: mon.size().width,
                                }
                            }).unwrap_or_default(),
                            MonitorSelection::Windowed => Default::default(),
                        })
                    };
                    ui.selectable_value(
                        &mut monitor_size,
                        selected_value_override,
                        "Override",
                    );
                    ui.selectable_value(
                        &mut monitor_size,
                        MonitorSizeOptions::Dynamic,
                        "Dynamic",
                    );
                });

            if let MonitorSizeOptions::Override(override_size) = &mut monitor_size {
                ui.label("Override: ");
                ui.add(
                    egui::DragValue::new(&mut override_size.width)
                        .range(1..=8192)
                        .speed(20),
                );
                ui.label("x");
                ui.add(
                    egui::DragValue::new(&mut override_size.height)
                        .range(1..=8192)
                        .speed(20),
                );
            }

            state.session.selected_display_mut().monitor_size = monitor_size;
        });

        state.session.selected_display_mut().layout.editor(ui);
    }

    fn edit_modal(&mut self, state: &mut AppState, ui: &mut Ui) {
        let Some(id) = self.edit_modal else {
            return;
        };

        let used_by_others = state.session.used_profile_names(Some(id));
        let mut used_by_others_sorted: Vec<_> = used_by_others.iter().cloned().collect();
        used_by_others_sorted.sort();
        let unused_saved_profiles: Vec<_> = state
            .profiles
            .iter()
            .filter(|profile| !used_by_others.contains(*profile))
            .cloned()
            .collect();

        egui::Modal::new(ui.make_persistent_id("setup_instance_edit_modal")).show(ui.ctx(), |ui| {
            if ui.button("Close").clicked() {
                self.edit_modal = None;
                return;
            }

            let Some(instance) = state.session.instance_mut_by_id(id) else {
                self.edit_modal = None;
                return;
            };

            ui.horizontal(|ui| {
                ui.label("Profile selection:");
                let mut profile_choice = Some(instance.profname.clone());
                egui::ComboBox::from_id_salt("setup_profile_choice")
                    .selected_text(instance.profname.clone())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut profile_choice, None, "New temp");
                        ui.separator();
                        for profile in &unused_saved_profiles {
                            ui.selectable_value(&mut profile_choice, Some(profile.clone()), profile);
                        }
                        ui.separator();
                        for profile in &used_by_others_sorted {
                            ui.selectable_value(&mut profile_choice, Some(profile.clone()), profile);
                        }
                    });

                if profile_choice.as_ref() != Some(&instance.profname) {
                    instance.profname =
                        profile_choice.unwrap_or_else(|| next_temp_name(&used_by_others));
                }
            });

            ui.horizontal(|ui| {
                ui.label("Outline color:");
                ui.color_edit_button_srgba(&mut instance.color);
            });

            ui.separator();

            ui.horizontal(|ui| {
                ui.label("Audio output:");
                let mut profile_choice = instance.audio_device.clone();
                egui::ComboBox::from_id_salt("setup_audio_choice")
                    .selected_text(
                        string_clip_len(
                            &*profile_choice.clone().unwrap_or("Default".to_string()), 
                            25
                        )
                    )
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut profile_choice, None, "Default");
                        ui.separator();
                        let Some(ref pw) = state.pipewire else {return};
                        let Ok(sinks) = pw.audio.audio_sinks.read() else {return};
                        for sink in sinks.iter() {
                            ui.selectable_value(&mut profile_choice, Some(sink.1.description.clone()), &sink.1.description);
                        }
                    });

                instance.audio_device = profile_choice;
            });

            ui.separator();
            ui.horizontal(|ui| {
                ui.set_max_width(200.0);
                ui.label("Custom arg");
                ui.text_edit_singleline(&mut instance.custom_launch_arg);
            });
            ui.separator();


            let mut device_add_remove = None;

            let mut input_state = state.input_state.inner();
            for (dev_path, device) in input_state.devices_ordered() {

                if device.device_type() == DeviceType::Other {continue;}

                let is_held = device.has_button_held();

                let (used_by_others, used_by_me) = if let Some(device_id) = device.device_id && let Some(target) = input_state.targets.get(&device_id) {
                    let used_by_me = target.users.keys().any(|dev_user| instance.devices.iter().any(|my_user| my_user.user_id == *dev_user));
                    let used_by_others = target.users.keys().any(|dev_user| !instance.devices.iter().any(|my_user| my_user.user_id == *dev_user));

                    (used_by_others, used_by_me)
                } else {
                    (false, false)
                };

                let is_enabled = device.enabled(&state.options.pad_filter_type) && (!used_by_others || state.options.allow_multiple_instances_on_same_device);


                let mut checked = used_by_me;
                let checked_before = checked;

                let dev_text =
                    RichText::new(&device.label()).small().color(device_text_color(is_enabled, is_held, used_by_others));

                let response = ui
                    .add_enabled(is_enabled, egui::Checkbox::new(&mut checked, dev_text))
                    .on_hover_text(device_hover_text(is_enabled, is_held, used_by_others));

                if response.changed() {
                    if checked != checked_before {
                        device_add_remove = Some((checked, device.device_id, dev_path.clone()))
                    }
                }
            }


            let orphaned_devices = instance.devices.iter().filter(|my_dev| !input_state.devices.values().any(|dev| {dev.device_id == Some(my_dev.device_id)})).collect::<Vec<&DeviceReference>>();
            if orphaned_devices.len() > 0 {ui.separator();}

            for orphaned_device in orphaned_devices {
                let Some(target) = input_state.targets.get(&orphaned_device.device_id) else {continue};

                
                let dev_text =
                    RichText::new(format!("Missing - {}", target.target_name)).small().color(egui::Color32::LIGHT_GREEN);

                let mut checked = true;
                let _ = ui
                    .add_enabled(true, egui::Checkbox::new(&mut checked, dev_text))
                    .on_hover_text(format!("This device was selected at one point, but is now unavailable with no suitable replacement found. Hash: {:016X}",target.target_hash));

                if !checked {
                    device_add_remove = Some((false, Some(orphaned_device.device_id), PathBuf::default()))
                }
            }
            

            if let Some(device_data) = device_add_remove {
                if device_data.0 { // Add
                    if let Ok(new_dev) = DeviceReference::new(&mut input_state, device_data.2) {
                        instance.devices.push(new_dev)
                    }
                } else { // Remove
                    if let Some(device_remove_id) = device_data.1 {
                        instance.devices.retain_mut(|my_device| {
                            let removed = my_device.device_id == device_remove_id;
                            if removed {my_device.pre_drop(&mut input_state);}

                            !removed
                        })
                    }
                }
            }


        });
    }
}

fn device_text_color(enabled: bool, pressed: bool, already_used: bool) -> Color32 {
    match (enabled, pressed, already_used) {
        (false, _, false) => Color32::RED,
        (false, _, true) => Color32::LIGHT_RED,
        (true, false, false) => Color32::GRAY,
        (true, true, false) => Color32::WHITE,
        (true, false, true) => Color32::BLUE,
        (true, true, true) => Color32::LIGHT_BLUE,
    }
}

fn device_hover_text(enabled: bool, pressed: bool, already_used: bool) -> &'static str {
    match (enabled, pressed, already_used) {
        (false, _, false) => "Disabled",
        (false, _, true) => "Disabled\nAlready used",
        (true, false, false) => "Available",
        (true, true, false) => "Available\nInput pressed",
        (true, false, true) => "Already used",
        (true, true, true) => "Already used\nInput pressed",
    }
}
