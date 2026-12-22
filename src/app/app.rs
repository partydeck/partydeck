use eframe::egui;
use std::sync::{Arc, mpsc};

use super::events::{AppEvent, AppEventSender};
use super::panels;
use super::screens::{Panels, Screen};
use super::state::AppState;
use crate::audio_video::egl::EglApi;
use crate::handler::Handler;

#[cfg(feature = "update")]
use crate::util::check_for_partydeck_update;

pub struct PartyApp {
    state: AppState,
    screen: Box<dyn Screen>,
    left_panel: panels::LeftPanel,
    events_rx: mpsc::Receiver<AppEvent>,
    launched_fullscreen: bool,
    pinned_monitor: Option<usize>,
}

impl PartyApp {
    pub fn new(
        ctx: egui::Context,
        winit_window: Arc<winit::window::Window>,
        handler_exclusive: Option<Handler>,
        fullscreen: bool,
        egl: Arc<EglApi>,
    ) -> Self {
        let (events, events_rx) = AppEventSender::channel(ctx.clone());
        let mut state = AppState::new(events.clone(), winit_window, handler_exclusive, egl, ctx);
        let screen = state.mode.home_route().build(&mut state);

        #[cfg(feature = "update")]
        if state.options.check_for_updates {
            std::thread::spawn(move || {
                if let Some(version) = check_for_partydeck_update() {
                    events.send(AppEvent::UpdateAvailable(version));
                }
            });
        }

        Self {
            state,
            screen,
            left_panel: panels::LeftPanel::default(),
            events_rx,
            launched_fullscreen: fullscreen,
            pinned_monitor: None,
        }
    }
}

impl eframe::App for PartyApp {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if !raw_input.focused {
            return;
        }

        if !self.screen.should_capture_ctrl_c() {
            raw_input.events.iter_mut().for_each(|evt| {
                let egui::Event::Key { key, modifiers, .. } = evt else {
                    return;
                };
                if !modifiers.command_only() {
                    return;
                };
                match key {
                    egui::Key::X => drop(std::mem::replace(evt, egui::Event::Copy)),
                    egui::Key::C => drop(std::mem::replace(evt, egui::Event::Copy)),
                    egui::Key::V => drop(std::mem::replace(evt, egui::Event::Copy)),
                    _ => {}
                };
            });
        }
        //TODO Add a better gamepad handling system
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let state = &mut self.state;

        for event in self.events_rx.try_iter() {
            event.apply(state);
        }

        if let Some(route) = state.pending_route.take() {
            self.screen = route.build(state);
            let pin = self.screen.pinned_monitor();
            if pin != self.pinned_monitor {
                match &pin {
                    Some(idx) => ctx.send_viewport_cmd(egui::ViewportCommand::SetMonitor(*idx)),
                    None => ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(
                        self.launched_fullscreen,
                    )),
                }
                self.pinned_monitor = pin;
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let PartyApp {
            state,
            screen,
            left_panel,
            ..
        } = self;

        let panels = screen.panels(state);

        if panels.top {
            egui::Panel::top("top_panel").show(ui, |ui| {
                panels::top_panel(state, panels.tab, ui);
            });
        }

        if panels.left {
            egui::Panel::left("left_panel")
                .resizable(false)
                .exact_size(200.0)
                .show(ui, |ui| {
                    left_panel.show(state, ui);
                });
        }

        if panels.right {
            egui::Panel::right("right_panel")
                .resizable(false)
                .exact_size(180.0)
                .show(ui, |ui| {
                    panels::right_panel(state, ui);
                });
        }

        if let Some(height) = panels.bottom {
            egui::Panel::bottom("bottom_panel")
                .exact_size(height)
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .auto_shrink(false)
                        .show(ui, |ui| {
                            screen.bottom_panel(state, ui);
                        });
                });
        }

        let central = match panels == Panels::default() {
            true => egui::CentralPanel::default().frame(egui::Frame::NONE),
            false => egui::CentralPanel::default(),
        };
        central.show(ui, |ui| {
            screen.ui(state, ui);
        });

        state.toasts.show(ui.ctx());
    }
}
