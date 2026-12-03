//! The engine's own tests: a real Chromium process and a real page.
//!
//! # Why these tests skip instead of failing
//!
//! The engine is an external binary that is NOT vendored (67 MB, install recipe
//! in `docs/bsh-browser-substrate.md`). A checkout that has not installed it
//! still has to pass `cargo test -p bsh --lib`, so a test that needs the binary
//! returns early with a line on stderr instead of failing. Everything that can
//! be proved without it - the wire, the base64 decoder, the snapshot parser -
//! is a plain unit test in its own module.
//!
//! # What these prove
//!
//! 1. A live page's script-written text is the snapshot's text, its elements get
//!    stable `data-bsh-ref` stamps, a real click and a real type reach it, and
//!    a PNG capture is a styled page rather than a blank rectangle.
//! 2. The browser's model is fed by the live engine: a navigation through the
//!    shared path lands the page's own text and elements.
//! 3. Keyboard and pointer input reach the page: Enter submits, the editing keys
//!    edit, a chord pastes once, and a double click selects a word.
//! 4. Dropping the engine leaves no listener and no child.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::cdp::PointerButton;
use super::cdp::client::discover_binary;
use super::{Engine, FrameSlot, Navigation, Settle};

/// A loopback origin that records every path it served, one body for all of them.
struct Origin {
    port: u16,
    /// Every request path the origin actually saw, in order. A path-scoped
    /// refusal is proved by a MISSING entry, so the recording is the proof.
    paths: Arc<std::sync::Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
}

impl Origin {
    fn start(body: String) -> Self {
        Self::start_with_video(body, None)
    }

    fn start_with_video(body: String, video: Option<Vec<u8>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        let port = listener.local_addr().expect("the port").port();
        let paths = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let seen = paths.clone();
        let flag = stop.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else { continue };
                let mut buffer = [0u8; 8192];
                let read = stream.read(&mut buffer).unwrap_or(0);
                if read == 0 {
                    continue;
                }
                let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();
                if let Ok(mut list) = seen.lock() {
                    list.push(path);
                }
                let request_path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                if request_path.starts_with("/pending") {
                    // A page can have usable DOM while a subresource is still
                    // loading. Keep that request open to prove the pane does
                    // not wait for the window load event.
                    std::thread::sleep(Duration::from_millis(800));
                }
                let (content_type, response_body) = if request_path.starts_with("/pending") {
                    ("text/plain", b"pending resource".to_vec())
                } else if request_path == "/tiny.webm" {
                    (
                        "video/webm",
                        video.clone().unwrap_or_else(|| body.as_bytes().to_vec()),
                    )
                } else {
                    ("text/html; charset=utf-8", body.as_bytes().to_vec())
                };
                let headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    response_body.len()
                );
                let _ = stream.write_all(headers.as_bytes());
                let _ = stream.write_all(&response_body);
                let _ = stream.flush();
            }
        });
        Self { port, paths, stop }
    }

    /// Whether any request path starts with `prefix`.
    fn saw_path(&self, prefix: &str) -> bool {
        self.paths
            .lock()
            .map(|paths| paths.iter().any(|path| path.starts_with(prefix)))
            .unwrap_or(false)
    }

    /// Every recorded request path.
    fn paths(&self) -> Vec<String> {
        self.paths
            .lock()
            .map(|paths| paths.clone())
            .unwrap_or_default()
    }
}

