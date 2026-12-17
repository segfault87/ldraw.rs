#![cfg(target_arch = "wasm32")]

extern crate console_error_panic_hook;

use std::{
    cell::RefCell,
    panic,
    rc::Rc,
    sync::{Arc, RwLock},
};

use gloo::events::EventListener;
use ldraw::{
    PartAlias,
    document::MultipartDocument,
    error::ResolutionError,
    library::{CacheCollectionStrategy, LibraryLoader, PartCache},
    parser::parse_multipart_document,
    resolvers::http::HttpLoader,
};
use reqwest::{Client, Url};
use tokio::io::BufReader;
use uuid::Uuid;
use viewer_common::{App, RenderingMode, State, SurfaceError};
use wasm_bindgen::{JsCast, prelude::*};
use wasm_bindgen_futures::spawn_local;
use web_sys::{
    HtmlButtonElement, HtmlCanvasElement, HtmlDivElement, HtmlInputElement, HtmlSelectElement,
    HtmlTextAreaElement,
};
use winit::{
    event, event_loop::EventLoop, platform::web::WindowBuilderExtWebSys, window::WindowBuilder,
};

// A huge mess. Needs refactoring.

const ANTIALIAS: bool = true;

fn log(s: &str, error: bool) {
    let window = web_sys::window().unwrap();
    let document = window.document().unwrap();
    let console = document.get_element_by_id("console-pane").unwrap();
    let node = document.create_element("p").unwrap();
    node.set_attribute(
        "class",
        match error {
            false => "log",
            true => "error",
        },
    )
    .unwrap();
    node.set_inner_html(s);
    console.prepend_with_node_1(&node).unwrap();
}

fn alert(s: &str) {
    let window = web_sys::window().unwrap();
    window.alert_with_message(s).unwrap();
}

macro_rules! console_log {
    ($($t:tt)*) => (log(&format_args!($($t)*).to_string(), false))
}

macro_rules! console_error {
    ($($t:tt)*) => (alert(&format_args!($($t)*).to_string()))
}

async fn fetch_raw_data(base_url: &Url, path: &String) -> Option<String> {
    let client = Client::new();

    let url = if path.starts_with("http://") || path.starts_with("https://") {
        Url::parse(path)
    } else {
        base_url.join(path)
    };

    let url = match url {
        Ok(e) => e,
        Err(err) => {
            alert(&format!("Could not build url {}: {}", path, err));
            return None;
        }
    };

    match client.get(url.clone()).send().await {
        Ok(e) => match e.text().await {
            Ok(e) => Some(e),
            Err(err) => {
                alert(&format!("Could not fetch from url {}: {}", url, err));
                None
            }
        },
        Err(err) => {
            alert(&format!("Could not make request to {}: {}", url, err));
            None
        }
    }
}

fn log_part_resolution(alias: PartAlias, result: Result<(), ResolutionError>) {
    match result {
        Ok(_) => {
            console_log!("Part {} loaded", alias);
        }
        Err(err) => {
            console_error!("Could not load part {}: {}", alias, err);
        }
    }
}

struct FrameStats {
    window_start: Option<f64>,
    frames: u32,
    cpu_ms: f64,
}

impl FrameStats {
    const WINDOW_MS: f64 = 500.0;

    fn new() -> Self {
        Self {
            window_start: None,
            frames: 0,
            cpu_ms: 0.0,
        }
    }

    fn record(&mut self, now: f64, cpu_ms: f64) -> Option<(f64, f64, f64)> {
        let Some(start) = self.window_start else {
            self.window_start = Some(now);
            return None;
        };
        self.frames += 1;
        self.cpu_ms += cpu_ms;
        let elapsed = now - start;
        if elapsed < Self::WINDOW_MS {
            return None;
        }
        let frames = f64::from(self.frames);
        let result = (
            elapsed / frames,
            frames * 1000.0 / elapsed,
            self.cpu_ms / frames,
        );
        self.window_start = Some(now);
        self.frames = 0;
        self.cpu_ms = 0.0;
        Some(result)
    }

    fn reset(&mut self) {
        *self = Self::new();
    }
}

