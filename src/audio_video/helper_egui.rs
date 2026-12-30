use eframe::egui::{self, ViewportId};
use std::{sync::mpsc, thread::JoinHandle, time::Duration};


#[derive(Clone, Debug)]
pub enum EguiHelperCommand {
    RequestRedraw(ViewportId)
}

pub type EguiHelperSender = mpsc::Sender<EguiHelperCommand>;

pub struct EguiHelper {
    pub ch: EguiHelperSender,
    _helper_thread: JoinHandle<()>,
}

impl EguiHelper {
    pub fn new(ctx: egui::Context) -> Self {
        let (render_helper_sender, render_helper_receiver) = mpsc::channel::<EguiHelperCommand>();

        let helper_egui_render_thread = std::thread::Builder::new()
            .name("helper-egui-render-thread".into())
            .spawn(move || {
                egui_helper_thread(ctx, render_helper_receiver);
            }).unwrap(); // Maybe remove this unwrap, but this should never fail.

        Self {
            ch: render_helper_sender,
            _helper_thread: helper_egui_render_thread
        }
    }
}


pub fn egui_helper_thread(ctx: egui::Context, ch: mpsc::Receiver<EguiHelperCommand>) {
    loop {
        match ch.recv() {
            Ok(EguiHelperCommand::RequestRedraw(view_id)) => {
                ctx.request_repaint_after_for(Duration::from_nanos(1), view_id);
            },
            Err(e) => {
                eprintln!("Egui helper CH failed with {e:?}");
                break;
            }
        }
    }
}