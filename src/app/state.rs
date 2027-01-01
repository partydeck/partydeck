use std::sync::Arc;
use std::time::Duration;

use eframe::egui::{self, ViewportId};
use std::sync::Mutex;
use winit::monitor::MonitorHandle;

use super::config::{PartyConfig, load_cfg};
use super::events::AppEventSender;
use super::screens::Route;
use super::toasts::Toasts;
use crate::audio_video::egl::EglApi;
use crate::audio_video::egui_helper::EguiHelper;
use crate::audio_video::pipewire::{PipewireCommand, PipewireInstance};
use crate::audio_video::pipewire_audio::PipewireCommandAudio;
use crate::handler::{Handler, scan_handlers};
use crate::input;
use crate::session::{MonitorSelection, Session};

#[cfg(feature = "remote")]
use crate::remote::encoder;
#[cfg(feature = "remote")]
use crate::remote::websocket;

pub struct AppState {
    pub options: PartyConfig,

    pub winit_window: Arc<winit::window::Window>,

    pub monitors: Vec<MonitorHandle>,
    pub profiles: Vec<String>,

    pub session: Session,
    pub pending_route: Option<Route>,

    pub mode: Mode,

    pub events: AppEventSender,
    pub toasts: Toasts,

    pub egl: Arc<EglApi>,
    pub pipewire: Option<PipewireInstance>,
    pub egui_helper: EguiHelper,

    pub input_state: input::InputState,

    #[cfg(feature = "remote")]
    pub remote_con: websocket::RemoteConnection,
    // pub encoder: encoder::EncoderRegistry
}

pub enum Mode {
    Full {
        handlers: Vec<Handler>,
        selected: usize,
    },
    Lite {
        handler: Handler,
    },
}

impl Mode {
    pub fn is_lite(&self) -> bool {
        matches!(self, Mode::Lite { .. })
    }

    pub fn home_route(&self) -> Route {
        match self {
            Mode::Full { .. } => Route::Home,
            Mode::Lite { .. } => Route::Instances,
        }
    }

    pub fn active_handler(&self) -> Option<&Handler> {
        match self {
            Mode::Full { handlers, selected } => handlers.get(*selected),
            Mode::Lite { handler } => Some(handler),
        }
    }

    pub fn rescan_handlers(&mut self) {
        if let Mode::Full { handlers, selected } = self {
            *handlers = scan_handlers();
            *selected = (*selected).min(handlers.len().saturating_sub(1));
        }
    }
}

impl AppState {
    pub fn new(
        events: AppEventSender,
        winit_window: Arc<winit::window::Window>,
        handler_exclusive: Option<Handler>,
        egl: Arc<EglApi>,
        ctx: egui::Context,
    ) -> Self {
        let options = load_cfg();
        let mode = match handler_exclusive {
            Some(handler) => Mode::Lite { handler },
            None => Mode::Full {
                handlers: scan_handlers(),
                selected: 0,
            },
        };

        let toasts = Toasts::new(ctx.clone());

        let pipewire = PipewireInstance::new()
            .inspect_err(|e| eprintln!("Failed to start pipewire thread: {e}"))
            .ok();

        let egui_helper = EguiHelper::new(ctx.clone()); 

        if let Some(pw) = &pipewire {
            // Without this, audio channel movement will take a while.
            let _ = pw
                .audio.channel
                .send(PipewireCommandAudio::SetAudioCallback(Some(Box::new({
                    let ctx = ctx.clone();
                    move || {
                        ctx.request_repaint_after_for(Duration::from_nanos(1), ViewportId::ROOT);
                    }
                }))));
        }

        let input_state = input::InputState::new(toasts.clone()).unwrap();

        #[cfg(feature = "remote")]
        let encoder = encoder::EncoderRegistry::new(pipewire.as_ref().unwrap());
        #[cfg(feature = "remote")]
        let remote_con = websocket::RemoteConnection::new(
            Arc::new(Mutex::new(encoder)),
            ctx.clone(),
            toasts.clone(),
        )
        .unwrap();

        let mut new = Self {
            options,
            winit_window,
            monitors: Vec::new(),
            profiles: Vec::new(),
            session: Session::default(),
            pending_route: None,
            mode,
            events,
            toasts,
            egl,
            pipewire,
            egui_helper,
            input_state,
            #[cfg(feature = "remote")]
            remote_con,
        };
        
        new.rescan_monitors();

        new
    }

    pub fn can_launch(&self) -> bool {
        self.session.can_launch()
    }

    pub fn rescan_monitors(&mut self) {
        self.monitors = Vec::new();

        println!("Scanned monitors:");
        for (i,monitor) in self.winit_window.available_monitors().enumerate() {
            if !self.monitors.contains(&monitor) {
                println!(" {i}: name={:?} size={:?} refresh rate={:?}", monitor.name(), monitor.size(), monitor.refresh_rate_millihertz());
                self.monitors.push(monitor);
            }
        }

        let max = self.monitors.len().saturating_sub(1);
        for display in &mut self.session.displays {
            if let MonitorSelection::Native(mon_idx) = &mut display.monitor_type {
                *mon_idx = (*mon_idx).min(max);
            }
        }
    }
}
