//! Interactive browser integration tests against a real `tgk-ladybird-host`.
//!
//! Covers pointer/key/paste/wheel input, modal dialogs, `<select>` menus, selection/clipboard,
//! navigation history, reload/stop, zoom, `target=_blank` / `window.open`, and pre-navigation
//! snapshots. Skipped cleanly if no host binary is available.

mod common;

use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use tgk_core::json::Json;
use tgk_core::{
    Buttons, Choice, Command, Dialog, DialogAnswer, DialogKind, InputEvent, Key, KeyEvent,
    MenuItem, Modifiers, MouseButton, PixelPoint, PixelSize, PointerEvent, PointerKind,
    PointerShape, Renderer, RendererEvent, Viewport, WheelEvent,
};
use tgk_ladybird::{BRIDGE, LadybirdRenderer, Page};

use self::common::{expect, options, page, real_host, scratch, sink};

const TIMEOUT: Duration = Duration::from_secs(20);

/// Test page with fixed-position controls in a 400×300 viewport (DPR 1).
const CONTROLS: &str = r#"<!doctype html>
<style>
  body { margin: 0; height: 3000px; font: 16px/1 sans-serif }
  #button { position: absolute; left: 10px; top: 10px; width: 100px; height: 40px }
  #field { position: absolute; left: 10px; top: 60px; width: 200px; height: 30px }
  #link { position: absolute; left: 10px; top: 110px; font-size: 20px }
  #choice { position: absolute; left: 10px; top: 150px; width: 120px; height: 30px }
  #text { position: absolute; left: 10px; top: 200px; margin: 0 }
</style>
<button id=button>Press</button>
<input id=field>
<a id=link href="https://example.com/next" title="Goes on">next</a>
<select id=choice>
  <option value=a>Apple</option>
  <optgroup label=Citrus><option value=l>Lemon</option><option value=i disabled>Lime</option></optgroup>
</select>
<p id=text>Some selectable text</p>
<script>BRIDGE</script>
<script>
  button.addEventListener('click', (event) => {
    tgk.postMessage({ click: event.detail });
    if (event.detail === 3) navigator.clipboard.writeText('copied by the page');
  });
  button.addEventListener('dblclick', () => tgk.postMessage({ dblclick: true }));
  choice.addEventListener('change', () => tgk.postMessage({ choice: choice.value }));
  addEventListener('load', () => tgk.rendered());
</script>
"#;

struct Session {
    renderer: LadybirdRenderer,
    page: Page,
    events: Receiver<RendererEvent>,
    directory: PathBuf,
}

impl Session {
    fn start(name: &str, html: &str) -> Option<Self> {
        let session = Self::open(name, html)?;
        expect(&session.events, TIMEOUT, |event| {
            matches!(event, RendererEvent::Rendered).then_some(())
        });
        Some(session)
    }

    fn open(name: &str, html: &str) -> Option<Self> {
        let host = real_host()?;
        let directory = scratch(name);
        let url = page(&directory, &html.replace("BRIDGE", BRIDGE));
        let mut renderer = LadybirdRenderer::new(&options(&host)).expect("host starts");
        let page = renderer.page();
        page.navigate(&url).expect("navigate succeeds");
        let (sink, events) = sink();
        renderer
            .start(Viewport::new(PixelSize::new(400, 300)), sink)
            .expect("renderer starts");
        Some(Self {
            renderer,
            page,
            events,
            directory,
        })
    }

    fn input(&mut self, event: InputEvent) {
        self.renderer.input(event).expect("renderer accepts input");
    }

    fn pointer(&mut self, kind: PointerKind, x: u32, y: u32, buttons: Buttons, clicks: u32) {
        self.input(InputEvent::Pointer(PointerEvent {
            kind,
            position: PixelPoint::new(x, y),
            buttons,
            modifiers: Modifiers::NONE,
            clicks,
        }));
    }

