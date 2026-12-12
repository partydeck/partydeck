// // TODO :)

// use std::{collections::HashMap, sync::{Arc, RwLock}, thread::JoinHandle};
// use pipewire::{self as pw, context::ContextRc, core::CoreRc, main_loop::MainLoopRc, stream::{StreamListener, StreamRc}, types::ObjectType};
// use pw::spa;

// use nix::unistd::Pid;

// pub type PipewireID = u32;

// enum PWAudioCommand {
//     Move(PipewireID, PipewireID),
//     Terminate,
// }

// #[derive(Default, Debug, Clone)]
// struct PWAudioStreams {
//     players: HashMap<PipewireID, Pid>,
//     targets: HashMap<PipewireID, String>
// }

// #[derive(Clone)]
// struct PWAudioRefrence {
//     _inst: Arc<PipewireAudioInstance>,
//     streams: Arc<RwLock<PWAudioStreams>>,
// }

// struct PipewireAudioInstance {
//     ch: pw::channel::Sender<PWAudioCommand>,
//     thread: JoinHandle<()>,
// }
// impl Drop for PipewireAudioInstance {
//     fn drop(&mut self) {
//         let _ = self.ch.send(PWAudioCommand::Terminate);
//     }
// }

// pub fn start_audio_thread() -> anyhow::Result<PWAudioRefrence> {
//     let (sender, receiver) = pw::channel::channel::<PWAudioCommand>();

//     let streams = Arc::new(RwLock::new(PWAudioStreams::default()));

//     let streams_clone = streams.clone();

//     let thread = std::thread::Builder::new()
//         .name("pipewire-audio-thread".into())
//         .spawn(move || {
//             if let Err(err) = audio_pipewire_thread_inner(streams_clone, receiver) {
//                 eprintln!("Pipewire audio thread creation error: {err}");
//             }
//         })?;

//     Ok(PWAudioRefrence {streams, _inst: Arc::new(PipewireAudioInstance { ch: sender, thread })})
// }

// fn audio_pipewire_thread_inner(
//     streams: Arc<RwLock<PWAudioStreams>>, 
//     receiver: pipewire::channel::Receiver<PWAudioCommand>
// ) -> Result<(), pw::Error> {
//     pw::init();

//     let mainloop = pw::main_loop::MainLoopRc::new(None)?;
//     let context = pw::context::ContextRc::new(&mainloop, None)?;
//     let core = context.connect_rc(None)?;

//     let loop_ref = mainloop.clone();

//     let _attached = receiver.attach(mainloop.loop_(), move |cmd| match cmd {
//         PWAudioCommand::Move(id, target) => {

//         },
//         PWAudioCommand::Terminate => {
//             loop_ref.quit();
//         }
//     });

//     let registry = core.get_registry()?;
//     let lister_keep_alive = registry.add_listener_local().global(move |global| {
//         if global.type_ != ObjectType::Node {
//             return;
//         }

//         let Some(props) = global.props.as_ref() else {
//             return;
//         };

//         println!("Added new! {props:?}");
//         // glob.props?.get(key)
//     }).register();


//     core.sync(0)?;

//     mainloop.run();

//     drop(lister_keep_alive);

//     Ok(())
// }