fn set_low_spec_query(low_spec: bool) {
    let window = web_sys::window().unwrap();
    let Ok(href) = window.location().href() else {
        return;
    };
    let Ok(mut url) = Url::parse(&href) else {
        return;
    };
    let pairs = url
        .query_pairs()
        .filter(|(key, _)| key != "lowspec")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect::<Vec<_>>();
    url.set_query(None);
    if !pairs.is_empty() || low_spec {
        let mut query = url.query_pairs_mut();
        query.extend_pairs(pairs);
        if low_spec {
            query.append_key_only("lowspec");
        }
    }
    if let Ok(history) = window.history() {
        let _ = history.replace_state_with_url(&JsValue::NULL, "", Some(url.as_str()));
    }
}

#[wasm_bindgen]
pub async fn run(path: JsValue) -> JsValue {
    panic::set_hook(Box::new(console_error_panic_hook::hook));

    let web_window = web_sys::window().expect("No window exists.");
    let web_document = web_window.document().expect("No document exists.");
    let body = web_document.get_element_by_id("body").unwrap();
    let canvas = web_document
        .get_element_by_id("main_canvas")
        .unwrap()
        .dyn_into::<HtmlCanvasElement>()
        .unwrap();
    canvas.set_width(body.client_width() as u32);
    canvas.set_height(body.client_height() as u32);

    let event_loop = EventLoop::new().unwrap();
    let builder = WindowBuilder::new()
        .with_title("ldraw.rs demo")
        .with_inner_size(winit::dpi::LogicalSize {
            width: body.client_width() as u32,
            height: body.client_height() as u32,
        })
        .with_canvas(Some(canvas));

    let window = builder.build(&event_loop).unwrap();

    let canvas = web_document
        .get_element_by_id("main_canvas")
        .unwrap()
        .dyn_into::<HtmlCanvasElement>()
        .unwrap();

    let document_view = web_document
        .get_element_by_id("document")
        .unwrap()
        .dyn_into::<HtmlTextAreaElement>()
        .unwrap();

    let mut location = Url::parse(&web_window.location().href().unwrap()).unwrap();
    location.set_fragment(None);
    // `?lowspec` selects the low-spec pipeline.
    let mode = if location.query_pairs().any(|(key, _)| key == "lowspec") {
        RenderingMode::LowSpec
    } else {
        RenderingMode::Standard
    };

    let loader = Rc::new(HttpLoader::new(
        Some(location.join("ldraw/").unwrap()),
        Some(location.clone()),
    ));

    let colors = match loader.load_colors().await {
        Ok(e) => Rc::new(e),
        Err(err) => {
            console_error!("Could not open color definitions: {}", err);
            return JsValue::undefined();
        }
    };

    let main_window_id = window.id();
    let window = Arc::new(window);

    let app = match App::new(
        Arc::clone(&window),
        Rc::clone(&loader),
        Rc::clone(&colors),
        ANTIALIAS,
        mode,
        // web doesn't support HDR yet
        None,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            console_error!("Could not initialize the app: {e}");
            return JsValue::undefined();
        }
    };

    let app = Rc::new(RefCell::new(app));
    console_log!("Rendering context initialization done.");

    let cache = Arc::new(RwLock::new(PartCache::default()));

    app.borrow_mut().resize(winit::dpi::PhysicalSize {
        width: canvas.width(),
        height: canvas.height(),
    });

    let window = web_sys::window().unwrap();
    let perf = window.performance().unwrap();
    let start_time = perf.now();

    {
        let document_view = document_view.clone();
        if path.is_string() {
            let path = path.as_string().unwrap();
            let document_text = match fetch_raw_data(&location, &path).await {
                Some(v) => v,
                None => {
                    return JsValue::undefined();
                }
            };

            let document = match parse_multipart_document(
                &mut BufReader::new(document_text.as_bytes()),
                &colors,
            )
            .await
            {
                Ok(v) => v,
                Err(err) => {
                    console_error!("Could not parse document: {}", err);
                    return JsValue::undefined();
                }
            };

            let model_loader = app.borrow().model_loader();
            match model_loader
                .load(Arc::clone(&cache), &document, &log_part_resolution)
                .await
            {
                Ok(loaded) => app.borrow_mut().apply_document(loaded),
                Err(err) => console_error!("Could not load model: {}", err),
            }
            cache
                .write()
                .unwrap()
                .collect(CacheCollectionStrategy::Parts);

            let subparts = web_document.get_element_by_id("subparts").unwrap();
            subparts.set_inner_html("");

            let body = web_document.create_element("option").unwrap();
            body.set_attribute("value", "").unwrap();
            body.set_inner_html("Base Model");
            subparts.append_child(&body).unwrap();

            for (id, name) in app.borrow().get_subparts() {
                let subpart = web_document.create_element("option").unwrap();
                subpart.set_attribute("value", &format!("{}", id)).unwrap();
                subpart.set_inner_html(&format!("Subpart {} ({})", name, id));
                subparts.append_child(&subpart).unwrap();
            }

            let web_document = web_document.clone();
            let app = Rc::clone(&app);
            let closure = Closure::wrap(Box::new(move |_event: web_sys::Event| {
                let subparts = web_document.get_element_by_id("subparts").unwrap();
                let subparts = JsCast::dyn_ref::<HtmlSelectElement>(&subparts).unwrap();
                let value = subparts.value();

                app.borrow_mut().set_render_target(if value.is_empty() {
                    None
                } else {
                    Some(value.parse::<Uuid>().unwrap().into())
                });
            }) as Box<dyn FnMut(_)>);
            subparts
                .add_event_listener_with_callback("change", closure.as_ref().unchecked_ref())
                .unwrap();
            closure.forget();

            document_view.set_value(&document_text);
        }
    }

    let new_doc = Rc::new(RefCell::new(None));
    {
        let document_view = document_view.clone();
        let new_doc = Rc::clone(&new_doc);
        let colors = Rc::clone(&colors);
        let closure = Closure::wrap(Box::new(move |_event: web_sys::Event| {
            let document_view = document_view.clone();
            let new_doc = Rc::clone(&new_doc);
            let colors = Rc::clone(&colors);
            spawn_local(async move {
                let document_text = document_view.value();

                let document = match parse_multipart_document(
                    &mut BufReader::new(document_text.as_bytes()),
                    &colors,
                )
                .await
                {
                    Ok(v) => v,
                    Err(err) => {
                        console_error!("Could not parse document: {}", err);
                        return;
                    }
                };

                *new_doc.borrow_mut() = Some(document);
            });
        }) as Box<dyn FnMut(_)>);
        let submit_button = web_document.get_element_by_id("submit").unwrap();
        let submit_button = JsCast::dyn_ref::<HtmlButtonElement>(&submit_button).unwrap();
        submit_button
            .add_event_listener_with_callback("click", closure.as_ref().unchecked_ref())
            .unwrap();
        closure.forget();
    }

    {
        let toggle = web_document
            .get_element_by_id("low-spec")
            .unwrap()
            .dyn_into::<HtmlInputElement>()
            .unwrap();
        toggle.set_checked(mode == RenderingMode::LowSpec);
        let app = Rc::clone(&app);
        let toggle_ = toggle.clone();
        let closure = EventListener::new(&toggle, "change", move |_event| {
            let mode = if toggle_.checked() {
                RenderingMode::LowSpec
            } else {
                RenderingMode::Standard
            };
            app.borrow_mut().set_mode(mode);
            set_low_spec_query(mode == RenderingMode::LowSpec);
        });
        closure.forget();
    }

    {
        let window = web_sys::window().unwrap();
        let app = Rc::clone(&app);
        let closure = Closure::wrap(Box::new(move |_event: web_sys::UiEvent| {
            let app = &mut app.borrow_mut();
            canvas.set_width(canvas.client_width() as _);
            canvas.set_height(canvas.client_height() as _);
            app.resize(winit::dpi::PhysicalSize {
                width: canvas.client_width() as _,
                height: canvas.client_height() as _,
            });
        }) as Box<dyn FnMut(_)>);
        window
            .add_event_listener_with_callback("resize", closure.as_ref().unchecked_ref())
            .unwrap();
        closure.forget();
    }

    {
        let next_button = web_document.get_element_by_id("next-button").unwrap();
        let next_button = JsCast::dyn_ref::<HtmlDivElement>(&next_button).unwrap();
        let a = Rc::clone(&app);
        let closure = EventListener::new(next_button, "click", move |_event| {
            let window = web_sys::window().unwrap();
            let perf = window.performance().unwrap();

            a.borrow_mut()
                .advance(((perf.now() - start_time) / 1000.0) as f32);
        });
        closure.forget();
    }

    {
        let app = Rc::clone(&app);
        let new_doc = Rc::clone(&new_doc);
        let web_document = web_document.clone();
        let cache = Arc::clone(&cache);
        let mut frame_stats = FrameStats::new();
        let mut shown_mode = None;

        event_loop
            .run(move |event, _target| match event {
                event::Event::AboutToWait => {
                    app.borrow().request_redraw();
                }
                event::Event::WindowEvent { event, window_id } if window_id == main_window_id => {
                    match event {
                        event::WindowEvent::RedrawRequested => {
                            let mut app_ = app.borrow_mut();

                            app_.animate(((perf.now() - start_time) / 1000.0) as f32);
                            match app_.render() {
                                Ok(duration) => {
                                    let next_button =
                                        web_document.get_element_by_id("next-button").unwrap();
                                    let next_button =
                                        JsCast::dyn_ref::<HtmlDivElement>(&next_button).unwrap();
                                    if app_.state() == State::Step {
                                        next_button.set_class_name("active");
                                    } else {
                                        next_button.set_class_name("");
                                    }

                                    let mode = app_.mode();
                                    let low_spec = mode == RenderingMode::LowSpec;
                                    if shown_mode != Some(mode) {
                                        frame_stats.reset();
                                    }
                                    let timing = frame_stats
                                        .record(perf.now(), duration.as_secs_f64() * 1000.0);
                                    if timing.is_some() || shown_mode != Some(mode) {
                                        let timing = match timing {
                                            Some((frame_ms, fps, cpu_ms)) => format!(
                                                "{frame_ms:.1} ms/frame ({fps:.0} fps), CPU {cpu_ms:.1} ms"
                                            ),
                                            None => "measuring...".to_owned(),
                                        };
                                        let stats =
                                            web_document.get_element_by_id("stats").unwrap();
                                        let stats =
                                            JsCast::dyn_ref::<HtmlDivElement>(&stats).unwrap();
                                        stats.set_inner_html(&format!(
                                            "Rendering backend: {} ({})<br />{}",
                                            app_.adapter_info.backend.to_str(),
                                            if low_spec { "low-spec" } else { "standard" },
                                            timing,
                                        ));
                                        shown_mode = Some(mode);
                                    }

                                    if let Some(toggle) = web_document
                                        .get_element_by_id("low-spec")
                                        .and_then(|e| e.dyn_into::<HtmlInputElement>().ok())
                                        && toggle.checked() != low_spec
                                    {
                                        toggle.set_checked(low_spec);
                                        set_low_spec_query(low_spec);
                                    }
                                }
                                Err(SurfaceError::Lost | SurfaceError::Outdated) => {
                                    //app.resize(app.size);
                                }
                                Err(SurfaceError::Timeout) => {
                                    println!("Surface timeout");
                                }
                                Err(SurfaceError::Other) => {
                                    println!("Unrecognized surface error");
                                }
                            }

                            if new_doc.borrow().is_some() {
                                let document =
                                    MultipartDocument::clone(new_doc.borrow().as_ref().unwrap());
                                *new_doc.borrow_mut() = None;

                                let app = Rc::clone(&app);
                                let cache = Arc::clone(&cache);
                                let web_document = web_document.clone();

                                let model_loader = app_.model_loader();
                                spawn_local(async move {
                                    match model_loader
                                        .load(Arc::clone(&cache), &document, &log_part_resolution)
                                        .await
                                    {
                                        Ok(loaded) => app.borrow_mut().apply_document(loaded),
                                        Err(err) => {
                                            console_error!("Could not reload model: {}", err);
                                            return;
                                        }
                                    }

                                    cache
                                        .write()
                                        .unwrap()
                                        .collect(CacheCollectionStrategy::Parts);

                                    let subparts =
                                        web_document.get_element_by_id("subparts").unwrap();
                                    subparts.set_inner_html("");

                                    let body = web_document.create_element("option").unwrap();
                                    body.set_attribute("value", "").unwrap();
                                    body.set_inner_html("Base Model");
                                    subparts.append_child(&body).unwrap();

                                    console_log!("{:?}", body);

                                    for (id, name) in app.borrow().get_subparts() {
                                        let subpart =
                                            web_document.create_element("option").unwrap();
                                        subpart.set_attribute("value", &format!("{}", id)).unwrap();
                                        subpart
                                            .set_inner_html(&format!("Subpart {} ({})", name, id));
                                        subparts.append_child(&subpart).unwrap();
                                    }
                                });
                            }
                        }
                        event::WindowEvent::CloseRequested => {}
                        event => {
                            if let Ok(mut app) = app.try_borrow_mut() {
                                app.handle_window_event(
                                    event,
                                    ((perf.now() - start_time) / 1000.0) as f32,
                                );
                            }
                        }
                    }
                }
                _ => (),
            })
            .unwrap();
    }

    JsValue::undefined()
}
