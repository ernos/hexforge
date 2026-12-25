mod plugin;
mod theme;
mod ui;

use std::path::PathBuf;

use gtk::gdk;
use gtk::gdk_pixbuf;
use gtk::prelude::*;
use gtk::{Application, ApplicationWindow};

const APP_ID: &str = "io.hexforge.HexForge";
/// Application icon, embedded at compile time so the binary is self-contained
/// (mirrors how built-in themes are embedded via `include_str!`).
const ICON_PNG: &[u8] = include_bytes!("../icons/icon.png");

/// Decodes the embedded PNG into a `gdk::Texture` suitable for the window
/// icon. Returns `None` rather than panicking if the icon cannot be decoded,
/// so a broken/absent icon never prevents the editor from starting.
fn window_icon_texture() -> Option<gdk::Texture> {
    let loader = gdk_pixbuf::PixbufLoader::new();
    if loader.write(ICON_PNG).is_err() || loader.close().is_err() {
        return None;
    }
    let pixbuf = loader.pixbuf()?;
    let texture = gdk::Texture::for_pixbuf(&pixbuf);
    // Wayland compositors that implement `xdg_toplevel_icon_v1` (e.g. KDE
    // Plasma) reject non-square icon buffers with a fatal protocol error, so
    // refuse to set a non-square icon rather than abort the whole app.
    if texture.width() != texture.height() {
        return None;
    }
    Some(texture)
}

fn main() -> glib::ExitCode {
    let args: Vec<_> = std::env::args_os().collect();
    if args.get(1).is_some_and(|arg| arg == "--self-test-m3") {
        let Some(path) = args.get(2) else {
            eprintln!("usage: hexforge --self-test-m3 FILE");
            return glib::ExitCode::FAILURE;
        };
        return match ui::AppState::self_test_m3(path.into()) {
            Ok(()) => {
                println!("M3 self-test passed");
                glib::ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("M3 self-test failed: {error}");
                glib::ExitCode::FAILURE
            }
        };
    }

    let initial_file = initial_file_from_args(&args);
    let app = Application::builder().application_id(APP_ID).build();
    app.connect_activate(move |app| build_ui(app, initial_file.clone()));
    // Pass only argv[0] to GTK so a positional file argument is not rejected as
    // an unknown GTK option; we handle file opening ourselves.
    let argv0 = std::env::args()
        .next()
        .unwrap_or_else(|| "hexforge".to_owned());
    app.run_with_args(&[argv0.as_str()])
}

fn initial_file_from_args(args: &[std::ffi::OsString]) -> Option<PathBuf> {
    initial_file_from_sources(
        args.get(1).map(PathBuf::from),
        std::env::var_os("HEXFORGE_TEST_FILE").map(Into::into),
    )
}

fn initial_file_from_sources(
    argv1: Option<PathBuf>,
    env_file: Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(path) = argv1 {
        if path.is_file() {
            return Some(path);
        }
    }
    env_file.filter(|path| path.is_file())
}

fn build_ui(app: &Application, initial_file: Option<PathBuf>) {
    let state = ui::AppState::new();
    let (width, height) = state.window_size();
    let window = ApplicationWindow::builder()
        .application(app)
        .title("HexForge")
        .default_width(width)
        .default_height(height)
        .resizable(true)
        .build();
    window.set_child(Some(&ui::build_main_window_with_path(
        &window,
        state,
        initial_file,
    )));
    if let Some(icon) = window_icon_texture() {
        // The window's surface (a `gdk::Toplevel`) only exists once the widget
        // is realized, so set the icon list from the realize handler.
        window.connect_realize(move |window| {
            if let Some(surface) = window.surface() {
                if let Some(toplevel) = surface.downcast_ref::<gdk::Toplevel>() {
                    toplevel.set_icon_list(std::slice::from_ref(&icon));
                }
            }
        });
    }
    window.present();
}

#[cfg(test)]
mod tests {
    use super::initial_file_from_sources;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("hexforge-{name}-{nanos}"))
    }

    #[test]
    fn argv1_file_is_selected() {
        let path = temp_path("argv1-file");
        std::fs::write(&path, b"abc").unwrap();
        let selected = initial_file_from_sources(Some(path.clone()), None);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(selected, Some(path));
    }

    #[test]
    fn argv1_non_file_falls_back_to_env_file() {
        let env_path = temp_path("argv1-env-fallback");
        std::fs::write(&env_path, b"env").unwrap();
        let missing = temp_path("argv1-missing");
        let _ = std::fs::remove_file(&missing);
        let selected = initial_file_from_sources(Some(missing), Some(env_path.clone()));
        std::fs::remove_file(&env_path).unwrap();
        assert_eq!(selected, Some(env_path));
    }

    #[test]
    fn argv1_file_takes_precedence_over_env() {
        let argv_path = temp_path("argv1-precedence-argv");
        let env_path = temp_path("argv1-precedence-env");
        std::fs::write(&argv_path, b"argv").unwrap();
        std::fs::write(&env_path, b"env").unwrap();
        let selected = initial_file_from_sources(Some(argv_path.clone()), Some(env_path.clone()));
        std::fs::remove_file(&argv_path).unwrap();
        std::fs::remove_file(&env_path).unwrap();
        assert_eq!(selected, Some(argv_path));
    }

    #[test]
    fn no_file_selected_when_neither_source_is_file() {
        let missing = temp_path("argv1-none");
        let _ = std::fs::remove_file(&missing);
        let selected = initial_file_from_sources(Some(missing.clone()), Some(missing));
        assert_eq!(selected, None);
    }
}
