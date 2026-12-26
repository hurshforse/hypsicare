//! `hypsicare`: the Hypsicare GUI.
//!
//! See [`hypsicare_app::cli`] for the options. With `--screenshot` no window is opened and no display
//! server is needed.

#![forbid(unsafe_code)]

use hypsicare_app::app::{AppInit, HypsicareApp, LOGO_PNG};
use hypsicare_app::cli::{Cli, Mode, help_text};
use hypsicare_app::headless::write_screenshot;
use hypsicare_app::theme::ThemePreference;
use hypsicare_core::{Paths, RealCommandRunner};
use std::process::ExitCode;

/// The Wayland app id and X11 class.
const APP_ID: &str = "org.hypsicare.Hypsicare";

fn resolve_paths(cli: &Cli) -> Result<Paths, String> {
    match &cli.home {
        Some(h) => Ok(Paths::under(h)),
        None => Paths::from_env().map_err(|e| format!("cannot work out where to keep data: {e}")),
    }
}

fn window_icon() -> Option<egui::IconData> {
    let img = image::load_from_memory_with_format(LOGO_PNG, image::ImageFormat::Png).ok()?.to_rgba8();
    let (width, height) = img.dimensions();
    Some(egui::IconData { rgba: img.into_raw(), width, height })
}

fn init_from(cli: &Cli, paths: Paths) -> AppInit {
    let mut init = AppInit::new(paths);
    init.demo = cli.demo;
    init.view = cli.view;
    init.session = cli.session.clone();
    // `system` is not a theme to force: it is followed (window) or resolves to dark (screenshot, demo).
    match cli.theme {
        Some(ThemePreference::System) => init.follow_system = true,
        Some(p) => init.theme = Some(p.resolve(None)),
        None => {}
    }
    init.scale = cli.scale;
    init
}

fn main() -> ExitCode {
    let cli = match Cli::parse_os(std::env::args_os().skip(1)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("hypsicare: {e}");
            return ExitCode::from(2);
        }
    };
    match cli.mode.clone() {
        Mode::Version => {
            println!("hypsicare {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Mode::Help => {
            print!("{}", help_text());
            ExitCode::SUCCESS
        }
        Mode::Screenshot { view, out, width, height } => {
            let paths = match resolve_paths(&cli) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("hypsicare: {e}");
                    return ExitCode::FAILURE;
                }
            };
            match write_screenshot(
                init_from(&cli, paths),
                view,
                (width, height),
                cli.theme.map(|p| p.resolve(None)),
                &out,
            ) {
                Ok(()) => {
                    println!("{}", out.display());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("hypsicare: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        Mode::Window => run_window(&cli),
    }
}

/// eframe's defaults, with the adapter's own limits and the format-feature flag that Hypsi Bench needs to ask
/// which MSAA counts a texture format supports (the same device request `hypsicare-gpu` makes for its own
/// headless device).
fn window_wgpu_options() -> eframe::egui_wgpu::WgpuConfiguration {
    use eframe::egui_wgpu::{WgpuConfiguration, WgpuSetup, WgpuSetupCreateNew};
    let mut setup = WgpuSetupCreateNew::without_display_handle();
    let default = std::sync::Arc::clone(&setup.device_descriptor);
    setup.device_descriptor = std::sync::Arc::new(move |adapter| {
        let mut d = default(adapter);
        d.required_features |= adapter.features() & eframe::wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES;
        d.required_limits = adapter.limits();
        d
    });
    WgpuConfiguration { wgpu_setup: WgpuSetup::CreateNew(setup), ..Default::default() }
}

fn run_window(cli: &Cli) -> ExitCode {
    let paths = match resolve_paths(cli) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("hypsicare: {e}");
            return ExitCode::FAILURE;
        }
    };
    // the process table is read through files that stay open
    hypsicare_collect::raise_open_file_limit();
    let (min_w, min_h) = hypsicare_app::theme::MIN_WINDOW;
    let (first_w, first_h) = hypsicare_app::theme::FIRST_WINDOW;
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Hypsicare")
        .with_app_id(APP_ID)
        .with_inner_size([first_w, first_h])
        // eframe would clamp to the screen size at a rounded-up scale factor, which halves the window on a
        // fractionally scaled screen; the application fits the window itself once the real scale is known
        .with_clamp_size_to_monitor_size(false)
        .with_min_inner_size([min_w, min_h]);
    if let Some(icon) = window_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Wgpu,
        wgpu_options: window_wgpu_options(),
        ..Default::default()
    };
    let mut init = init_from(cli, paths);
    // Only a real window asks the desktop for its colour scheme.
    if !cli.demo {
        init.desktop = Some(std::sync::Arc::new(RealCommandRunner));
    }
    let result = eframe::run_native(
        "Hypsicare",
        options,
        Box::new(move |cc| {
            let mut init = init;
            // Hypsi Bench renders on the window's own device and shows the picture inside egui.
            init.render_state = cc.wgpu_render_state.clone();
            Ok(Box::new(HypsicareApp::new(&cc.egui_ctx, init)))
        }),
    );
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("hypsicare: the window could not be opened: {e}");
            ExitCode::FAILURE
        }
    }
}
