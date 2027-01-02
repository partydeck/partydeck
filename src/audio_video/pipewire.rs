use std::{
    sync::Arc, thread::JoinHandle,
};

use pipewire::{
    self as pw,
};

use crate::audio_video::{pipewire_audio::{PipewireCommandAudio, PipewireInstanceAudio}, pipewire_video::{PipewireCommandVideo, PipewireInstanceVideo}};


pub type PipewireID = u32;
pub type PID = i32;


pub type PwCBtype = Box<dyn FnMut() + Send + Sync + 'static>;



pub enum PipewireCommand {
    Terminate,
}

pub struct PipewireThreadDrop {
    ch: pw::channel::Sender<PipewireCommand>,
    _thread: JoinHandle<()>,
}

#[derive(Clone)]
pub struct PipewireInstance {
    _drop_handle: Arc<PipewireThreadDrop>,
    pub channel: pw::channel::Sender<PipewireCommand>,
    pub audio: PipewireInstanceAudio,
    pub video: PipewireInstanceVideo,
}

impl PipewireInstance {
    pub fn new() -> Result<Self, std::io::Error> {
        let (sender, receiver) = pw::channel::channel::<PipewireCommand>();

        let (audio, audio_receiver) = PipewireInstanceAudio::new();
        let (video, video_receiver) = PipewireInstanceVideo::new();

        
        let thread = std::thread::Builder::new()
            .name("pipewire-thread".into())
            .spawn({
                let audio = audio.clone();
                let video = video.clone();
                move || {
                    let _ = pipewire_thread_inner(
                        receiver,
                        audio,
                        audio_receiver,
                        video,
                        video_receiver
                    ).inspect_err(|e| eprintln!("Pipewire thread creation error: {e}"));
                }
            })?;


        let drop_handler = PipewireThreadDrop {
            ch: sender.clone(),
            _thread: thread,
        };

        let new_instance = PipewireInstance {
            _drop_handle: Arc::new(drop_handler),
            channel: sender,
            audio,
            video,
        };

        return Ok(new_instance);
    }
}

impl Drop for PipewireThreadDrop {
    fn drop(&mut self) {
        let _ = self.ch.send(PipewireCommand::Terminate);
    }
}

fn pipewire_thread_inner(
    receiver: pw::channel::Receiver<PipewireCommand>,
    audio: PipewireInstanceAudio,
    audio_receiver: pw::channel::Receiver<PipewireCommandAudio>,
    video: PipewireInstanceVideo,
    video_receiver: pw::channel::Receiver<PipewireCommandVideo>,
) -> Result<(), pw::Error> {
    pw::init();

    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    let registry = core.get_registry_rc()?;

    let audio_started = audio.start(
        audio_receiver,
        &mainloop,
        context.clone(),
        core.clone(),
        registry.clone(),
    )?;

    let video_started = video.start(
        video_receiver,
        &mainloop,
        context.clone(),
        core.clone(),
        registry.clone(),
    );

    let cloned_main_loop = mainloop.clone();
    let _attached = receiver.attach(mainloop.loop_(), move |cmd| match cmd {
        PipewireCommand::Terminate => {
            cloned_main_loop.quit();
        }
    });

    mainloop.run();

    drop((_attached, audio_started, video_started));

    Ok(())
}
