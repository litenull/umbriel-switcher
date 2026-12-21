mod config;
mod demo;
mod desktop;
mod input;
mod render;
mod switcher;
mod umbriel;
mod wayland;

use clap::Parser;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use config::{Config, SortMode, TriggerKey};

#[derive(Debug, Parser)]
#[command(
    name = "umbriel-switcher",
    version,
    about = "Instant Right-Super rcmd-style visual window switcher with live previews for Umbriel"
)]
struct Cli {
    /// Path to config.toml (defaults to ~/.config/umbriel-switcher/config.toml)
    #[arg(long)]
    config: Option<PathBuf>,

    /// Hold duration in milliseconds before showing the switcher HUD
    #[arg(long)]
    hold_ms: Option<u64>,

    /// Trigger key: right_super (default), left_super, right_alt, both_super
    #[arg(long)]
    key: Option<String>,

    /// Card sort order: app, workspace, mru
    #[arg(long)]
    sort: Option<String>,

    /// Open the HUD once immediately (without waiting for the trigger key), switch/cancel, and exit
    #[arg(long)]
    once: bool,

    /// Render a live preview PNG of the HUD (with real window captures) and exit
    #[arg(long)]
    dump_preview: Option<PathBuf>,

    /// Optional letter to pre-select when using --dump-preview (e.g. --preview-key s)
    #[arg(long)]
    preview_key: Option<char>,

    /// Render animated demo frames with dummy apps into a directory (for GIF encoding)
    #[arg(long)]
    render_demo_frames: Option<PathBuf>,
}

static STOP_FLAG: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_sig: libc::c_int) {
    STOP_FLAG.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    unsafe {
        libc::signal(libc::SIGINT, handle_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, handle_signal as *const () as libc::sighandler_t);
    }
}

fn main() {
    install_signal_handlers();

    // Ensure Umbriel submap is always cleaned up on panic
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        umbriel::force_reset_submap();
        prev_hook(info);
    }));

    let cli = Cli::parse();
    let mut cfg = Config::load(cli.config.as_deref());

    if let Some(ms) = cli.hold_ms {
        cfg.hold_delay_ms = ms;
    }
    if let Some(ref key_str) = cli.key {
        match TriggerKey::from_cli(key_str) {
            Some(k) => cfg.trigger_key = k,
            None => {
                eprintln!("umbriel-switcher: unknown --key '{key_str}' (use right_super, left_super, right_alt, both_super)");
                std::process::exit(2);
            }
        }
    }
    if let Some(ref sort_str) = cli.sort {
        cfg.sort_mode = match sort_str.to_ascii_lowercase().as_str() {
            "app" | "alpha" => SortMode::App,
            "workspace" | "ws" => SortMode::Workspace,
            "mru" | "recent" => SortMode::Mru,
            other => {
                eprintln!("umbriel-switcher: unknown --sort '{other}' (use app, workspace, mru)");
                std::process::exit(2);
            }
        };
    }

    if let Some(ref frames_dir) = cli.render_demo_frames {
        if let Err(e) = demo::render_demo_frames(frames_dir) {
            eprintln!("umbriel-switcher: {e}");
            std::process::exit(1);
        }
        return;
    }

    if let Some(ref png_path) = cli.dump_preview {
        if let Err(e) = wayland::dump_preview_png(cfg, png_path, cli.preview_key) {
            eprintln!("umbriel-switcher: {e}");
            std::process::exit(1);
        }
        return;
    }

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bridge = Arc::clone(&stop);
    std::thread::spawn(move || {
        while !STOP_FLAG.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        stop_bridge.store(true, Ordering::SeqCst);
    });

    if let Err(e) = wayland::run_daemon(cfg, cli.once, stop) {
        umbriel::reset_submap();
        eprintln!("umbriel-switcher: {e}");
        std::process::exit(1);
    }
    umbriel::reset_submap();
}
