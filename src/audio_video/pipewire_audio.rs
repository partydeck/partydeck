use std::{
    collections::HashMap, sync::{Arc, Mutex, RwLock},
};

use pipewire::{
    self as pw, context::ContextRc, core::CoreRc, main_loop::MainLoopRc, registry::RegistryRc, types::ObjectType,
};

use crate::audio_video::pipewire::{PID, PipewireID, PwCBtype};


pub enum PipewireCommandAudio {
    SetAudioCallback(Option<PwCBtype>),
    MoveAudio(PipewireID, Option<PipewireID>), // May change to Option<String> instead, because I cant use the ID directly anyway.
}

#[derive(Clone)]
pub struct PipewireInstanceAudio {
    pub channel: pw::channel::Sender<PipewireCommandAudio>,
    pub audio_sinks: Arc<RwLock<HashMap<PipewireID, PipewireAudioSink>>>,
    pub audio_streams: Arc<RwLock<HashMap<PipewireID, PipewireAudioStream>>>,
}
impl PipewireInstanceAudio {
    pub fn new() -> (Self, pw::channel::Receiver<PipewireCommandAudio>) {
        let (sender, receiver) = pw::channel::channel::<PipewireCommandAudio>();

        (
            PipewireInstanceAudio {
                channel: sender,
                audio_sinks: Arc::new(RwLock::new(HashMap::new())),
                audio_streams: Arc::new(RwLock::new(HashMap::new())),
            }, 
            receiver
        )
    }
    pub (crate) fn start<'a>(
        &self,
        receiver: pw::channel::Receiver<PipewireCommandAudio>,
        mainloop: &'a MainLoopRc,
        context: ContextRc,
        core: CoreRc,
        registry: RegistryRc,
    ) -> Result<PipewireInnerAudioProcess<'a>, pw::Error> {
        PipewireInnerAudioProcess::new(
            &self,
            receiver,
            mainloop,
            context,
            core,
            registry,
        )
    }

    pub fn clear_callback(&self) {
        let _ = self.channel.send(PipewireCommandAudio::SetAudioCallback(None));
    }
    pub fn set_callback(&self, cb: impl FnMut() + Send + Sync + 'static) {
        let _ = self.channel.send(PipewireCommandAudio::SetAudioCallback(Some(Box::new(cb))));
    }
    pub fn move_channel(&self, source: PipewireID, sink: Option<PipewireID>) {
        let _ = self.channel.send(PipewireCommandAudio::MoveAudio(source, sink));
    }
}


#[derive(Debug, Clone)]
pub struct PipewireAudioStream {
    pub id: PipewireID,
    pub pid: Option<PID>,
    pub routed_to: Option<(PipewireID, u32)>, // Stores the link being used, so when its closed, we mark as none.
}
#[derive(Debug, Clone)]
pub struct PipewireAudioSink {
    pub id: PipewireID,
    pub name: String,
    pub description: String,
}

pub struct PipewireInnerAudioProcess<'a> {
    _event_listener: pipewire::registry::Listener,
    _attached_receiver: pipewire::channel::AttachedReceiver<'a, PipewireCommandAudio>,
}

