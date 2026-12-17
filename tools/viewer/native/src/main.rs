#![cfg(not(target_arch = "wasm32"))]

use std::{
    env,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

use clap::{App as ClapApp, Arg};
use ldraw::{
    color::ColorCatalog,
    document::MultipartDocument,
    library::{DocumentLoader, LibraryLoader, PartCache},
    resolvers::local::LocalLoader,
};
use viewer_common::{App, HdrSettings, RenderingMode, SurfaceError};
use winit::{event, event_loop::EventLoop, window::WindowBuilder};

async fn main_loop<L: LibraryLoader + 'static>(
    document: MultipartDocument,
    colors: ColorCatalog,
    dependency_loader: Rc<L>,
    mode: RenderingMode,
    hdr: Option<HdrSettings>,
) {
    let evloop = EventLoop::new().unwrap();
    let window = WindowBuilder::new()
        .with_title("ldraw.rs demo")
        .build(&evloop)
        .unwrap();

    let main_window_id = window.id();

    let mut app = match App::new(
        Arc::new(window),
        dependency_loader,
        Rc::new(colors),
        true,
        mode,
        hdr,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            panic!("Could not initialize app: {e}");
        }
    };
    if hdr.is_some() {
        if app.is_hdr() {
            println!("HDR output enabled.");
        } else if mode == RenderingMode::Standard {
            println!("HDR output is not supported by this surface; using SDR.");
        } else {
            println!("HDR output is only used by the standard pipeline; using SDR.");
        }
    }
    let cache = Arc::new(RwLock::new(PartCache::new()));
    app.set_document(cache, &document, &|alias, result| {
        match result {
            Ok(()) => {
                println!("Loaded part {}.", alias);
            }
            Err(e) => {
                println!("Could not load part {}: {}", alias, e);
            }
        };
    })
    .await
    .unwrap();

    let started = Instant::now();

    let mut total_duration = 0;
    let mut frames = 0;
    let mut now = started;

    let _ = evloop.run(move |event, target| match event {
        event::Event::WindowEvent { window_id, event } if window_id == main_window_id => {
            match event {
                event::WindowEvent::CloseRequested => {
                    target.exit();
                }
                event::WindowEvent::RedrawRequested => {
                    app.animate(started.elapsed().as_millis() as f32 / 1000.0);
                    match app.render() {
                        Ok(duration) => {
                            total_duration += duration.as_millis();
                            frames += 1;

                            if now.elapsed() > Duration::from_secs(1) {
                                println!(
                                    "{} frames per second. {} msecs per frame.",
                                    frames,
                                    total_duration as f32 / frames as f32
                                );

                                now = Instant::now();
                                frames = 0;
                                total_duration = 0;
                            }
                        }
                        Err(SurfaceError::Lost | SurfaceError::Outdated) => {
                            app.resize(app.size);
                        }
                        Err(SurfaceError::Timeout) => {
                            println!("Surface timeout");
                        }
                        Err(SurfaceError::Other) => {
                            println!("Unrecognized surface error");
                        }
                    }
                }
                event => {
                    app.handle_window_event(event, started.elapsed().as_millis() as f32 / 1000.0);
                }
            }
        }
        event::Event::AboutToWait => {
            app.request_redraw();
        }
        _ => (),
    });
}

#[tokio::main]
async fn main() {
    let matches = ClapApp::new("viewer")
        .about("LDraw Model Viewer")
        .arg(
            Arg::with_name("ldraw_dir")
                .long("ldraw-dir")
                .value_name("PATH_OR_URL")
                .takes_value(true)
                .help("Path or URL to LDraw directory"),
        )
        .arg(
            Arg::with_name("low-spec")
                .long("low-spec")
                .help("Use the low-spec rendering pipeline"),
        )
        .arg(
            Arg::with_name("hdr")
                .long("hdr")
                .help("Present in HDR (scRGB / EDR) when the display supports it"),
        )
        .arg(
            Arg::with_name("hdr-paper-white")
                .long("hdr-paper-white")
                .takes_value(true)
                .value_name("NITS")
                .requires("hdr")
                .help("HDR brightness of diffuse white [default: 203]"),
        )
        .arg(
            Arg::with_name("hdr-peak")
                .long("hdr-peak")
                .takes_value(true)
                .value_name("NITS")
                .requires("hdr")
                .help("HDR brightness highlights roll off towards [default: 1000]"),
        )
        .arg(
            Arg::with_name("file")
                .takes_value(true)
                .required(true)
                .value_name("PATH_OR_URL")
                .help("Path or URL to model file"),
        )
        .get_matches();

    let ldrawdir = match matches.value_of("ldraw_dir") {
        Some(v) => v.to_string(),
        None => match env::var("LDRAWDIR") {
            Ok(v) => v,
            Err(_) => {
                panic!("--ldraw-dir option or LDRAWDIR environment variable is required.");
            }
        },
    };

    let path = String::from(matches.value_of("file").expect("Path is required"));
    let mode = if matches.is_present("low-spec") {
        RenderingMode::LowSpec
    } else {
        RenderingMode::Standard
    };

    let hdr = matches.is_present("hdr").then(|| {
        let defaults = HdrSettings::default();
        let nits = |name: &str, default: f32| {
            matches.value_of(name).map_or(default, |v| {
                v.parse::<f32>()
                    .unwrap_or_else(|_| panic!("--{name} must be a number"))
            })
        };
        HdrSettings {
            paper_white_nits: nits("hdr-paper-white", defaults.paper_white_nits),
            peak_nits: nits("hdr-peak", defaults.peak_nits),
        }
    });

    let ldraw_path = PathBuf::from(&ldrawdir);
    let document_base_path = PathBuf::from(&path).parent().map(PathBuf::from);
    let loader = LocalLoader::new(Some(ldraw_path), document_base_path);

    let colors = loader.load_colors().await.unwrap();

    let path_local = PathBuf::from(&path);
    let document = loader.load_document(&path_local, &colors).await.unwrap();

    main_loop(document, colors, Rc::new(loader), mode, hdr).await;
}