    fn click(&mut self, x: u32, y: u32, clicks: u32) {
        self.pointer(PointerKind::Move, x, y, Buttons::NONE, 0);
        let left = MouseButton::Left;
        self.pointer(PointerKind::Press(left), x, y, Buttons::of(left), clicks);
        self.pointer(PointerKind::Release(left), x, y, Buttons::NONE, clicks);
    }

    fn type_key(&mut self, key: Key, text: Option<&str>) {
        let mut press = KeyEvent::press(key, Modifiers::NONE);
        press.text = text.map(str::to_owned);
        let release = press.release();
        self.input(InputEvent::Key(press));
        self.input(InputEvent::Key(release));
    }

    fn message(&self, key: &str) -> Json {
        expect(&self.events, TIMEOUT, |event| match event {
            RendererEvent::Message(message) => message.get(key).cloned(),
            _ => None,
        })
    }

    /// Polls `expression` every 50 ms until `ready` returns `true` or `TIMEOUT` elapses.
    fn value_when(&self, expression: &str, ready: impl Fn(&Json) -> bool) -> Json {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let request = self.page.evaluate(expression).expect("asked");
            let value = expect(&self.events, TIMEOUT, |event| match event {
                RendererEvent::Reply {
                    request: answered,
                    result,
                } if answered == request => Some(result.expect("the expression evaluates")),
                _ => None,
            });
            if ready(&value) || Instant::now() > deadline {
                return value;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[test]
fn the_pointer_keys_pastes_and_the_wheel_reach_the_page() {
    let Some(mut session) = Session::start("pointer", CONTROLS) else {
        return;
    };
    session.click(50, 30, 1);
    assert_eq!(session.message("click"), Json::Int(1));
    session.click(50, 30, 2);
    assert_eq!(session.message("click"), Json::Int(2));
    assert_eq!(session.message("dblclick"), Json::Bool(true));

    // Send click, keys, paste, and backspace back-to-back to verify strict input ordering.
    session.click(50, 75, 1);
    session.type_key(Key::Char('h'), Some("h"));
    session.type_key(Key::Char('i'), Some("i"));
    session.input(InputEvent::Text(" there".to_owned()));
    session.type_key(Key::Backspace, None);
    let value = session.value_when("field.value", |value| value.as_str() == Some("hi ther"));
    assert_eq!(value.as_str(), Some("hi ther"));

    // Hovering the link should update link URL, pointer cursor, and tooltip.
    session.pointer(PointerKind::Move, 20, 120, Buttons::NONE, 0);
    let mut seen = (false, false, false);
    expect(&session.events, TIMEOUT, |event| {
        match event {
            RendererEvent::Link(Some(url)) => {
                assert_eq!(url, "https://example.com/next");
                seen.0 = true;
            }
            RendererEvent::PointerShape(shape) => seen.1 = shape == PointerShape::Pointer,
            RendererEvent::Tooltip(Some(text)) => {
                assert_eq!(text, "Goes on");
                seen.2 = true;
            }
            _ => {}
        }
        (seen == (true, true, true)).then_some(())
    });
    session.pointer(PointerKind::Move, 300, 280, Buttons::NONE, 0);
    let mut gone = (false, false);
    expect(&session.events, TIMEOUT, |event| {
        match event {
            RendererEvent::Link(None) => gone.0 = true,
            RendererEvent::Tooltip(None) => gone.1 = true,
            _ => {}
        }
        (gone == (true, true)).then_some(())
    });

    session.input(InputEvent::Wheel(WheelEvent {
        position: PixelPoint::new(200, 150),
        delta_x: 0,
        delta_y: 120,
        modifiers: Modifiers::NONE,
    }));
    let scrolled = session.value_when("scrollY", |value| value.as_f64() == Some(120.0));
    assert_eq!(scrolled.as_f64(), Some(120.0));
}

#[test]
fn pastes_wait_for_a_slow_page_to_handle_the_input_before_them() {
    // Busy-wait 300 ms in `mousedown` so a naive paste would overtake the click and key press.
    let page = r"<!doctype html>
<style>body { margin: 0 } #field { position: absolute; left: 10px; top: 10px; width: 200px; height: 30px }</style>
<input id=field>
<script>BRIDGE</script>
<script>
  field.addEventListener('mousedown', () => {
    const end = performance.now() + 300;
    while (performance.now() < end) {}
  });
  addEventListener('load', () => tgk.rendered());
</script>
";
    let Some(mut session) = Session::start("slow-input", page) else {
        return;
    };
    session.click(50, 25, 1);
    session.type_key(Key::Char('a'), Some("a"));
    session.input(InputEvent::Text(" pasted".to_owned()));
    let value = session.value_when("field.value", |value| {
        value
            .as_str()
            .is_some_and(|text| text.len() == "a pasted".len())
    });
    assert_eq!(value.as_str(), Some("a pasted"));
}

#[test]
fn dialogs_and_menus_wait_for_their_answers() {
    let Some(mut session) = Session::start("dialogs", CONTROLS) else {
        return;
    };
    session
        .page
        .run_script(
            "setTimeout(() => {\
               const name = prompt('Your name?', 'Ada');\
               const sure = confirm('Sure?');\
               alert('Done');\
               tgk.postMessage({ answers: [name, sure] });\
             }, 0);",
        )
        .expect("the script runs");
    let dialog = || {
        expect(&session.events, TIMEOUT, |event| match event {
            RendererEvent::Dialog(dialog) => Some(dialog),
            _ => None,
        })
    };
    assert_eq!(
        dialog(),
        Dialog {
            kind: DialogKind::Prompt {
                default: "Ada".to_owned()
            },
            message: "Your name?".to_owned(),
        }
    );
    let mut answer = |answer| {
        session
            .renderer
            .command(Command::CloseDialog(answer))
            .expect("answered");
    };
    answer(DialogAnswer::Accept("Bob".to_owned()));
    // The next dialog comes once the first is answered.
    let dialog = || {
        expect(&session.events, TIMEOUT, |event| match event {
            RendererEvent::Dialog(dialog) => Some(dialog),
            _ => None,
        })
    };
    assert_eq!(dialog().kind, DialogKind::Confirm);
    session
        .renderer
        .command(Command::CloseDialog(DialogAnswer::Cancel))
        .expect("answered");
    assert_eq!(dialog().message, "Done");
    session
        .renderer
        .command(Command::CloseDialog(DialogAnswer::Accept(String::new())))
        .expect("answered");
    assert_eq!(
        session.message("answers"),
        Json::Array(vec![Json::from("Bob"), Json::Bool(false)])
    );

    // The select element's choices, below it, and the choice made.
    session.click(50, 165, 1);
    let menu = expect(&session.events, TIMEOUT, |event| match event {
        RendererEvent::Menu(menu) => Some(menu),
        _ => None,
    });
    assert_eq!(menu.position, PixelPoint::new(10, 180));
    assert_eq!(menu.min_width, 120);
    let choice = |id, label: &str, selected, enabled| Choice {
        id,
        label: label.to_owned(),
        selected,
        enabled,
    };
    assert_eq!(
        menu.items,
        [
            MenuItem::Choice(choice(1, "Apple", true, true)),
            MenuItem::Group {
                label: "Citrus".to_owned(),
                choices: vec![
                    choice(2, "Lemon", false, true),
                    choice(3, "Lime", false, false)
                ],
            },
        ]
    );
    session
        .renderer
        .command(Command::CloseMenu(Some(2)))
        .expect("chosen");
    assert_eq!(session.message("choice"), Json::from("l"));
}

#[test]
fn menus_skip_suggestions_and_stay_open_on_option_change() {
    let Some(mut session) = Session::start("menus", CONTROLS) else {
        return;
    };
    let message_without_menu = |session: &Session, key: &str| {
        expect(&session.events, TIMEOUT, |event| match event {
            RendererEvent::Menu(menu) => panic!("unexpected {menu:?}"),
            RendererEvent::Message(message) => message.get(key).cloned(),
            _ => None,
        })
    };
    session
        .page
        .run_script(
            "field.insertAdjacentHTML('afterend', '<datalist id=fruits><option>apple</datalist>');\
             field.setAttribute('list', 'fruits');\
             field.addEventListener('input', () =>\
               setTimeout(() => tgk.postMessage({ typed: field.value }), 100));",
        )
        .expect("the script runs");
    session.click(50, 75, 1);
    session.type_key(Key::Char('a'), Some("a"));
    assert_eq!(message_without_menu(&session, "typed"), Json::from("a"));

    session.click(50, 165, 1);
    expect(&session.events, TIMEOUT, |event| {
        matches!(event, RendererEvent::Menu(_)).then_some(())
    });
    session
        .page
        .run_script(
            "choice.prepend(new Option('Kiwi', 'k'));\
             setTimeout(() => tgk.postMessage({ changed: true }), 100);",
        )
        .expect("the script runs");
    message_without_menu(&session, "changed");
    session
        .renderer
        .command(Command::CloseMenu(Some(2)))
        .expect("chosen");
    assert_eq!(session.message("choice"), Json::from("l"));
}

#[test]
fn the_selection_and_what_the_page_copies_come_back() {
    let Some(mut session) = Session::start("selection", CONTROLS) else {
        return;
    };
    session
        .page
        .run_script("getSelection().selectAllChildren(text);")
        .expect("selected");
    session.value_when("getSelection().toString()", |value| {
        value.as_str() == Some("Some selectable text")
    });
    session
        .renderer
        .command(Command::ReportSelection)
        .expect("asked");
    let selected = expect(&session.events, TIMEOUT, |event| match event {
        RendererEvent::Selection(text) => Some(text),
        _ => None,
    });
    assert_eq!(selected, "Some selectable text");
    // Triple-clicking triggers `navigator.clipboard.writeText` with user activation.
    session.click(50, 30, 1);
    session.click(50, 30, 2);
    session.click(50, 30, 3);
    let copied = expect(&session.events, TIMEOUT, |event| match event {
        RendererEvent::Clipboard(text) => Some(text),
        _ => None,
    });
    assert_eq!(copied, "copied by the page");
}

#[test]
fn pages_go_back_reload_and_zoom() {
    let Some(mut session) = Session::start("history", CONTROLS) else {
        return;
    };
    let width = session.value_when("innerWidth", |_| true);
    assert_eq!(width.as_f64(), Some(400.0));
    session.page.set_zoom(2.0).expect("zoomed");
    let zoomed = session.value_when("innerWidth", |value| value.as_f64() == Some(200.0));
    assert_eq!(zoomed.as_f64(), Some(200.0));
    session.page.set_zoom(1.0).expect("zoomed");

    let second = page(
        &scratch("history-second"),
        "<!doctype html><title>second</title>",
    );
    // Wait for URL, history flags, and loading completion in any order.
    let settled = |session: &Session| {
        let (mut url, mut history, mut loaded) = (None, None, false);
        expect(&session.events, TIMEOUT, |event| {
            match event {
                RendererEvent::Url(to) => url = Some(to),
                RendererEvent::History { back, forward } => history = Some((back, forward)),
                RendererEvent::Loading(loading) => loaded = !loading,
                _ => {}
            }
            url.clone().zip(history).filter(|_| loaded)
        })
    };
    session.page.navigate(&second).expect("navigated");
    assert_eq!(settled(&session), (second, (true, false)));
    session.page.traverse_history(-1).expect("back");
    let (back, history) = settled(&session);
    assert!(back.ends_with("history/page.html"), "{back}");
    assert_eq!(history, (false, true));
    session.page.reload().expect("reloaded");
    let loading = |session: &Session, loading: bool| {
        expect(&session.events, TIMEOUT, |event| {
            matches!(event, RendererEvent::Loading(now) if now == loading).then_some(())
        });
    };
    loading(&session, true);
    loading(&session, false);
    session.renderer.stop().expect("stopped");
}

#[test]
fn a_zoom_holds_from_before_the_first_page_and_across_pages() {
    let Some(mut session) = Session::open("zoom", "<!doctype html><title>first</title>") else {
        return;
    };
    // Set zoom before the initial navigation finishes, then verify it persists across origins.
    session.page.set_zoom(2.0).expect("zoomed");
    let loaded = |session: &Session| {
        expect(&session.events, TIMEOUT, |event| {
            matches!(event, RendererEvent::Ready).then_some(())
        });
    };
    let width = |session: &Session| {
        session
            .value_when("innerWidth", |value| value.as_f64() == Some(200.0))
            .as_f64()
    };
    loaded(&session);
    assert_eq!(width(&session), Some(200.0));
    session
        .page
        .navigate("data:text/html,<title>second</title>")
        .expect("navigated");
    loaded(&session);
    assert_eq!(width(&session), Some(200.0));
    session.renderer.stop().expect("stopped");
}

#[test]
fn loads_that_wait_for_the_server_stop() {
    let Some(session) = Session::start("stop", CONTROLS) else {
        return;
    };
    // Accept the connection and hold it open without responding.
    let server = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
    let address = format!("http://{}/never", server.local_addr().expect("its address"));
    let waiting = std::thread::spawn(move || server.accept().map(|(stream, _)| stream));
    session.page.navigate(&address).expect("navigated");
    expect(&session.events, TIMEOUT, |event| {
        matches!(event, RendererEvent::Loading(true)).then_some(())
    });
    let _connection = waiting.join().expect("accepted").expect("a connection");
    session.page.stop_loading().expect("stopped");
    expect(&session.events, TIMEOUT, |event| {
        matches!(event, RendererEvent::Loading(false)).then_some(())
    });
    // The page stays as it was.
    let url = session.value_when("location.href", |_| true);
    assert!(
        url.as_str()
            .is_some_and(|url| url.ends_with("stop/page.html")),
        "{url:?}"
    );
}

#[test]
fn pages_opened_in_new_windows_show_in_the_view() {
    let opener = r#"<!doctype html>
<style>body { margin: 0 } a, button { position: absolute; left: 10px; width: 100px; height: 40px }</style>
<a id=away href="second.html" target=_blank style="top: 10px; display: block">away</a>
<button id=open style="top: 60px" onclick="window.open('third.html')">open</button>
<script>BRIDGE</script>
<script>addEventListener('load', () => tgk.rendered());</script>
"#;
    let Some(mut session) = Session::start("windows", opener) else {
        return;
    };
    for name in ["second", "third"] {
        let html = format!("<!doctype html><title>{name}</title>");
        std::fs::write(session.directory.join(format!("{name}.html")), html).expect("written");
    }
    let url_ending = |session: &Session, ending: &str| {
        expect(&session.events, TIMEOUT, |event| match event {
            RendererEvent::Url(url) if url.ends_with(ending) => Some(url),
            _ => None,
        })
    };
    session.click(50, 30, 1);
    url_ending(&session, "/second.html");
    session.page.traverse_history(-1).expect("back");
    url_ending(&session, "windows/page.html");
    // Restoring from bfcache skips a full load event, so wait until the button is back in DOM.
    session.value_when("document.getElementById('open') !== null", |value| {
        value == &Json::Bool(true)
    });
    session.click(50, 80, 1);
    url_ending(&session, "/third.html");
}

#[test]
fn no_picture_is_painted_before_a_page_tgk_asked_for() {
    let Some(host) = real_host() else {
        return;
    };
    let mut renderer = LadybirdRenderer::new(&options(&host)).expect("the host starts");
    let (sink, events) = sink();
    renderer
        .start(Viewport::new(PixelSize::new(400, 300)), sink)
        .expect("the renderer starts");
    // Before any requested navigation commits, snapshots must return `None` rather than capturing
    // Ladybird's initial blank document.
    let request = renderer.page().snapshot().expect("asked");
    let picture = expect(&events, TIMEOUT, |event| match event {
        RendererEvent::Snapshot {
            request: answered,
            picture,
        } if answered == request => Some(picture),
        _ => None,
    });
    assert!(picture.is_none(), "unexpected snapshot of blank document");
    renderer.stop().expect("stops");
}