impl Drop for Origin {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

/// A scratch directory for the engine's pidfiles, unique per test process and
/// per call, so two engine tests never clear each other's bookkeeping.
fn scratch_state(label: &str) -> std::path::PathBuf {
    use std::sync::atomic::AtomicU64;
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!(
            "bsh-engine-state-{label}-{}-{seq}",
            std::process::id()
        ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a scratch state directory");
    dir
}

/// Start an engine, or skip the test when the binary is not installed.
fn engine() -> Option<Arc<Engine>> {
    if discover_binary().is_err() {
        eprintln!("SKIP: no Chrome/Chromium binary (set BSH_CHROMIUM_BIN)");
        return None;
    }
    let started = Engine::launch_in(
        Arc::new(FrameSlot::default()),
        (800, 600),
        &scratch_state("engine"),
    );
    match started {
        Ok(engine) => Some(Arc::new(engine)),
        Err(error) => {
            // A binary that is present but cannot start is a real failure, not
            // a skip: the message is the engine's own.
            panic!("the engine did not start: {}", error.message());
        }
    }
}

/// The page the live tests navigate to.
fn page() -> String {
    String::from(
        "<!doctype html><html><head><title>Styled Probe</title>\
         <style>body{font-family:-apple-system,Helvetica,Arial;margin:0;padding:24px}\
         h1{color:#4176e6;font-size:40px;margin:0 0 12px}\
         .box{width:200px;height:80px;background:#e04141}\
         p{font-size:18px}</style></head><body>\
         <h1 id=\"h\">Styled Heading</h1><div class=\"box\" id=\"box\"></div>\
         <p id=\"out\">script did not run</p>\
         <p>Chinese: 你好，世界！这是中文渲染测试。</p>\
         <a id=\"link\" href=\"/next\">a link</a>\
         <button id=\"btn\">Press me</button>\
         <input id=\"field\" placeholder=\"type here\">\
         </body>\
         <script>document.getElementById('out').textContent='FROM SCRIPT 1+2='+(1+2);\
         document.getElementById('btn').addEventListener('click',function(){document.getElementById('out').textContent='BUTTON CLICKED';});</script></html>",
    )
}

#[test]
fn a_live_page_answers_with_script_text_stable_refs_real_input_and_a_styled_capture() {
    let origin = Origin::start(page());
    let Some(engine) = engine() else {
        return;
    };
    let navigation = engine
        .navigate_settling(&format!("http://127.0.0.1:{}/", origin.port), Settle::Idle)
        .expect("navigate should answer");
    assert_eq!(navigation, Navigation::Loaded);
    assert_eq!(
        engine.url().expect("the page has a URL"),
        format!("http://127.0.0.1:{}/", origin.port)
    );

    let snapshot = engine.snapshot(1).expect("the live DOM should read");
    assert_eq!(snapshot.title, "Styled Probe");
    // The request seam saw the document and continued it: the Fetch domain is
    // delivery control here, and saying so is the honest reading of it.
    assert!(
        engine.client().shared().paused() >= 1,
        "the Fetch seam should have paused the document request"
    );
    assert!(engine.client().shared().continued() >= 1);
    assert!(
        snapshot.text.contains("FROM SCRIPT 1+2=3"),
        "the script's text must be the page's text: {:?}",
        snapshot.text
    );
    assert!(
        snapshot.text.contains("Styled Heading"),
        "{:?}",
        snapshot.text
    );
    let kinds: Vec<&str> = snapshot
        .elements
        .iter()
        .map(|element| element.kind)
        .collect();
    assert!(kinds.contains(&"link"), "{kinds:?}");
    assert!(kinds.contains(&"input"), "{kinds:?}");
    assert!(kinds.contains(&"submit"), "{kinds:?}");

    // Refs survive a second read: the stamps are in the page, not in a table.
    let again = engine.snapshot(1).expect("a second read should answer");
    let first: Vec<u64> = snapshot.elements.iter().map(|element| element.id).collect();
    let second: Vec<u64> = again.elements.iter().map(|element| element.id).collect();
    assert_eq!(first, second, "refs must be stable across snapshots");

    // A real click: the element's centre is pressed and the page's own handler
    // runs, which is what the text view could not do.
    let button = snapshot
        .elements
        .iter()
        .find(|element| element.label == "Press me")
        .expect("the button");
    engine
        .click(&format!("e{}", button.id))
        .expect("the click dispatches");
    std::thread::sleep(Duration::from_millis(250));
    let after = engine.snapshot(1).expect("the page should still read");
    assert!(
        after.text.contains("BUTTON CLICKED"),
        "the click must reach the page's handler: {:?}",
        after.text
    );

    // A real type: the field's value changes through Input.insertText.
    let field = after
        .elements
        .iter()
        .find(|element| element.kind == "input")
        .expect("a field");
    let typed = engine
        .type_into(&format!("e{}", field.id), "hello typed")
        .expect("typing dispatches");
    assert_eq!(typed.value, "hello typed");
    assert!(typed.error.is_none(), "{:?}", typed.error);

    // The capture: a page with a blue heading and a red box is not a blank
    // rectangle, and the proof file is written where a reader can look at it.
    let png = engine.screenshot().expect("a PNG capture");
    let image = image::load_from_memory(&png).expect("the capture should decode");
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    assert!(width >= 700 && height >= 500, "{width}x{height}");
    let mut blue = 0usize;
    let mut red = 0usize;
    let mut opaque = 0usize;
    for pixel in rgba.pixels() {
        let [r, g, b, a] = pixel.0;
        if a > 0 {
            opaque += 1;
        }
        if b > 180 && r < 120 && g < 160 {
            blue += 1;
        }
        if r > 180 && g < 120 && b < 120 {
            red += 1;
        }
    }
    assert!(opaque > 100_000, "the capture is nearly empty: {opaque}");
    assert!(blue > 300, "the blue heading did not render: {blue}");
    assert!(red > 2_000, "the red box did not render: {red}");
    let proof = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/bsh-chromium-proof.png");
    std::fs::write(&proof, &png).expect("the proof file should write");
    eprintln!("PROOF: styled page capture at {}", proof.display());
}

/// Chromium decodes native video and the frame pump stays at its fast cadence
/// while a video element is actively playing.
#[test]
fn native_video_plays_and_keeps_frames_moving() {
    let html = "<!doctype html><html><body style=\"margin:0\">\
        <video id=\"v\" autoplay muted playsinline src=\"/tiny.webm\"></video>\
        </body></html>";
    let video = include_bytes!("testdata/tiny.webm").to_vec();
    let origin = Origin::start_with_video(String::from(html), Some(video));
    let frames = Arc::new(FrameSlot::default());
    let engine = Engine::launch_in(frames.clone(), (800, 600), &scratch_state("native-video"))
        .expect("Chromium starts for the video test");
    engine
        .navigate_settling(&format!("http://127.0.0.1:{}/", origin.port), Settle::Idle)
        .expect("the video page loads");

    let before = engine
        .evaluate("document.querySelector('#v').currentTime")
        .expect("the video clock is available")
        .as_f64()
        .expect("the video clock is a number");
    assert!(
        !engine
            .evaluate("document.querySelector('#v').paused")
            .expect("the video state is available")
            .as_bool()
            .expect("paused is boolean"),
        "the browser should start muted autoplay"
    );

    engine.set_streaming(true);
    // The FIRST capture on a fresh engine pays the compositor warm-up, which
    // is ~8 ms where the display link is healthy and MEASURED 1.1-1.5 s in a
    // software-rendered sandbox where it is not (the sibling test records the
    // same regime and allows 10 s) - so the first-frame budget is generous and
    // the CADENCE bar below is what actually guards the pump.
    wait_for_frame(&frames, 0, Duration::from_secs(10))
        .expect("a playing video paints a captured frame");
    // The same load tolerance as the self-animating test below: a starved
    // window on a shared machine is not a cadence regression, so the bar must
    // be met in ONE window of three. A regression publishes slowly everywhere.
    //
    // The bar is a STALL guard, not a frame-rate SLA, because the ceiling is
    // the ENGINE's capture cost, not the pump's: a video frame is high-
    // entropy, and MEASURED in the software-rendered sandbox (no display
    // link) one capture of a playing video costs ~300 ms, so even a perfect
    // pipelined pump publishes ~4 frames per 600 ms window there - against 2
    // for the old serial pump and ~9 where the display link is healthy and a
    // capture costs ~10-20 ms (the FRAME_MOTION rate). The bar separates
    // those two worlds from a pump that has stalled or reverted to serial.
    let mut best = 0;
    for _ in 0..3 {
        let marker = frames.seq();
        std::thread::sleep(Duration::from_millis(600));
        best = best.max(frames.seq() - marker);
        if best >= 3 {
            break;
        }
    }
    let after = engine
        .evaluate("document.querySelector('#v').currentTime")
        .expect("the video clock advances")
        .as_f64()
        .expect("the video clock is a number");
    assert!(
        after - before > 0.4,
        "video time should advance: {before} -> {after}"
    );
    assert!(
        best >= 3,
        "playing video should keep publishing moving frames: best {best} frames in a 600 ms window"
    );
}

/// A drag over page text IS a text selection, made by the page itself.
///
/// MEASURED, and the reason this test exists: Chromium only runs its default
/// selection while the held button rides each move. With `button: "none"` and
/// `buttons: 1` - which is what the pane sent - the move reads as a hover, so
/// nothing is selected mid-drag and nothing is selected after the release.
/// The pane then had to synthesize a range from carets, which selected nothing
/// wherever an endpoint was not a text node (a margin, a gap between blocks)
/// and could not select a field's text at all.
#[test]
fn dragging_over_page_text_selects_it_in_the_page() {
    let origin = Origin::start(String::from(
        "<!doctype html><html><body style=\"margin:0\">\
         <p id=\"one\" style=\"font-size:24px;margin:20px 40px\">alpha beta gamma</p>\
         <p id=\"two\" style=\"font-size:24px;margin:20px 40px\">delta epsilon</p>\
         <textarea id=\"ta\" style=\"margin:20px 40px;width:360px;height:80px;font-size:18px\">textarea words here</textarea>\
         </body></html>",
    ));
    let Some(engine) = engine() else {
        return;
    };
    engine
        .navigate_settling(&format!("http://127.0.0.1:{}/", origin.port), Settle::Idle)
        .expect("the text page loads");
    std::thread::sleep(Duration::from_millis(120));
    // A point inside a known range of a paragraph's text, so the fixture does
    // not depend on font metrics: the range's own box is the rendered text.
    // `last` picks the range's RIGHT edge one pixel in, so a drag aimed at a
    // range's end lands after its last character instead of in its middle.
    let point = |engine: &Engine, id: &str, from: usize, to: usize, last: bool| -> (f32, f32) {
        let side = if last {
            "box.right - 1"
        } else {
            "box.left + 1"
        };
        let script = format!(
            "JSON.stringify((() => {{ const node = document.querySelector('#{id}').firstChild; \
             const range = document.createRange(); range.setStart(node, {from}); range.setEnd(node, {to}); \
             const box = range.getBoundingClientRect(); \
             return [{side}, box.top + box.height / 2]; }})())"
        );
        let value = engine
            .evaluate(&script)
            .expect("the text point is available");
        let values: Vec<f32> =
            serde_json::from_str(value.as_str().expect("the point is JSON")).expect("two");
        (values[0], values[1])
    };
    let drag = |engine: &Engine, from: (f32, f32), to: (f32, f32)| {
        engine
            .pointer_down(from.0, from.1, 1, PointerButton::Left, false)
            .expect("the drag starts");
        for step in 1..=6 {
            let t = step as f32 / 6.0;
            engine
                .pointer_move(
                    from.0 + (to.0 - from.0) * t,
                    from.1 + (to.1 - from.1) * t,
                    Some(PointerButton::Left),
                )
                .expect("a held-button move dispatches");
            std::thread::sleep(Duration::from_millis(15));
        }
        engine
            .pointer_up(to.0, to.1, 1, PointerButton::Left, false)
            .expect("the drag ends");
        std::thread::sleep(Duration::from_millis(120));
        engine
            .evaluate("String(window.getSelection())")
            .expect("the page selection is readable")
            .as_str()
            .unwrap_or_default()
            .to_string()
    };

    // A drag from inside the first paragraph into the second selects across the
    // block boundary, which is the case a caret-derived range kept losing.
    let across = drag(
        &engine,
        point(&engine, "one", 6, 10, false),
        point(&engine, "two", 0, 5, true),
    );
    assert!(
        across.contains("gamma") && across.contains("delta"),
        "a drag across two paragraphs must select both halves: {across:?}"
    );

    // A later drag REPLACES the selection rather than extending it, and stays
    // inside the first paragraph.
    let within = drag(
        &engine,
        point(&engine, "one", 0, 5, false),
        point(&engine, "one", 11, 16, true),
    );
    assert!(
        within.contains("alpha") && within.contains("gamma"),
        "a drag within one paragraph must select its own range: {within:?}"
    );
    assert!(
        !within.contains("delta"),
        "a later drag must replace the previous selection, not extend it: {within:?}"
    );

    // A field's own text is selectable too. This is the case the caret-based
    // workaround refused outright, so a field could not be selected at all.
    let field = engine
        .evaluate(
            "JSON.stringify((() => { const box = document.getElementById('ta').getBoundingClientRect(); \
             return [box.left + 8, box.top + 12, box.left + 140]; })())",
        )
        .expect("the field box reads");
    let field: Vec<f32> =
        serde_json::from_str(field.as_str().expect("the field JSON")).expect("three");
    engine
        .pointer_down(field[0], field[1], 1, PointerButton::Left, false)
        .expect("the field drag starts");
    engine
        .pointer_move(field[2], field[1], Some(PointerButton::Left))
        .expect("the field drag moves");
    engine
        .pointer_up(field[2], field[1], 1, PointerButton::Left, false)
        .expect("the field drag ends");
    std::thread::sleep(Duration::from_millis(120));
    let range = engine
        .evaluate(
            "JSON.stringify([document.getElementById('ta').selectionStart, \
             document.getElementById('ta').selectionEnd])",
        )
        .expect("the field selection reads");
    let range: Vec<i64> =
        serde_json::from_str(range.as_str().expect("the range JSON")).expect("two");
    assert!(
        range[0] < range[1],
        "a drag inside a textarea must select its text: {range:?}"
    );
}

/// A resize carrying the window's scale factor is what keeps the page sharp:
/// the capture must come back at the viewport's CSS size TIMES the scale, so
/// the pane draws one texture pixel per screen pixel. MEASURED on this
/// engine, dsf 1 captures 800x600 for an 800x600-point viewport and dsf 2
/// captures 1600x1200 - the pane used to hardcode 1, which upscaled every
/// frame on a scaled display and read as a blurry page.
#[test]
fn a_resize_carries_the_window_scale_into_the_capture() {
    let origin = Origin::start(String::from(
        "<!doctype html><html><body style=\"margin:0\"><p>scale probe</p></body></html>",
    ));
    if discover_binary().is_err() {
        eprintln!("SKIP: no Chrome/Chromium binary (set BSH_CHROMIUM_BIN)");
        return;
    }
    let frames = Arc::new(FrameSlot::default());
    let engine = Engine::launch_in(frames, (400, 300), &scratch_state("scale"))
        .expect("the engine should start");
    engine
        .navigate_settling(&format!("http://127.0.0.1:{}/", origin.port), Settle::Idle)
        .expect("navigate answers");
    engine.resize((400, 300), 2.0).expect("the resize applies");
    let png = engine.screenshot().expect("a PNG capture");
    let (width, height) = {
        use image::GenericImageView as _;
        image::load_from_memory(&png)
            .expect("the capture should decode")
            .dimensions()
    };
    assert_eq!(
        (width, height),
        (800, 600),
        "the capture must be the viewport times the device scale, not the viewport alone: {width}x{height}"
    );
}

#[test]
fn dropping_the_engine_leaves_no_listener_and_no_child() {
    let origin = Origin::start(page());
    let Some(engine) = engine() else {
        return;
    };
    engine
        .navigate_settling(&format!("http://127.0.0.1:{}/", origin.port), Settle::Idle)
        .expect("the page should load");
    let port = engine.client().port();
    assert_ne!(port, 0);
    drop(engine);
    // The port must be closed: the child was killed and reaped, not orphaned.
    let mut closed = false;
    for _ in 0..50 {
        let address = format!("127.0.0.1:{port}").parse().expect("an address");
        if TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_err() {
            closed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(closed, "the engine's port {port} is still open after Drop");
}

/// Issue #462, end to end: a LIVE engine's close reclaims the whole tree.
///
/// The port closing only proves the ROOT exited, and that is not the residue
/// the reader saw in `ps`: Chromium's crashpad handler and its helpers detach
/// into groups of their own and outlive a root that is merely signalled. The
/// launch's private profile is the one identity every process of the tree
/// names, so it is what the shutdown sweeps and what a survivor is found by.
/// The profile is also the recovery record the shutdown removes ONLY once the
/// tree is confirmed empty, which is why its absence is the second proof.
#[test]
fn dropping_a_live_engine_leaves_nothing_naming_its_profile() {
    let origin = Origin::start(page());
    let Some(engine) = engine() else {
        return;
    };
    engine
        .navigate_settling(&format!("http://127.0.0.1:{}/", origin.port), Settle::Idle)
        .expect("the page should load");
    let profile = engine.client().storage_dir().to_path_buf();
    assert!(
        profile.exists(),
        "a live launch must keep its profile record: {}",
        profile.display()
    );
    drop(engine);
    // A READ: a refused table read (`None`) is never "nothing matched", so it
    // fails here instead of passing as a clean tree.
    let holders = super::reap::ProcessTable::matching(
        &super::reap::SystemProcesses,
        &profile.display().to_string(),
    );
    let left = holders.expect("the process table is readable");
    assert!(
        left.is_empty(),
        "the closed engine left {:?} naming {}",
        left.iter().map(|row| row.pid).collect::<Vec<_>>(),
        profile.display()
    );
    assert!(
        !profile.exists(),
        "a confirmed tree takes the profile record back: {}",
        profile.display()
    );
}

#[test]
fn the_browser_model_is_fed_by_the_live_engine() {
    let origin = Origin::start(page());
    if discover_binary().is_err() {
        eprintln!("SKIP: no Chrome/Chromium binary (set BSH_CHROMIUM_BIN)");
        return;
    }
    let handle = crate::browser::BrowserHandle::live();
    let url = format!("http://127.0.0.1:{}/", origin.port);
    crate::browser::navigate(&handle, &url).expect("the model navigates through the engine");

    // The SAME payload shape the text view produces, filled from the live DOM.
    let payload = crate::browser::snapshot_live(&handle).expect("a live snapshot");
    let text = payload["snapshot"]["text"]
        .as_str()
        .expect("the payload carries text");
    assert!(
        text.contains("FROM SCRIPT 1+2=3"),
        "the tool payload must carry the script's text: {text}"
    );
    let button = payload["snapshot"]["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .find(|element| element["label"] == "Press me")
        .and_then(|element| element["ref"].as_str())
        .expect("the button's ref")
        .to_string();
    let clicked = crate::browser::click_live(&handle, &button).expect("the click answers");
    assert!(
        clicked["snapshot"]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("BUTTON CLICKED"),
        "a click through the model must reach the page: {clicked}"
    );
    // A stale ref gets the model's own sentence, not the engine's.
    let stale = crate::browser::click_live(&handle, "e9999").unwrap_err();
    assert!(
        format!("{stale:?}").contains("call browser_snapshot for fresh refs"),
        "{stale:?}"
    );
    // Closing stops the process this handle started, and its CDP port must
    // close too - a dead EngineState with a live Chromium is the leak.
    let port = handle
        .engine()
        .expect("the engine was live")
        .client()
        .port();
    crate::browser::close_live(&handle);
    assert!(!handle.engine_ready());
    let mut closed = false;
    for _ in 0..50 {
        let address = format!("127.0.0.1:{port}").parse().expect("an address");
        if TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_err() {
            closed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(closed, "browser_close left the engine port {port} open");
}

/// A pre-warm separates the two costs a first open used to pay together:
/// launching the engine (process, CDP handshake, V8, the font scan) and
/// navigating. MEASURED on this machine: launch ~0.16 s and a navigation on an
/// already-warm engine a fraction of that plus the networkidle window (400 ms,
/// and part of a TOOL's open; the pane's own Go lands on the paint settle -
/// see `the_pane_settle_lands_before_the_tool_settle`).
///
/// The assertion is that the warm engine is REUSED: a second navigation keeps
/// the same process port, so a pane that pre-warms on first show does not pay
/// the launch on its first Go.
#[test]
fn a_prewarmed_engine_pays_no_launch_on_its_first_navigation() {
    let origin = Origin::start(page());
    if discover_binary().is_err() {
        eprintln!("SKIP: no Chrome/Chromium binary (set BSH_CHROMIUM_BIN)");
        return;
    }
    let launched = std::time::Instant::now();
    let engine = Engine::launch_in(
        Arc::new(FrameSlot::default()),
        (800, 600),
        &scratch_state("prewarm"),
    )
    .expect("the engine should start");
    let launch = launched.elapsed();
    let port = engine.client().port();

    let first = std::time::Instant::now();
    let navigation = engine
        .navigate_settling(&format!("http://127.0.0.1:{}/", origin.port), Settle::Idle)
        .expect("navigate answers");
    assert_eq!(navigation, Navigation::Loaded);
    let first_navigation = first.elapsed();

    let second = std::time::Instant::now();
    let again = engine
        .navigate_settling(
            &format!("http://127.0.0.1:{}/?second", origin.port),
            Settle::Idle,
        )
        .expect("navigate answers");
    assert_eq!(again, Navigation::Loaded);
    let second_navigation = second.elapsed();
    assert_eq!(
        engine.client().port(),
        port,
        "a warm engine must be reused, not relaunched"
    );
    assert!(
        first_navigation >= std::time::Duration::from_millis(400),
        "the tool's networkidle window is part of a settled navigation: {first_navigation:?}"
    );
    eprintln!(
        "MEASURE pre-warm: launch={launch:?} first_navigation={first_navigation:?} second_navigation={second_navigation:?} (launch is paid when the pane appears, not by the navigation)"
    );
}

/// Enter really submits: a focused field inside a GET form navigates when the
/// pane's Enter key is forwarded (keyDown + CHAR + keyUp). This is the
/// deterministic version of the Baidu measurement.
#[test]
fn enter_submits_a_focused_form_field() {
    let html = "<!doctype html><html><body>\
        <form action=\"/submitted\" method=\"get\">\
        <input name=\"q\" value=\"\"><button id=\"go\">Go</button></form>\
        </body></html>";
    let origin = Origin::start(String::from(html));
    let Some(engine) = engine() else {
        return;
    };
    let navigation = engine
        .navigate_settling(
            &format!("http://127.0.0.1:{}/form", origin.port),
            Settle::Idle,
        )
        .expect("the form page should load");
    assert_eq!(navigation, Navigation::Loaded);
    let snapshot = engine.snapshot(1).expect("the live DOM should read");
    let field = snapshot
        .elements
        .iter()
        .find(|element| element.kind == "input")
        .expect("the form has a field");
    let reference = format!("e{}", field.id);
    engine.click(&reference).expect("the click dispatches");
    engine
        .type_into(&reference, "ab")
        .expect("typing dispatches");
    engine.press("enter", false).expect("Enter dispatches");
    // The submission is a navigation: wait for the URL rather than assuming.
    let mut navigated = false;
    for _ in 0..60 {
        if engine.url().unwrap_or_default().contains("/submitted") {
            navigated = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        navigated,
        "Enter in a focused form field must submit it: url={:?} paths={:?}",
        engine.url(),
        origin.paths()
    );
    assert!(
        origin.saw_path("/submitted"),
        "the form submission must reach the origin: {:?}",
        origin.paths()
    );
}

/// The pane's editing keys reach the page: Backspace deletes, the arrows move
/// the caret, and Enter's CHAR event is accepted (the keydown alone is not a
/// keypress). A page's own input handler is the observable.
#[test]
fn editing_keys_change_a_field_and_enter_is_a_real_keypress() {
    let origin = Origin::start(page());
    let Some(engine) = engine() else {
        return;
    };
    let navigation = engine
        .navigate_settling(&format!("http://127.0.0.1:{}/", origin.port), Settle::Idle)
        .expect("the page should load");
    assert_eq!(navigation, Navigation::Loaded);
    let snapshot = engine.snapshot(1).expect("the live DOM should read");
    let field = snapshot
        .elements
        .iter()
        .find(|element| element.kind == "input")
        .expect("the fixture has a field");
    let reference = format!("e{}", field.id);
    match engine.click(&reference).expect("the click dispatches") {
        super::cdp::Activation::Focused { .. } => {}
        other => panic!("an input takes focus: {other:?}"),
    }
    let typed = engine
        .type_into(&reference, "abc")
        .expect("typing dispatches");
    assert_eq!(typed.value, "abc");
    engine
        .press("backspace", false)
        .expect("backspace dispatches");
    std::thread::sleep(Duration::from_millis(120));
    let after = engine.snapshot(1).expect("the page still reads");
    let value = after
        .elements
        .iter()
        .find(|element| element.id == field.id)
        .and_then(|element| element.value.clone())
        .unwrap_or_default();
    assert_eq!(
        value, "ab",
        "Backspace must delete in the focused field, not be dropped"
    );
    // The CHAR event Enter now carries must be accepted by this engine build.
    engine
        .press("enter", false)
        .expect("Enter dispatches keyDown, char and keyUp");
}

/// GAP 4: a page that starts a subresource 300 ms after its load event is READ
/// WITH THAT SUBRESOURCE. `browser_open` waits for networkidle, so the text the
/// late image's own handler writes is already in the snapshot the open returns.
#[test]
fn networkidle_reads_content_a_late_subresource_wrote() {
    let html = "<!doctype html><html><body><p id=\"early\">EARLY</p>\
        <img id=\"late\" width=\"10\" height=\"10\">\
        <div id=\"after\">waiting for the late subresource</div>\
        <script>setTimeout(function(){\
          var img = document.getElementById('late');\
          img.onload = function(){ document.getElementById('after').textContent = 'LATE SUBRESOURCE ARRIVED'; };\
          img.onerror = function(){ document.getElementById('after').textContent = 'LATE SUBRESOURCE FAILED'; };\
          img.src = '/late.png';\
        }, 300);</script></body></html>";
    let origin = Origin::start(String::from(html));
    let Some(engine) = engine() else {
        return;
    };
    let navigation = engine
        .navigate_settling(&format!("http://127.0.0.1:{}/", origin.port), Settle::Idle)
        .expect("the page should load");
    assert_eq!(navigation, Navigation::Loaded);
    // IMMEDIATELY after open: no extra sleep. load + 120 ms could not have seen
    // content a 300 ms timer wrote; networkidle can.
    let snapshot = engine.snapshot(1).expect("the live DOM should read");
    assert!(
        origin.saw_path("/late.png"),
        "the late subresource must have been requested: {:?}",
        origin.paths()
    );
    assert!(
        snapshot.text.contains("LATE SUBRESOURCE"),
        "the snapshot taken by browser_open must contain what the late \
         subresource wrote: {:?}",
        snapshot.text
    );
}

/// GAP 3: an inline link is activated by a real pointer event whenever the
/// engine gives its contents a box, and the result says which path ran.
#[test]
fn an_inline_link_reports_the_path_its_click_took() {
    let origin = Origin::start(page());
    let Some(engine) = engine() else {
        return;
    };
    let navigation = engine
        .navigate_settling(&format!("http://127.0.0.1:{}/", origin.port), Settle::Idle)
        .expect("the page should load");
    assert_eq!(navigation, Navigation::Loaded);
    let point = engine
        .evaluate(
            "JSON.stringify((() => { const r = document.querySelector('#link').getBoundingClientRect(); return [r.left + r.width / 2, r.top + r.height / 2]; })())",
        )
        .expect("the inline link's pointer point is available");
    let point: Vec<f32> = serde_json::from_str(point.as_str().expect("point is JSON"))
        .expect("two pointer coordinates");
    engine
        .pointer_down(point[0], point[1], 1, PointerButton::Left, false)
        .expect("the page receives the link press");
    engine
        .pointer_up(point[0], point[1], 1, PointerButton::Left, false)
        .expect("the page receives the link release");
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline && !engine.url().expect("a URL").ends_with("/next") {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        engine.url().expect("a URL").ends_with("/next"),
        "a real mouse press and release on an inline link must navigate: {:?}",
        engine.url()
    );
}

/// GAP I1: the everyday editing chords reach the page and PASTE inserts once.
///
/// The paste route, stated: the pane reads the system clipboard only because
/// the reader pressed the chord, and hands the string to `Engine::paste`,
/// which dispatches a `paste` event carrying that text and inserts it through
/// `Input.insertText` ONLY when the page did not prevent default. One source
/// of truth, one insertion.
#[test]
fn editing_chords_reach_the_page_and_paste_inserts_once() {
    let html = "<!doctype html><html><body><textarea id=\"ta\"></textarea>\
        <script>\
        window.__keys = [];\
        window.__counts = { paste: 0, copy: 0, cut: 0 };\
        window.__pasted = '';\
        var ta = document.getElementById('ta');\
        ta.addEventListener('keydown', function(e) {\
          window.__keys.push(e.key + (e.metaKey ? '+meta' : '') + \
            (e.ctrlKey ? '+ctrl' : '') + (e.shiftKey ? '+shift' : ''));\
        });\
        ta.addEventListener('paste', function(e) {\
          window.__counts.paste++;\
          window.__pasted = e.clipboardData ? \
            e.clipboardData.getData('text/plain') : '';\
        });\
        ta.addEventListener('copy', function() { window.__counts.copy++; });\
        ta.addEventListener('cut', function() { window.__counts.cut++; });\
        </script></body></html>";
    let origin = Origin::start(String::from(html));
    let Some(engine) = engine() else {
        return;
    };
    let navigation = engine
        .navigate_settling(&format!("http://127.0.0.1:{}/", origin.port), Settle::Idle)
        .expect("the page should load");
    assert_eq!(navigation, Navigation::Loaded);
    let snapshot = engine.snapshot(1).expect("the live DOM should read");
    let field = snapshot
        .elements
        .iter()
        .find(|element| element.kind == "textarea")
        .expect("the fixture has a textarea");
    let reference = format!("e{}", field.id);
    engine.click(&reference).expect("the click dispatches");
    for ch in ["h", "e", "l", "l", "o"] {
        engine
            .type_key(ch, 0, false)
            .expect("a printable key dispatches");
    }

    // Cmd/Ctrl+A then Cmd/Ctrl+C: the chord reaches the page's keydown handler
    // with the right modifier, the copy event runs, and the page's selection is
    // the text the pane puts on the system clipboard.
    engine
        .select_all(super::cdp::META, false)
        .expect("select-all dispatches");
    let copied = engine
        .copy(super::cdp::META)
        .expect("copy dispatches")
        .expect("a selection is on the clipboard");
    assert_eq!(copied, "hello");

    // Put the caret at the end and paste: the page sees one paste event with
    // the clipboard text, and the field holds it exactly once. Chromium does not
    // move a textarea's caret from the arrow or End keys (MEASURED), so the
    // fixture moves it the way a page's own script would; the chord under test
    // is the paste.
    engine
        .evaluate(
            "(function() { var t = document.getElementById('ta'); t.focus(); \
             t.setSelectionRange(t.value.length, t.value.length); return true; })()",
        )
        .expect("the caret moves");
    engine
        .paste(" world", super::cdp::META)
        .expect("paste dispatches");
    std::thread::sleep(Duration::from_millis(120));

    // Cmd/Ctrl+X removes the selection after copying it.
    engine
        .select_all(super::cdp::META, false)
        .expect("select-all dispatches");
    let cut = engine
        .cut(super::cdp::META)
        .expect("cut dispatches")
        .expect("a selection is on the clipboard");
    assert_eq!(cut, "hello world");

    // Undo and redo are forwarded with their modifiers, which is what the page
    // can act on; the engine keeps no history of its own.
    engine
        .undo(super::cdp::META | super::cdp::SHIFT, false)
        .expect("redo dispatches");

    let state = engine
        .evaluate(
            "JSON.stringify({value: document.getElementById('ta').value, \
             keys: window.__keys, counts: window.__counts, pasted: window.__pasted})",
        )
        .expect("the probe state answers");
    let state: serde_json::Value =
        serde_json::from_str(state.as_str().expect("a JSON string")).expect("the probe JSON");
    assert_eq!(
        state["value"], "",
        "cut must remove the selected text from the field: {state}"
    );
    assert_eq!(state["counts"]["copy"], 1, "one copy event: {state}");
    assert_eq!(state["counts"]["paste"], 1, "one paste event: {state}");
    assert_eq!(state["counts"]["cut"], 1, "one cut event: {state}");
    assert_eq!(
        state["pasted"], " world",
        "the paste event must carry the clipboard text: {state}"
    );
    let keys: Vec<String> = state["keys"]
        .as_array()
        .expect("the keydown log")
        .iter()
        .filter_map(|key| key.as_str().map(String::from))
        .collect();
    for chord in ["a+meta", "c+meta", "v+meta", "x+meta", "z+meta+shift"] {
        assert!(
            keys.iter().any(|key| key == chord),
            "the page must see the {chord} chord: {keys:?}"
        );
    }
    eprintln!("PROOF chords: page keydown log {keys:?}");
}

/// GAP I2: a printable character is a keydown plus a char, so a page that
/// listens for keydown sees the key, and the field still holds the text ONCE.
#[test]
fn printable_keys_fire_keydown_and_insert_exactly_once() {
    let html = "<!doctype html><html><body><textarea id=\"ta\"></textarea>\
        <div id=\"log\"></div>\
        <script>\
        window.__keys = [];\
        var ta = document.getElementById('ta');\
        ta.addEventListener('keydown', function(e) {\
          window.__keys.push(e.key);\
          document.getElementById('log').textContent = window.__keys.join(',');\
        });\
        </script></body></html>";
    let origin = Origin::start(String::from(html));
    let Some(engine) = engine() else {
        return;
    };
    let navigation = engine
        .navigate_settling(&format!("http://127.0.0.1:{}/", origin.port), Settle::Idle)
        .expect("the page should load");
    assert_eq!(navigation, Navigation::Loaded);
    let snapshot = engine.snapshot(1).expect("the live DOM should read");
    let field = snapshot
        .elements
        .iter()
        .find(|element| element.kind == "textarea")
        .expect("the fixture has a textarea");
    engine
        .click(&format!("e{}", field.id))
        .expect("the click dispatches");
    for ch in ["a", "b", "c"] {
        engine
            .type_key(ch, 0, false)
            .expect("a printable key dispatches");
    }
    // A composed character goes through the composition route and must not add
    // a phantom keydown for a key the keyboard does not have.
    engine
        .type_key("中", 0, false)
        .expect("composition text inserts");
    std::thread::sleep(Duration::from_millis(120));
    let state = engine
        .evaluate(
            "JSON.stringify({value: document.getElementById('ta').value, \
             keys: window.__keys, log: document.getElementById('log').textContent})",
        )
        .expect("the probe state answers");
    let state: serde_json::Value =
        serde_json::from_str(state.as_str().expect("a JSON string")).expect("the probe JSON");
    assert_eq!(
        state["value"], "abc中",
        "the field must hold the typed text exactly once: {state}"
    );
    assert_eq!(
        state["log"], "a,b,c",
        "the page's keydown log must contain a, b and c: {state}"
    );
    eprintln!(
        "PROOF printable keys: value={:?} log={:?}",
        state["value"], state["log"]
    );
}

/// The pane's fired per-key sequence lands every character in a field.
///
/// This is the ENGINE half of the "the search box holds one character" report:
/// the pane fires its click and each keystroke (`fire = true`, no reply read),
/// so this proof uses the same fired path and reads the page's own value. It
/// passed while the pane still showed one character, which is what located the
/// defect in the FRAME source rather than in the input - see
/// `ui::shell_tests::typing_into_a_live_page_field_keeps_every_character` for
/// the other half, which also asserts that a frame was published.
#[test]
fn pane_fired_typing_lands_every_character_in_a_field() {
    let html = "<!doctype html><html><body style='margin:0;padding:0'>\
        <input id='kw' style='position:absolute;left:40px;top:200px;width:300px;height:36px;font-size:16px'>\
        <script>window.__kd=[];var kw=document.getElementById('kw');\
        kw.addEventListener('keydown',function(e){window.__kd.push(e.key);});\
        kw.addEventListener('input',function(){window.__in=(window.__in||0)+1;});\
        </script></body></html>";
    let origin = Origin::start(String::from(html));
    let Some(engine) = engine() else {
        return;
    };
    engine
        .resize((480, 744), 1.0)
        .expect("the viewport resizes");
    let navigation = engine
        .navigate_settling(&format!("http://127.0.0.1:{}/", origin.port), Settle::Idle)
        .expect("the page should load");
    assert_eq!(navigation, Navigation::Loaded);
    std::thread::sleep(Duration::from_millis(150));
    // The pane's click: fired move + press, then a fired release.
    engine
        .pointer_down(190.0, 218.0, 1, super::cdp::PointerButton::Left, true)
        .expect("press dispatches");
    engine
        .pointer_up(190.0, 218.0, 1, super::cdp::PointerButton::Left, true)
        .expect("release dispatches");
    std::thread::sleep(Duration::from_millis(120));
    // The pane's typing: one FIRED type_key per keystroke, exactly what
    // browser_key does for a plain printable character.
    for ch in ["a", "s", "d", "f", "a", "s", "d", "f"] {
        engine
            .type_key(ch, 0, true)
            .expect("a printable key dispatches");
    }
    std::thread::sleep(Duration::from_millis(400));
    let state = engine
        .evaluate(
            "JSON.stringify({value: document.getElementById('kw').value, \
             keys: window.__kd, inputs: window.__in||0, \
             active: document.activeElement && document.activeElement.id})",
        )
        .expect("the probe state answers");
    let parsed: serde_json::Value =
        serde_json::from_str(state.as_str().expect("a JSON string")).expect("the probe JSON");
    assert_eq!(
        parsed["value"], "asdfasdf",
        "every char must land: {parsed}"
    );
    assert_eq!(
        parsed["inputs"], 8,
        "each character must be one input event, never a replacement: {parsed}"
    );
}

/// GAP I3: the click count reaches the page AND the default word/line
/// selection happens (the engine fires dblclick but selects nothing itself).
#[test]
fn a_double_click_selects_the_word_and_a_triple_click_the_line() {
    let html = "<!doctype html><html><body>\
        <p id=\"word\" style=\"font-size:24px\">alpha beta gamma</p>\
        <textarea id=\"ta\" style=\"width:500px;height:120px;font-size:18px\">alpha betacharlie delta</textarea>\
        <script>\
        window.__details = [];\
        document.addEventListener('mousedown', function(e) {\
          window.__details.push(e.detail);\
        });\
        document.addEventListener('dblclick', function(e) {\
          window.__dbl = e.detail;\
        });\
        </script></body></html>";
    let origin = Origin::start(String::from(html));
    let Some(engine) = engine() else {
        return;
    };
    let navigation = engine
        .navigate_settling(&format!("http://127.0.0.1:{}/", origin.port), Settle::Idle)
        .expect("the page should load");
    assert_eq!(navigation, Navigation::Loaded);
    std::thread::sleep(Duration::from_millis(120));
    // A point the ENGINE's own hit testing puts inside "beta" (characters 6..10).
    // A Range's box is not usable here: MEASURED, an inline range's rect is the
    // paragraph's, so its centre lands in "gamma". Scanning the engine's caret
    // hit test makes the fixture independent of font metrics while still
    // clicking a real point.
    let point = engine
        .evaluate(
            "(function() {\
               var node = document.getElementById('word').firstChild;\
               var box = document.getElementById('word').getBoundingClientRect();\
               var y = box.top + box.height / 2;\
               for (var x = box.left + 1; x < box.right - 1; x += 2) {\
                 var range = document.caretRangeFromPoint(x, y);\
                 if (range && range.startContainer === node &&\
                     range.startOffset >= 6 && range.startOffset < 10) {\
                   return JSON.stringify({x: x, y: y, offset: range.startOffset});\
                 }\
               }\
               return JSON.stringify({x: box.left + box.width / 2, y: y, offset: -1});\
             })()",
        )
        .expect("the word's box answers");
    let point: serde_json::Value =
        serde_json::from_str(point.as_str().expect("a JSON string")).expect("the point JSON");
    assert!(
        point["offset"].as_i64().unwrap_or(-1) >= 0,
        "the scan should find a point inside beta: {point}"
    );
    let x = point["x"].as_f64().expect("an x") as f32;
    let y = point["y"].as_f64().expect("a y") as f32;

    // A single click selects nothing in document text, which is what makes the
    // double-click assertion discriminate.
    engine
        .pointer_down(x, y, 1, PointerButton::Left, false)
        .expect("press");
    engine
        .pointer_up(x, y, 1, PointerButton::Left, false)
        .expect("release");
    std::thread::sleep(Duration::from_millis(80));
    let single = engine
        .evaluate("String(window.getSelection())")
        .expect("selection reads");
    assert_eq!(
        single.as_str().unwrap_or_default(),
        "",
        "a single click must not select a word"
    );

    engine
        .pointer_down(x, y, 2, PointerButton::Left, false)
        .expect("press");
    engine
        .pointer_up(x, y, 2, PointerButton::Left, false)
        .expect("release");
    std::thread::sleep(Duration::from_millis(80));
    let word = engine
        .evaluate("String(window.getSelection())")
        .expect("selection reads");
    assert_eq!(
        word.as_str().unwrap_or_default(),
        "beta",
        "a double click must select exactly the word under the pointer"
    );

    engine
        .pointer_down(x, y, 3, PointerButton::Left, false)
        .expect("press");
    engine
        .pointer_up(x, y, 3, PointerButton::Left, false)
        .expect("release");
    std::thread::sleep(Duration::from_millis(80));
    let line = engine
        .evaluate("String(window.getSelection())")
        .expect("selection reads");
    // Chromium's own triple click takes the whole block and keeps the block
    // boundary's newlines in the string, so the comparison trims them. The
    // selection is the page's, not a script's: no caller supplies a range.
    assert_eq!(
        line.as_str().unwrap_or_default().trim(),
        "alpha beta gamma",
        "a triple click must select the line (the block, for this fixture)"
    );
    let details = engine
        .evaluate("JSON.stringify({details: window.__details, dbl: window.__dbl || 0})")
        .expect("the click log answers");
    let details: serde_json::Value =
        serde_json::from_str(details.as_str().expect("a JSON string")).expect("the click JSON");
    assert_eq!(
        details["details"],
        serde_json::json!([1, 2, 3]),
        "the page must see the click counts the pane timed: {details}"
    );
    assert_eq!(details["dbl"], 2, "the page's dblclick fired: {details}");

    // Residual, stated in the substrate doc: a double click inside an <input> or
    // <textarea> selects nothing, because Chromium keeps the click's caret
    // internally and never exposes it (`selectionStart` stays null after a
    // click - MEASURED), so there is no offset to expand to a word. The pane
    // will not guess one: guessing would select the wrong word.
    eprintln!(
        "PROOF click count: details={} document={:?}",
        details["details"], word
    );
}

/// GAP I4: a release at the clamped edge of the page ends the drag the page is
/// tracking, and no move follows it.
#[test]
fn a_release_at_the_clamped_edge_clears_the_page_drag() {
    let html = "<!doctype html><html><body>\
        <div id=\"pad\" style=\"width:600px;height:300px;background:#eee\"></div>\
        <div id=\"state\">idle</div>\
        <script>\
        window.__moves = 0;\
        window.__ups = 0;\
        window.__lastUp = null;\
        window.__dragging = false;\
        var pad = document.getElementById('pad');\
        pad.addEventListener('mousedown', function() {\
          window.__dragging = true;\
          document.getElementById('state').textContent = 'dragging';\
        });\
        document.addEventListener('mousemove', function() {\
          if (window.__dragging) { window.__moves++; }\
        });\
        document.addEventListener('mouseup', function(e) {\
          window.__dragging = false;\
          window.__ups++;\
          window.__lastUp = [e.clientX, e.clientY];\
          document.getElementById('state').textContent = 'idle';\
        });\
        </script></body></html>";
    let origin = Origin::start(String::from(html));
    let Some(engine) = engine() else {
        return;
    };
    let navigation = engine
        .navigate_settling(&format!("http://127.0.0.1:{}/", origin.port), Settle::Idle)
        .expect("the page should load");
    assert_eq!(navigation, Navigation::Loaded);
    std::thread::sleep(Duration::from_millis(120));

    engine
        .pointer_down(100.0, 100.0, 1, PointerButton::Left, false)
        .expect("press");
    engine
        .pointer_move(140.0, 120.0, Some(PointerButton::Left))
        .expect("drag");
    std::thread::sleep(Duration::from_millis(80));
    let dragging = engine
        .evaluate(
            "JSON.stringify({state: document.getElementById('state').textContent, \
             moves: window.__moves})",
        )
        .expect("the drag state reads");
    let dragging: serde_json::Value =
        serde_json::from_str(dragging.as_str().expect("a JSON string")).expect("the drag JSON");
    assert_eq!(dragging["state"], "dragging", "{dragging}");
    assert_eq!(dragging["moves"], 1, "{dragging}");

    // The clamp the pane applies to a release outside its frame: the page's
    // far edge. The engine must deliver it as a real release.
    engine
        .pointer_up(799.0, 599.0, 1, PointerButton::Left, false)
        .expect("release");
    std::thread::sleep(Duration::from_millis(80));
    let after = engine
        .evaluate(
            "JSON.stringify({state: document.getElementById('state').textContent, \
             dragging: window.__dragging, moves: window.__moves, ups: window.__ups, \
             lastUp: window.__lastUp})",
        )
        .expect("the drag state reads");
    let after: serde_json::Value =
        serde_json::from_str(after.as_str().expect("a JSON string")).expect("the drag JSON");
    assert_eq!(
        after["state"], "idle",
        "the page drag must be cleared: {after}"
    );
    assert_eq!(after["dragging"], false, "{after}");
    assert_eq!(after["ups"], 1, "exactly one release: {after}");
    assert_eq!(
        after["lastUp"],
        serde_json::json!([799, 599]),
        "the release must carry the clamped edge coordinate: {after}"
    );
    assert_eq!(
        after["moves"], 1,
        "no move may be forwarded after the release: {after}"
    );
    eprintln!("PROOF captured release: {after}");
}

/// The wheel's sign and both axes, against a real page.
///
/// A CDP `mouseWheel` moves the VIEWPORT, so a positive `deltaY` scrolls the
/// page down - the opposite of the window's own delta, which moves the
/// CONTENT. The pane negates before forwarding, and this is the proof that the
/// negation ends in the direction a hand expects. Both axes are checked
/// because `deltaX` used to be hardcoded to zero, which made a horizontally
/// scrolling page unreachable.
#[test]
fn the_wheel_scrolls_the_page_in_the_direction_cdp_names() {
    fn wait_axis(engine: &Engine, axis: &str, wanted: impl Fn(f64) -> bool) -> f64 {
        let mut last = 0.0;
        for _ in 0..100 {
            last = engine
                .evaluate(&format!("window.{axis}"))
                .ok()
                .and_then(|value| value.as_f64())
                .unwrap_or(0.0);
            if wanted(last) {
                return last;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        last
    }

    let html = "<!doctype html><html><body style=\"margin:0\">\
        <div style=\"width:4000px;height:4000px;background:linear-gradient(#fff,#000)\"></div>\
        </body></html>";
    let origin = Origin::start(String::from(html));
    let Some(engine) = engine() else {
        return;
    };
    engine
        .navigate_settling(&format!("http://127.0.0.1:{}/", origin.port), Settle::Idle)
        .expect("the tall page loads");

    // A positive deltaY scrolls the page DOWN.
    engine
        .scroll(400.0, 300.0, 0.0, 600.0, true)
        .expect("the wheel dispatches");
    let down = wait_axis(&engine, "scrollY", |y| y > 0.0);
    assert!(
        down > 0.0,
        "a positive deltaY should scroll the page down: {down}"
    );

    // A negative deltaY scrolls it back UP.
    engine
        .scroll(400.0, 300.0, 0.0, -600.0, true)
        .expect("the wheel dispatches");
    let up = wait_axis(&engine, "scrollY", |y| y < down);
    assert!(
        up < down,
        "a negative deltaY should scroll the page up: {down} -> {up}"
    );

    // deltaX has its own axis; it used to be sent as a hardcoded zero.
    engine
        .scroll(400.0, 300.0, 600.0, 0.0, true)
        .expect("the wheel dispatches");
    let right = wait_axis(&engine, "scrollX", |x| x > 0.0);
    assert!(
        right > 0.0,
        "a positive deltaX should scroll the page right: {right}"
    );
    eprintln!("PROOF wheel: down={down} up={up} right={right}");
}

/// Wait until the frame slot holds a frame NEWER than `above`, bounded.
///
/// The pump is a real thread on its own cadence, so a proof waits for the
/// sequence to move instead of sleeping a guessed amount.
fn wait_for_frame(frames: &FrameSlot, above: u64, budget: Duration) -> Option<super::Frame> {
    let deadline = std::time::Instant::now() + budget;
    while std::time::Instant::now() < deadline {
        if frames.seq() > above {
            return frames.latest();
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    None
}

/// Wait until the frame sequence has stopped moving for `idle`.
///
/// A freshly navigated page renders over a few probes (layout, fonts), so the
/// proof first waits for the sequence to go quiet and only then asserts that
/// an unchanged page publishes nothing.
fn wait_for_still_frames(frames: &FrameSlot, idle: Duration, budget: Duration) -> u64 {
    let deadline = std::time::Instant::now() + budget;
    let mut last_seq = frames.seq();
    let mut still_since = std::time::Instant::now();
    while std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
        let seq = frames.seq();
        if seq != last_seq {
            last_seq = seq;
            still_since = std::time::Instant::now();
            continue;
        }
        if still_since.elapsed() >= idle {
            return seq;
        }
    }
    last_seq
}

/// The pump's two measured promises, in one proof on a real page: a published
/// frame is in the byte order the pane draws (BGRA), and an unchanged page
/// publishes nothing while one real change is caught at the fast cadence.
///
/// The discrimination is the same two channels on both sides of the assert: a
/// red page arrives `[0, 0, 255, 255]` (blue first) - which is what makes the
/// pane's render path a plain copy - and after the page turns blue the SAME
/// first byte is the one that moved.
#[test]
fn the_pump_publishes_bgra_and_only_when_the_page_changes() {
    let origin = Origin::start(String::from(
        "<!doctype html><html><body style=\"margin:0;background:#ff0000\">\
         <p id=\"d\">still</p></body></html>",
    ));
    if discover_binary().is_err() {
        eprintln!("SKIP: no Chrome/Chromium binary (set BSH_CHROMIUM_BIN)");
        return;
    }
    let frames = Arc::new(FrameSlot::default());
    let engine = Engine::launch_in(frames.clone(), (800, 600), &scratch_state("pump"))
        .expect("the engine should start");
    let navigation = engine
        .navigate_settling(&format!("http://127.0.0.1:{}/", origin.port), Settle::Idle)
        .expect("navigate answers");
    assert_eq!(navigation, Navigation::Loaded);

    engine.set_streaming(true);
    let first = wait_for_frame(&frames, 0, Duration::from_secs(10))
        .expect("the pump publishes a first frame once it is streaming");
    assert_eq!(
        (first.width, first.height),
        (800, 600),
        "the frame is the viewport"
    );
    assert!(first.bgra.len() >= 4, "a frame has pixels");
    // Red in BGRA is [0, 0, 255, 255]; an unswapped RGBA frame would put 255
    // in the first byte and fail exactly here.
    assert!(
        first.bgra[0] < 40 && first.bgra[1] < 40 && first.bgra[2] > 200,
        "the first pixel must arrive BGRA (red is 0,0,255): {:?}",
        &first.bgra[..4]
    );

    let still = wait_for_still_frames(&frames, Duration::from_millis(200), Duration::from_secs(5));
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(
        frames.seq(),
        still,
        "an unchanged page must publish no frame at all (no decode, no store)"
    );

    engine
        .evaluate("document.body.style.background = '#0000ff'")
        .expect("the page takes the change");
    let changed = wait_for_frame(&frames, still, Duration::from_millis(600))
        .expect("one change is caught at the fast cadence");
    assert!(
        changed.bgra[0] > 200 && changed.bgra[2] < 40,
        "the new frame carries the new colour in the same channel order: {:?}",
        &changed.bgra[..4]
    );
    engine.set_streaming(false);
}

/// The pane's settle is NOT the tool's, measured on one engine and one page:
/// the pane lands one paint beat after the load event while a tool waits the
/// full networkidle window. The margin asserted (150 ms of the 280 ms the two
/// constants differ by) is what keeps this a proof rather than a stopwatch.
#[test]
fn the_pane_settle_lands_before_the_tool_settle() {
    let origin = Origin::start(page());
    let Some(engine) = engine() else {
        return;
    };
    let url = format!("http://127.0.0.1:{}/", origin.port);

    let tool_started = std::time::Instant::now();
    let tool_result = engine
        .navigate_settling(&url, Settle::Idle)
        .expect("the tool navigation answers");
    let tool = tool_started.elapsed();
    assert_eq!(tool_result, Navigation::Loaded);

    let pane_started = std::time::Instant::now();
    let pane_result = engine
        .navigate_settling(&format!("{url}?pane"), Settle::Paint)
        .expect("the pane navigation answers");
    let pane = pane_started.elapsed();
    assert_eq!(pane_result, Navigation::Loaded);

    eprintln!("MEASURE settle: tool={tool:?} pane={pane:?}");
    assert!(
        pane + Duration::from_millis(150) < tool,
        "the pane must not pay the idle window: pane={pane:?} tool={tool:?}"
    );
}

/// The pane publishes visible page pixels without waiting for a slow image
/// request.
///
/// Two halves, and both are the pane's own order: `browser_go` navigates with
/// `Settle::Paint` (the DOM, not the image), and the capture pump starts from
/// the frame clock once the pane has a page. A probe issued DURING a navigation
/// is deliberately not part of this proof: MEASURED here, `Page.captureScreenshot`
/// queued while a page is mid-navigation can wait for the renderer for many
/// seconds, and the pane never issues one there - its navigation is synchronous
/// on the UI thread, so the pump's first probe lands after the document has
/// committed.
#[test]
fn pane_content_does_not_wait_for_slow_subresources() {
    let origin = Origin::start(String::from(
        "<!doctype html><html><head><title>Fast page</title></head><body style=\
         \"margin:0;background:rgb(255,0,0)\">visible content<img src=\"/pending\"></body></html>",
    ));
    if discover_binary().is_err() {
        eprintln!("SKIP: no Chrome/Chromium binary (set BSH_CHROMIUM_BIN)");
        return;
    }
    let url = format!("http://127.0.0.1:{}/", origin.port);
    let frames = Arc::new(FrameSlot::default());
    let engine = Engine::launch_in(
        frames.clone(),
        (800, 600),
        &scratch_state("slow-subresource"),
    )
    .expect("the engine starts");
    let engine = Arc::new(engine);
    // The pane's navigation, measured on its own: `browser_go` is synchronous on
    // the UI thread, so the pump cannot be probing yet.
    let nav_started = std::time::Instant::now();
    let navigation = engine
        .navigate_settling(&url, Settle::Paint)
        .expect("the pane navigation answers");
    let navigation_time = nav_started.elapsed();
    assert_eq!(navigation, Navigation::Loaded);
    assert!(
        navigation_time < Duration::from_millis(600),
        "the pane navigation must not wait for the 800 ms image: {navigation_time:?}"
    );

    // From here on it is the pane's own frame clock: the pump starts because the
    // pane has a page, and its first probe must publish the visible content.
    let started = std::time::Instant::now();
    engine.set_streaming(true);
    // The budget is the HOST's: MEASURED here, the first capture after a
    // navigation whose subresource is still in flight took 1.2 s (it waits for
    // the renderer), so a tight wall-clock bound would fail on a loaded
    // machine. What this proof owns is that the pump publishes the page at all
    // while the image is still pending, and that is what the budget allows.
    let deadline = started + Duration::from_secs(8);
    let mut painted = false;
    let mut above = 0;
    while std::time::Instant::now() < deadline {
        let wait = (deadline - std::time::Instant::now()).min(Duration::from_millis(50));
        if let Some(frame) = wait_for_frame(&frames, above, wait) {
            above = frames.seq();
            // The pump stores BGRA; the page is red, so the RED channel is the
            // third byte. A wrong channel order would read as blue here.
            let (blue, _, red) = (frame.bgra[0], frame.bgra[1], frame.bgra[2]);
            eprintln!(
                "MEASURE pump frame dt={:?} pixel=[{red}, 0, {blue}]",
                started.elapsed()
            );
            if red > 200 && blue < 40 {
                painted = true;
                break;
            }
        }
    }
    let first_paint = started.elapsed();
    assert!(
        painted,
        "the pump did not publish the painted page: {first_paint:?}"
    );
    let page = engine.snapshot(1).expect("the parsed DOM is readable");
    assert_eq!(page.title, "Fast page");
    assert!(page.text.contains("visible content"));
    assert!(
        origin.saw_path("/pending"),
        "the slow request was in flight"
    );
    // Promptness is the NAVIGATION's promise, asserted above at 600 ms. How long
    // one capture takes is the host's: MEASURED 8.3 ms for a still PNG page in
    // the substrate doc, and 55 ms-1.1 s in a software-rendered sandbox where
    // Chrome's compositor has no display link (the first probe pays the warm-up),
    // so a wall-clock bar here would encode one machine's graphics stack rather
    // than this pane's behaviour.
    engine.set_streaming(false);
}

/// A page that animates ON ITS OWN is published at the fast cadence.
///
/// The page changes without any input, so no activity stamp wakes the pump: the
/// capture cadence alone has to keep up. A 25 ms page animation must beat the
/// measured 8 fps of a fixed 120 ms sleep.
#[test]
fn a_self_animating_page_is_published_at_the_fast_cadence() {
    let origin = Origin::start(String::from(
        "<!doctype html><html><body style=\"margin:0\"><p>animating</p>\
         <script>var i = 0; setInterval(function(){ i = (i + 1) % 255;\
           document.body.style.background = 'rgb(' + i + ',' + (255 - i) + ',64)';\
         }, 25);</script></body></html>",
    ));
    if discover_binary().is_err() {
        eprintln!("SKIP: no Chrome/Chromium binary (set BSH_CHROMIUM_BIN)");
        return;
    }
    let frames = Arc::new(FrameSlot::default());
    let engine = Engine::launch_in(frames.clone(), (800, 600), &scratch_state("animated-pump"))
        .expect("the engine should start");
    let navigation = engine
        .navigate_settling(&format!("http://127.0.0.1:{}/", origin.port), Settle::Idle)
        .expect("navigate answers");
    assert_eq!(navigation, Navigation::Loaded);

    let pump_started = std::time::Instant::now();
    engine.set_streaming(true);
    wait_for_frame(&frames, 0, Duration::from_secs(10)).expect("a first frame");
    let first_frame = pump_started.elapsed();
    // The bar is set by the MOTION policy, not the input one: a page that
    // moves on its own is deliberately probed at FRAME_MOTION - half the input
    // rate, because the owner reported a laggy window when page motion drove
    // captures at the input rate - which publishes ~6 frames in a 400 ms
    // window, still ~2x the old 8 fps fixed-sleep rate (3 frames/400 ms) this
    // guard exists against. Requiring the input cadence here would re-create
    // the lag the policy was written to prevent. A shared machine can starve
    // the pump's own decode threads for one wall-clock window (MEASURED: 1
    // frame in 400 ms while the build machine's load average sat at 33), so
    // the bar must be met in ONE window of five. A real cadence regression
    // publishes slowly in every window and still trips.
    let mut best = 0;
    let mut total = 0;
    for _ in 0..5 {
        let before = frames.seq();
        std::thread::sleep(Duration::from_millis(400));
        let published = frames.seq() - before;
        best = best.max(published);
        total += published;
        if best >= 5 {
            break;
        }
    }
    eprintln!(
        "MEASURE live compositor pump: first_frame={first_frame:?}, best window {best} frames/400ms, {total} frames total"
    );
    assert!(
        best >= 5,
        "a page that moves on its own must publish above the old 8 fps fixed-sleep rate in at least one window: best {best} frames/400ms, {total} frames total"
    );
    engine.set_streaming(false);
}

/// The sequence and pixels travel as one mailbox value, and taking a frame
/// consumes it so a later UI sync cannot mistake the old image for a new one.
#[test]
fn the_frame_mailbox_takes_only_a_published_newer_frame() {
    let frames = FrameSlot::default();
    assert!(frames.take_newer(0).is_none());

    frames.store(Arc::new(vec![1, 2, 3, 4]), 1, 1);
    let (seq, frame) = frames.take_newer(0).expect("the published frame is ready");
    assert_eq!(seq, 1);
    assert_eq!(&*frame.bgra, &[1, 2, 3, 4]);
    assert!(
        frames.take_newer(seq).is_none(),
        "the frame was consumed once"
    );
}

/// A right press is a secondary click the page can see, and a middle press is
/// the wheel button.
///
/// The pane used to send `button: "left"` on every event, so a page's own
/// `contextmenu` and `auxclick` handlers never ran: the reader's right click
/// was a left click the page never asked for.
#[test]
fn a_right_press_raises_contextmenu_and_a_middle_press_its_own_button() {
    let html = "<!doctype html><html><body>\
        <div id=\"pad\" style=\"width:400px;height:200px;background:#eee\">pad</div>\
        <script>\
        window.__log = [];\
        ['mousedown','mouseup','contextmenu','auxclick','click'].forEach(function(k){\
          document.addEventListener(k, function(e){\
            window.__log.push([k, e.button, e.detail]); });\
        });\
        </script></body></html>";
    let origin = Origin::start(String::from(html));
    let Some(engine) = engine() else {
        return;
    };
    engine
        .navigate_settling(&format!("http://127.0.0.1:{}/", origin.port), Settle::Idle)
        .expect("the page should load");
    std::thread::sleep(Duration::from_millis(120));

    engine
        .pointer_down(40.0, 40.0, 1, PointerButton::Right, false)
        .expect("the right press");
    engine
        .pointer_up(40.0, 40.0, 1, PointerButton::Right, false)
        .expect("the right release");
    std::thread::sleep(Duration::from_millis(150));
    let log = engine
        .evaluate("JSON.stringify(window.__log)")
        .expect("the log reads");
    let log: serde_json::Value =
        serde_json::from_str(log.as_str().expect("a JSON string")).expect("the log JSON");
    let entries = log.as_array().cloned().unwrap_or_default();
    let saw = |kind: &str, button: u64| {
        entries
            .iter()
            .any(|entry| entry[0].as_str() == Some(kind) && entry[1].as_u64() == Some(button))
    };
    assert!(
        saw("mousedown", 2),
        "a right press must reach the page with button 2: {log}"
    );
    assert!(
        saw("contextmenu", 2),
        "a right press must raise the page's contextmenu: {log}"
    );

    engine
        .evaluate("window.__log = []")
        .expect("the log resets");
    engine
        .pointer_down(40.0, 40.0, 1, PointerButton::Middle, false)
        .expect("the middle press");
    engine
        .pointer_up(40.0, 40.0, 1, PointerButton::Middle, false)
        .expect("the middle release");
    std::thread::sleep(Duration::from_millis(150));
    let log = engine
        .evaluate("JSON.stringify(window.__log)")
        .expect("the log reads");
    let log: serde_json::Value =
        serde_json::from_str(log.as_str().expect("a JSON string")).expect("the log JSON");
    let entries = log.as_array().cloned().unwrap_or_default();
    let saw = |kind: &str, button: u64| {
        entries
            .iter()
            .any(|entry| entry[0].as_str() == Some(kind) && entry[1].as_u64() == Some(button))
    };
    assert!(
        saw("mousedown", 1),
        "a middle press must reach the page with button 1: {log}"
    );
    assert!(
        saw("auxclick", 1),
        "a middle release must be the page's auxclick: {log}"
    );
}

/// A click that opens a new window is shown in THIS pane, not in an invisible
/// one.
///
/// MEASURED: a `target="_blank"` link - which is how most search results link -
/// creates a SECOND page target. The engine attached to one target and never
/// looked at the other, so the pane kept showing the old document and the click
/// appeared dead. The pane now closes the extra target and navigates its own to
/// the URL that was opened, which is also why `Target.setDiscoverTargets` is on
/// from launch.
#[test]
fn a_click_that_opens_a_new_window_is_shown_in_the_pane() {
    let origin = Origin::start(String::from(
        "<!doctype html><html><body style=\"margin:0\">\
         <a id=\"next\" href=\"/next\" target=\"_blank\" \
            style=\"position:absolute;left:0;top:0;width:240px;height:80px;background:#ddd\">next page</a>\
         </body></html>",
    ));
    let Some(engine) = engine() else {
        return;
    };
    let url = format!("http://127.0.0.1:{}/", origin.port);
    engine
        .navigate_settling(&url, Settle::Idle)
        .expect("the page loads");
    // The pane's click, all four events a left press carries.
    engine
        .pointer_down(60.0, 30.0, 1, super::cdp::PointerButton::Left, false)
        .expect("press dispatches");
    engine
        .pointer_up(60.0, 30.0, 1, super::cdp::PointerButton::Left, false)
        .expect("release dispatches");
    // Adoption rides the frame pump, exactly as it does in the pane.
    engine.set_streaming(true);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut landed = false;
    while std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        let path = engine
            .evaluate("location.pathname")
            .expect("the page reads");
        if path.as_str() == Some("/next") {
            landed = true;
            break;
        }
    }
    engine.set_streaming(false);
    assert!(
        landed,
        "the page the click opened must be shown in the pane, not left invisible"
    );
    assert!(
        origin.saw_path("/next"),
        "the opened URL must be the one that navigates this pane"
    );
    // One page per pane: the extra target was closed, not stacked up.
    let mut pages = usize::MAX;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        let targets = engine
            .client()
            .call_browser("Target.getTargets", serde_json::json!({}))
            .expect("the target list reads");
        pages = targets["targetInfos"]
            .as_array()
            .map(|list| list.iter().filter(|info| info["type"] == "page").count())
            .unwrap_or(0);
        if pages == 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(pages, 1, "the popup target must be closed after adoption");
}
