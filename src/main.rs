mod app;
mod audio_video;
mod handler;
mod input;
mod launch;
mod layout;
mod log;
mod paths;
mod profiles;
mod session;
mod unshare;
mod util;

#[cfg(feature = "remote")]
mod remote;

use eframe::egui::{self, FontData, FontInsert, InsertFontFamily};
use eframe::egui_glow::GlutinApiPreference;

use std::error::Error;
use std::path::PathBuf;

use crate::app::*;
use crate::audio_video::egl::EglApi;
use crate::handler::Handler;
use crate::log::init_logging_dup;
use crate::paths::PATH_PARTY;
use crate::profiles::remove_guest_profiles;
use crate::util::*;

use clap::Parser;

#[derive(Parser)]
struct Cli {
    /// Automatically build a simple handler for an executable. If this isn't specified, PartyDeck will launch in the regular GUI mode.
    #[arg(long, value_name = "executable")]
    exec: Option<String>,

    /// Specify arguments for the executable to be launched with. Must be quoted if containing spaces.
    #[arg(long, value_name = "args", default_value = "", allow_hyphen_values = true)]
    args: String,

    /// Open to a specific handler. Takes either an installed handler's name or a handler.json path
    #[arg(long, value_name = "handler", conflicts_with = "exec")]
    handler: Option<String>,

    /// Start the GUI in fullscreen mode
    #[arg(long)]
    fullscreen: bool,

    /// Launch PartyDeck inside of a KWin session
    #[arg(long)]
    kwin: bool,
}

/// Resolve a handler from CLI input: either a handler.json path, a handler directory, 
/// or an installed handler's directory name or display name.
fn resolve_handler(spec: &str) -> Result<Handler, Box<dyn Error>> {
    let path = PathBuf::from(spec);
    // From json file
    if path.is_file() {
        return Handler::from_json(&path);
    }
    // From handler dir
    if path.join("handler.json").is_file() {
        return Handler::from_json(&path.join("handler.json"));
    }
    // From installed handler dir name
    let mut handlers = handler::scan_handlers();
    if let Some(h) = handlers.iter().find(|h| h.handler_dir_name() == spec) {
        return Ok(h.clone());
    }
    // From installed handler label
    handlers.retain(|h| h.name.eq_ignore_ascii_case(spec));
    match handlers.len() {
        0 => Err(format!("No handler file or installed handler named \"{spec}\"").into()),
        1 => Ok(handlers.remove(0)),
        _ => {
            let dirs: Vec<&str> = handlers.iter().map(|h| h.handler_dir_name()).collect();
            Err(format!(
                "Multiple handlers named '{spec}'; pass one of these instead: {}",
                dirs.join(", ")
            ).into())
        }
    }
}

fn main() -> eframe::Result {
    let _ = init_logging_dup(std::path::PathBuf::from("/tmp/PARTYDECK_LOG.txt")); // TODO replace with rotating logs.

    let cli = Cli::parse();

    let handler_exclusive = if let Some(exec) = &cli.exec {
        Some(Handler::from_cli(exec, &cli.args))
    } else if let Some(spec) = &cli.handler {
        let handler = resolve_handler(spec).unwrap_or_else(|err| {
            eprintln!("[partydeck] {err}");
            std::process::exit(1);
        });
        Some(handler)
    } else {
        None
    };


    std::fs::create_dir_all(PATH_PARTY.join("handlers"))
        .expect("Failed to create handlers directory");
    std::fs::create_dir_all(PATH_PARTY.join("profiles"))
        .expect("Failed to create profiles directory");
    if !PATH_PARTY.join("goldberg_data").exists() {
        std::fs::create_dir_all(PATH_PARTY.join("goldberg_data/steam_settings"))
            .expect("Failed to create goldberg data!");
        std::fs::write(
            PATH_PARTY.join("goldberg_data/steam_settings/auto_accept_invite.txt"),
            "",
        )
        .expect("failed to create auto_accept_invite.txt");
        std::fs::write(
            PATH_PARTY.join("goldberg_data/steam_settings/auto_send_invite.txt"),
            "",
        )
        .expect("failed to create auto_send_invite.txt");
    }

    remove_guest_profiles().unwrap();
    clear_tmp().unwrap();

    let wayland = ["WAYLAND_DISPLAY", "WAYLAND_SOCKET"]
        .iter()
        .any(|var| std::env::var(var).is_ok_and(|value| !value.is_empty()));

    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1080.0, 580.0])
            .with_min_inner_size([640.0, 360.0])
            .with_fullscreen(cli.fullscreen)
            .with_icon(
                eframe::icon_data::from_png_bytes(&include_bytes!("../res/icon.png")[..])
                    .expect("Failed to load icon"),
            ),
        renderer: eframe::Renderer::Glow,
        glow_options: eframe::egui_glow::GlowConfiguration {
            vsync: !wayland,
            api_preference: GlutinApiPreference::PreferEgl,
            ..Default::default()
        },
        clipboard_shortcuts: false,
        ..Default::default()
    };

    #[cfg(any(feature = "remote", feature="update"))]
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider().install_default().unwrap();

    println!("[partydeck] Starting eframe app...");

    eframe::run_native(
        "PartyDeck",
        options,
        Box::new(|cc| {
            // Hacky, but they removed this code, so I had to add it.
            cc.egui_ctx.add_font(FontInsert::new(
                "EMOJI_ICON",
                FontData::from_static(epaint_default_fonts::EMOJI_ICON),
                vec![
                    InsertFontFamily {
                        family: egui::FontFamily::Proportional,
                        priority: egui::epaint::text::FontPriority::Lowest,
                    },
                    InsertFontFamily {
                        family: egui::FontFamily::Monospace,
                        priority: egui::epaint::text::FontPriority::Lowest,
                    },
                ],
            ));
            cc.egui_ctx.add_font(FontInsert::new(
                "NOTO_EMOJI_REGULAR",
                FontData::from_static(epaint_default_fonts::NOTO_EMOJI_REGULAR),
                vec![
                    InsertFontFamily {
                        family: egui::FontFamily::Proportional,
                        priority: egui::epaint::text::FontPriority::Lowest,
                    },
                    InsertFontFamily {
                        family: egui::FontFamily::Monospace,
                        priority: egui::epaint::text::FontPriority::Lowest,
                    },
                ],
            ));

            let winit_window = cc.winit_window().unwrap();

            let scale = match cli.fullscreen {
                true => {
                    winit_window.outer_size().height as f64 / 560.0 / winit_window.scale_factor()
                }
                false => 1.3,
            } as f32;

            // This gives us image support:
            egui_extras::install_image_loaders(&cc.egui_ctx);
            cc.egui_ctx.set_zoom_factor(scale);

            let gl = cc.gl.clone().expect("GL context invalid");
            let get_proc_address = cc
                .get_proc_address
                .clone()
                .expect("GL proc context invalid");

            // Construct the shared EGL API from get_proc_address.
            // All EGL symbols (core + extensions) are resolved through the
            // same callback eframe itself uses to build its GL context.
            let egl = std::sync::Arc::new(
                EglApi::new(gl, &get_proc_address).expect("Failed to initialize EGL"),
            );

            Ok(Box::<PartyApp>::new(PartyApp::new(
                cc.egui_ctx.clone(),
                winit_window.clone(),
                handler_exclusive,
                cli.fullscreen,
                egl,
            )))
        }),
    )
}