impl<'a> PipewireInnerAudioProcess<'a> {
    pub fn new(
        start: &PipewireInstanceAudio,
        receiver: pw::channel::Receiver<PipewireCommandAudio>,
        mainloop: &'a MainLoopRc,
        _context: ContextRc,
        _core: CoreRc,
        registry: RegistryRc,
    ) -> Result<Self, pw::Error> {
        let audio_callback: Arc<Mutex<Option<PwCBtype>>> = Arc::new(Mutex::new(None));

        let pid_connections: Arc<RwLock<HashMap<PipewireID, PID>>> = Arc::new(RwLock::new(HashMap::new()));
        let metadata: Arc<RwLock<Option<pw::metadata::Metadata>>> = Arc::new(RwLock::new(None));


        
        let event_listener = registry
            .add_listener_local()
            .global({
                let audio_callback = audio_callback.clone();
                let audio_streams = start.audio_streams.clone();
                let audio_sinks = start.audio_sinks.clone();
                let registry = registry.clone();
                let metadata = metadata.clone();
                move |global| {
                    let Some(props) = global.props else { return };

                    let try_audio_cb = || {
                        if let Ok(mut audio_callback_lock) = audio_callback.lock() {
                            if let Some(cb) = &mut *audio_callback_lock {
                                cb();
                            }
                        } else {
                            eprintln!("Audio callback poisoned!");
                        };
                    };

                    match global.type_ {
                        ObjectType::Client => {
                            let Some(pid) = props
                                .get("pipewire.sec.pid")
                                .and_then(|pid| pid.parse().ok())
                            else {
                                return;
                            };
                            let Ok(mut pid_connections_lock) = pid_connections.write() else {
                                eprintln!("Pipewire pid map poisoned!");
                                return;
                            };
                            pid_connections_lock.insert(global.id, pid);
                        }
                        ObjectType::Node => match props.get("media.class") {
                            Some("Stream/Output/Audio") => {
                                let Ok(pid_connections_lock) = pid_connections.read() else {
                                    eprintln!("Pipewire pid map poisoned!");
                                    return;
                                };
                                let Ok(mut audio_streams_lock) = audio_streams.write() else {
                                    eprintln!("Pipewire streams map poisoned!");
                                    return;
                                };

                                audio_streams_lock.insert(
                                    global.id,
                                    PipewireAudioStream {
                                        id: global.id,
                                        pid: props
                                            .get("client.id")
                                            .and_then(|id| id.parse().ok())
                                            .and_then(|id| pid_connections_lock.get(&id))
                                            .copied(),
                                        routed_to: None,
                                    },
                                );

                                try_audio_cb();
                            }
                            Some("Audio/Sink") => {
                                let Ok(mut audio_sinks_lock) = audio_sinks.write() else {
                                    eprintln!("Pipewire sinks map poisoned!");
                                    return;
                                };

                                let Some(name) = props.get("node.name") else {
                                    return;
                                };
                                let Some(description) = props.get("node.description") else {
                                    return;
                                };

                                audio_sinks_lock.insert(
                                    global.id,
                                    PipewireAudioSink {
                                        id: global.id,
                                        name: name.to_string(),
                                        description: description.to_string(),
                                    },
                                );

                                try_audio_cb();
                            }
                            _ => {}
                        },
                        ObjectType::Link => {
                            let Ok(mut audio_streams_lock) = audio_streams.write() else {
                                eprintln!("Pipewire streams map poisoned!");
                                return;
                            };

                            let Some(from) = props.get("link.output.node").and_then(|id| id.parse().ok())
                            else {
                                return;
                            };
                            let Some(to) = props.get("link.input.node").and_then(|id| id.parse().ok())
                            else {
                                return;
                            };

                            let Some(modified_val) = audio_streams_lock.get_mut(&from) else {
                                return;
                            };
                            modified_val.routed_to = Some((to, global.id));

                            try_audio_cb();
                        }
                        ObjectType::Metadata => {
                            if props.get("metadata.name") == Some("default") {
                                let Ok(mut metadata) = metadata.write()
                                else {
                                    eprintln!("Metadata registry poisoned!");
                                    return;
                                };

                                match registry.bind(global) {
                                    Ok(new_metadata) => {
                                        *metadata = Some(new_metadata);
                                    }
                                    Err(err) => eprintln!("Failed to bind default metadata: {err}"),
                                }
                            }
                        }
                        _ => {}
                    }
                }
            })
            .global_remove({
                let audio_streams = start.audio_streams.clone();
                let audio_sinks = start.audio_sinks.clone();
                move |global| {
                    let Ok(mut audio_streams_lock) = audio_streams.write() else {
                        eprintln!("Pipewire streams map poisoned!");
                        return;
                    };
                    let Ok(mut audio_sinks_lock) = audio_sinks.write() else {
                        eprintln!("Pipewire sinks map poisoned!");
                        return;
                    };
                    if audio_streams_lock.remove(&global).is_some() {
                        return;
                    };
                    audio_streams_lock.iter_mut().for_each(|(_, st)| {
                        if let Some(routed_to) = st.routed_to
                            && (routed_to.0 == global || routed_to.1 == global)
                        {
                            st.routed_to = None;
                        }
                    });

                    if audio_sinks_lock.remove(&global).is_some() {
                        return;
                    };
                }
            })
            .register();

        let attached_receiver = receiver.attach(mainloop.loop_(), {
            let audio_callback = audio_callback.clone();
            let audio_sinks = start.audio_sinks.clone();
            let metadata = metadata.clone();
            move |cmd| {
                match cmd {
                    PipewireCommandAudio::SetAudioCallback(cb) => {
                        if let Ok(mut cb_cur) = audio_callback.lock() {
                            *cb_cur = cb;
                        } else {
                            eprintln!("Callback locked");
                        }
                    }
                    PipewireCommandAudio::MoveAudio(stream_id, sink_id_opt) => {
                        let Ok(metadata_locked) = metadata.read() else {
                            eprintln!("Metadata locked");
                            return;
                        };

                        let Some(ref metadata_inside) = *metadata_locked else {
                            eprintln!("Metadata not set yet");
                            return;
                        };

                        let Some(sink_id) = sink_id_opt else {
                            metadata_inside.set_property(stream_id, "target.object", None, None);
                            return;
                        };

                        let sink_name = match audio_sinks
                            .read()
                            .ok()
                            .and_then(|sinks| sinks.get(&sink_id).map(|sink| sink.name.clone()))
                        {
                            Some(name) => name,
                            None => {
                                eprintln!("Unknown audio sink: {sink_id}");
                                return;
                            }
                        };

                        metadata_inside.set_property(
                            stream_id,
                            "target.object",
                            Some("Spa:String"),
                            Some(&sink_name),
                        );
                    }
                }
            }
        });

        Ok(Self {
            _event_listener: event_listener,
            _attached_receiver: attached_receiver,
        })
    }
}