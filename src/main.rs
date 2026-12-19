mod app;
mod handler;
mod input;
mod launch;
mod layout;
mod paths;
mod profiles;
mod session;
mod util;
mod audio_video;
mod unshare;
mod log;

#[cfg(feature = "remote")]
mod remote;

use eframe::egui::{self, FontData, FontInsert, InsertFontFamily};
use eframe::egui_glow::GlutinApiPreference;
use winit::monitor::MonitorHandle;

use crate::app::*;
use crate::handler::Handler;
use crate::paths::PATH_PARTY;
use crate::profiles::remove_guest_profiles;
use crate::util::*;
use crate::audio_video::egl::EglApi;
use crate::log::init_logging_dup;

fn main() -> eframe::Result {
    let _ = init_logging_dup(std::path::PathBuf::from("/tmp/PARTYDECK_LOG.txt")); // TODO replace with rotating logs.

    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|arg| arg == "--help") {
        println!("{}", USAGE_TEXT);
        std::process::exit(0);
    }

    let mut exec = String::new();
    let mut execargs = String::new();
    if let Some(exec_index) = args.iter().position(|arg| arg == "--exec") {
        if let Some(next_arg) = args.get(exec_index + 1) {
            exec = next_arg.clone();
        } else {
            eprintln!("{}", USAGE_TEXT);
            std::process::exit(1);
        }
    }
    if let Some(execargs_index) = args.iter().position(|arg| arg == "--args") {
        if let Some(next_arg) = args.get(execargs_index + 1) {
            execargs = next_arg.clone();
        } else {
            eprintln!("{}", USAGE_TEXT);
            std::process::exit(1);
        }
    }

    let handler_lite = if !exec.is_empty() {
        Some(Handler::from_cli(&exec, &execargs))
    } else {
        None
    };

    let fullscreen = args.iter().any(|arg| arg == "--fullscreen");

    std::fs::create_dir_all(PATH_PARTY.join("handlers"))
        .expect("Failed to create handlers directory");
    std::fs::create_dir_all(PATH_PARTY.join("profiles"))
        .expect("Failed to create profiles directory");
    if !PATH_PARTY.join("goldberg_data").exists() {
        std::fs::create_dir_all(PATH_PARTY.join("goldberg_data/steam_settings"))
            .expect("Failed to create goldberg data!");
        std::fs::write(PATH_PARTY.join("goldberg_data/steam_settings/auto_accept_invite.txt"), "").expect("failed to create auto_accept_invite.txt");
        std::fs::write(PATH_PARTY.join("goldberg_data/steam_settings/auto_send_invite.txt"), "").expect("failed to create auto_send_invite.txt");
    }

    remove_guest_profiles().unwrap();
    clear_tmp().unwrap();



    let wayland = ["WAYLAND_DISPLAY", "WAYLAND_SOCKET"]
        .iter()
        .any(|var| std::env::var(var).is_ok_and(|value| !value.is_empty()));

    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1080.0, 540.0])
            .with_min_inner_size([640.0, 360.0])
            .with_fullscreen(fullscreen)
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

    println!("[partydeck] Starting eframe app...");

    eframe::run_native(
        "PartyDeck",
        options,
        Box::new(|cc| {

            // Hacky, but they removed this code, so I had to add it.
            cc.egui_ctx.add_font(FontInsert::new("EMOJI_ICON", FontData::from_static(epaint_default_fonts::EMOJI_ICON), vec![
                InsertFontFamily {
                    family: egui::FontFamily::Proportional,
                    priority: egui::epaint::text::FontPriority::Lowest,
                },
                InsertFontFamily {
                    family: egui::FontFamily::Monospace,
                    priority: egui::epaint::text::FontPriority::Lowest,
                },
            ]));
            cc.egui_ctx.add_font(FontInsert::new("NOTO_EMOJI_REGULAR", FontData::from_static(epaint_default_fonts::NOTO_EMOJI_REGULAR), vec![
                InsertFontFamily {
                    family: egui::FontFamily::Proportional,
                    priority: egui::epaint::text::FontPriority::Lowest,
                },
                InsertFontFamily {
                    family: egui::FontFamily::Monospace,
                    priority: egui::epaint::text::FontPriority::Lowest,
                },
            ]));
            // cc.egui_ctx.font
            // cc.egui_ctx.add_font(epaint_default_fonts::EMOJI_ICON);
            // cc.egui_ctx.add_font(epaint_default_fonts::NOTO_EMOJI_REGULAR);

            // From egui_winit
            // pub fn screen_size_in_pixels(window: &Window) -> egui::Vec2 {
            // pub fn pixels_per_point(egui_ctx: &egui::Context, window: &Window) -> f32 {

            let winit_window = cc.winit_window().unwrap();

            println!("{:?}", winit_window.available_monitors().collect::<Vec<MonitorHandle>>());

            let scale = match fullscreen {
                true => winit_window.outer_size().height as f64 / 560.0 / winit_window.scale_factor(),
                false => 1.3,
            } as f32;

    

            // This gives us image support:
            egui_extras::install_image_loaders(&cc.egui_ctx);
            cc.egui_ctx.set_zoom_factor(scale);

            let gl = cc.gl.clone().expect("GL context invalid");
            let get_proc_address = cc.get_proc_address.clone().expect("GL proc context invalid");

            // Construct the shared EGL API from get_proc_address.
            // All EGL symbols (core + extensions) are resolved through the
            // same callback eframe itself uses to build its GL context.
            let egl = std::sync::Arc::new(
                EglApi::new(gl, &get_proc_address).expect("Failed to initialize EGL"),
            );

            Ok(Box::<PartyApp>::new(PartyApp::new(
                cc.egui_ctx.clone(),
                winit_window.clone(),
                handler_lite,
                fullscreen,
                egl,
            )))
        }),
    )
}

static USAGE_TEXT: &str = r#"
Usage: partydeck [OPTIONS]

Options:
    --exec <executable>   Execute the specified executable in splitscreen. If this isn't specified, PartyDeck will launch in the regular GUI mode.
    --args [args]         Specify arguments for the executable to be launched with. Must be quoted if containing spaces.
    --fullscreen          Start the GUI in fullscreen mode
"#;
