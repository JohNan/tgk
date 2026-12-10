//! `tg web`: fullscreen interactive browser session (or offline PNG capture with `--output`).
//!
//! Renders a web page below an optional toolbar (back, forward, reload/stop, and address bar),
//! handles platform-native browser shortcuts, and restarts Ladybird once if the host stops.

use tgk::ladybird::{CaptureOptions, LadybirdError, LadybirdRenderer, Page, Wait};
use tgk::term::{Key, KeyEvent, Modifiers};
use tgk::{
    App, AppError, DisplayMode, Event, Exit, KeyChord, Keyboard, RendererError, RendererEvent,
    Shortcuts, Step, SurfaceId, SurfaceOptions, Toolbar, ToolbarAction,
};

use crate::Error;
use crate::cli::value::CssSize;
use crate::cli::{GlobalOptions, Web};
use crate::ladybird;
use crate::session;

const ZOOM_LEVELS: [f64; 16] = [
    0.3, 0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0, 5.0,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Location,
    Reload,
    Back,
    Forward,
    ZoomIn,
    ZoomOut,
    ZoomReset,
}

// On macOS, bind each shortcut with both ⌘ and ⌃ because terminals intercept several ⌘ chords
// (see `kept`). ⌘/⌥ + arrow keys are left to the page for text editing.
const MAC_KEYS: [(Key, Modifiers, Action); 9] = [
    (Key::Char('l'), Modifiers::NONE, Action::Location),
    (Key::Char('r'), Modifiers::NONE, Action::Reload),
    (Key::Char('['), Modifiers::NONE, Action::Back),
    (Key::Char(']'), Modifiers::NONE, Action::Forward),
    (Key::Char('='), Modifiers::NONE, Action::ZoomIn),
    // `+` arrives as Shift+= on most layouts, or as a literal `+`.
    (Key::Char('='), Modifiers::SHIFT, Action::ZoomIn),
    (Key::Char('+'), Modifiers::NONE, Action::ZoomIn),
    (Key::Char('-'), Modifiers::NONE, Action::ZoomOut),
    (Key::Char('0'), Modifiers::NONE, Action::ZoomReset),
];

const PC_KEYS: [(KeyChord, Action); 12] = [
    (
        KeyChord::new(Key::Char('l'), Modifiers::CTRL),
        Action::Location,
    ),
    (
        KeyChord::new(Key::Char('r'), Modifiers::CTRL),
        Action::Reload,
    ),
    (KeyChord::new(Key::F(5), Modifiers::NONE), Action::Reload),
    (KeyChord::new(Key::Left, Modifiers::ALT), Action::Back),
    (KeyChord::new(Key::Right, Modifiers::ALT), Action::Forward),
    // Ghostty on macOS translates Option+←/→ to Alt+B/F (also over SSH to Linux).
    (KeyChord::new(Key::Char('b'), Modifiers::ALT), Action::Back),
    (
        KeyChord::new(Key::Char('f'), Modifiers::ALT),
        Action::Forward,
    ),
    (
        KeyChord::new(Key::Char('='), Modifiers::CTRL),
        Action::ZoomIn,
    ),
    (
        KeyChord::new(
            Key::Char('='),
            Modifiers::from_bits(Modifiers::CTRL.bits() | Modifiers::SHIFT.bits()),
        ),
        Action::ZoomIn,
    ),
    (
        KeyChord::new(Key::Char('+'), Modifiers::CTRL),
        Action::ZoomIn,
    ),
    (
        KeyChord::new(Key::Char('-'), Modifiers::CTRL),
        Action::ZoomOut,
    ),
    (
        KeyChord::new(Key::Char('0'), Modifiers::CTRL),
        Action::ZoomReset,
    ),
];

const HINT: [(&[Action], &str); 4] = [
    (&[Action::Location], "address"),
    (&[Action::Reload], "reload"),
    (&[Action::Back, Action::Forward], "history"),
    (
        &[Action::ZoomIn, Action::ZoomOut, Action::ZoomReset],
        "zoom",
    ),
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct Keys {
    keyboard: Keyboard,
    chords: Vec<(KeyChord, Action)>,
}

impl Keys {
    fn new(keyboard: Keyboard, show_toolbar: bool) -> Self {
        let chords = match keyboard {
            Keyboard::Mac => [Modifiers::SUPER, Modifiers::CTRL]
                .into_iter()
                .flat_map(|held| {
                    MAC_KEYS
                        .iter()
                        .map(move |&(key, with, action)| (KeyChord::new(key, held | with), action))
                })
                .collect(),
            Keyboard::Pc => PC_KEYS.to_vec(),
        };
        // Without a toolbar, pass address-bar shortcuts through to the page.
        let chords = chords
            .into_iter()
            .filter(|&(_, action)| show_toolbar || action != Action::Location)
            .collect();
        Self { keyboard, chords }
    }

    fn action(&self, key: &KeyEvent) -> Option<Action> {
        self.chords
            .iter()
            .find(|(chord, _)| chord.matches(key))
            .map(|&(_, action)| action)
    }

    // Pick the first chord for `action` that actually reaches tg in this terminal.
    fn named(&self, action: Action, reaching: &impl Fn(KeyChord) -> bool) -> Option<KeyChord> {
        let chords = || {
            self.chords
                .iter()
                .filter(move |&&(_, of)| of == action)
                .map(|&(chord, _)| chord)
        };
        chords()
            .find(|&chord| reaching(chord))
            .or_else(|| chords().next())
    }

    fn label(&self, action: Action, reaching: &impl Fn(KeyChord) -> bool) -> String {
        self.named(action, reaching)
            .map_or_default(|chord| chord.label(self.keyboard))
    }

    fn hint(&self, quit: Option<KeyChord>, reaching: &impl Fn(KeyChord) -> bool) -> String {
        let mut items: Vec<String> = HINT
            .iter()
            .filter_map(|&(actions, words)| {
                let chords: Option<Vec<KeyChord>> = actions
                    .iter()
                    .map(|&action| self.named(action, reaching))
                    .collect();
                Some(format!("{} {words}", self.together(&chords?)))
            })
            .collect();
        if let Some(quit) = quit {
            items.push(format!("{} quit", quit.label(self.keyboard)));
        }
        items.join(" · ")
    }

    // Group shared PC modifiers (`Ctrl+=/-/0`); keep Mac chords separate (`⌘[ ⌘]`).
    fn together(&self, chords: &[KeyChord]) -> String {
        match (self.keyboard, chords) {
            (Keyboard::Pc, [first, rest @ ..])
                if rest.iter().all(|chord| chord.modifiers == first.modifiers) =>
            {
                let mut text = first.label(self.keyboard);
                for chord in rest {
                    text.push('/');
                    text.push_str(&KeyChord::new(chord.key, Modifiers::NONE).label(self.keyboard));
                }
                text
            }
            _ => chords
                .iter()
                .map(|chord| chord.label(self.keyboard))
                .collect::<Vec<_>>()
                .join(" "),
        }
    }
}

// Chords intercepted by macOS terminals by default: font zoom (⌘=/+/−/0) everywhere, Ghostty
// split navigation (⌘[/⌘]), and kitty clear/resize (⌘L/⌘R).
fn kept(terminal: Option<&str>, chord: KeyChord) -> bool {
    let is = |name: &str| terminal.is_some_and(|terminal| terminal.eq_ignore_ascii_case(name));
    chord.modifiers.contains(Modifiers::SUPER)
        && match chord.key {
            Key::Char('=' | '+' | '-' | '0') => true,
            Key::Char('[' | ']') => is("ghostty"),
            Key::Char('l' | 'r') => is("kitty"),
            _ => false,
        }
}

// ⌘ chords only arrive when the kitty keyboard protocol is active and the terminal doesn't bind
// them.
fn reaches(chord: KeyChord, protocol: bool, terminal: Option<&str>) -> bool {
    !chord.modifiers.contains(Modifiers::SUPER) || (protocol && !kept(terminal, chord))
}

pub(crate) fn run(web: &Web, global: &GlobalOptions) -> Result<(), Error> {
    if web.output.is_some() {
        crate::output_takes_none(&[("--no-toolbar", web.no_toolbar)])?;
    }
    let url = ladybird::address(&web.url).ok_or_else(|| Error::Address(web.url.clone()))?;
    if let Some(output) = &web.output {
        let zoom = web.zoom.map(|zoom| f64::from(zoom.get()));
        let options = CaptureOptions::new(Wait::Load);
        return ladybird::write_page(global, &url, web.viewport, zoom, options, output);
    }
    session::require_terminal()?;
    let renderer = start(global, &url)?;
    let keys = Keys::new(Keyboard::current(), !web.no_toolbar);
    let (address, others): (Vec<_>, Vec<_>) = keys
        .chords
        .iter()
        .partition(|&&(_, action)| action == Action::Location);
    let shortcuts = Shortcuts::default()
        .with_address(address.into_iter().map(|&(chord, _)| chord))
        .with_application(others.into_iter().map(|&(chord, _)| chord));
    let options = session::options(global, global.trace.clone()).shortcuts(shortcuts);
    let mut app = session::open(options)?;
    let browsed = browse(&mut app, web, global, renderer, url, keys);
    let closed = app.close().map_err(Error::App);
    browsed.and(closed)
}

fn start(global: &GlobalOptions, url: &str) -> Result<LadybirdRenderer, Error> {
    let renderer = ladybird::start_interactive(global)?;
    renderer.page().navigate(url).map_err(Error::Ladybird)?;
    Ok(renderer)
}

struct Browser {
    surface: SurfaceId,
    page: Page,
    keys: Keys,
    reload: String,
    toolbar: Toolbar,
    show_toolbar: bool,
    zoom: f64,
    viewport: Option<CssSize>,
    restarted: bool,
}

fn browse(
    app: &mut App,
    web: &Web,
    global: &GlobalOptions,
    renderer: LadybirdRenderer,
    url: String,
    keys: Keys,
) -> Result<(), Error> {
    let page = renderer.page();
    let show_toolbar = !web.no_toolbar;
    let mut toolbar = Toolbar::default();
    toolbar.address = url;
    toolbar.loading = true;
    // Set up the toolbar before adding the surface so the page reserves space below it.
    if show_toolbar {
        app.set_toolbar(Some(&toolbar)).map_err(Error::App)?;
    }
    let surface = app
        .add_surface(
            DisplayMode::Fullscreen { chrome_rows: 0 },
            SurfaceOptions::default().interactive(true),
            Some(Box::new(renderer)),
        )
        .map_err(Error::App)?;
    let capabilities = app.capabilities();
    let protocol = capabilities.keyboard.is_some();
    let terminal = capabilities
        .version
        .as_ref()
        .map(|version| version.name.clone());
    let reaching = |chord| reaches(chord, protocol, terminal.as_deref());
    let hint = keys.hint(Shortcuts::default().quit.first().copied(), &reaching);
    let reload = keys.label(Action::Reload, &reaching);
    let mut browser = Browser {
        surface,
        page,
        keys,
        reload,
        toolbar,
        show_toolbar,
        zoom: web.zoom.map_or(1.0, |zoom| f64::from(zoom.get())),
        viewport: web.viewport,
        restarted: false,
    };
    browser.apply_zoom(app, false)?;
    app.notice(&hint);
    loop {
        match app.next(None).map_err(Error::App)? {
            Step::Exit(Exit::Quit) => return Ok(()),
            Step::Exit(exit) => return Err(Error::App(AppError::Interrupted(exit))),
            Step::Event(Event::Key(key)) => {
                if let Some(action) = browser.keys.action(&key) {
                    browser.act(app, action)?;
                }
            }
            Step::Event(Event::Toolbar(action)) => browser.on_toolbar(app, action)?,
            Step::Event(Event::Surface(_, event)) => browser.on_page(app, global, event)?,
            Step::Event(Event::Resized(_)) if browser.viewport.is_some() => {
                browser.apply_zoom(app, false)?;
            }
            _ => {}
        }
    }
}

impl Browser {
    fn act(&mut self, app: &mut App, action: Action) -> Result<(), Error> {
        let page = &self.page;
        match action {
            Action::Location => {
                app.focus_address();
            }
            Action::Reload => page.reload().map_err(Error::Ladybird)?,
            Action::Back => page.traverse_history(-1).map_err(Error::Ladybird)?,
            Action::Forward => page.traverse_history(1).map_err(Error::Ladybird)?,
            Action::ZoomIn => {
                let zoom = ZOOM_LEVELS
                    .into_iter()
                    .find(|&level| level > self.zoom + 1e-6);
                self.zoom_to(app, zoom.unwrap_or(self.zoom))?;
            }
            Action::ZoomOut => {
                let zoom = ZOOM_LEVELS
                    .into_iter()
                    .rev()
                    .find(|&level| level < self.zoom - 1e-6);
                self.zoom_to(app, zoom.unwrap_or(self.zoom))?;
            }
            Action::ZoomReset => self.zoom_to(app, 1.0)?,
        }
        Ok(())
    }

    fn on_toolbar(&mut self, app: &mut App, action: ToolbarAction) -> Result<(), Error> {
        match action {
            ToolbarAction::Back => self.act(app, Action::Back),
            ToolbarAction::Forward => self.act(app, Action::Forward),
            ToolbarAction::Reload => self.act(app, Action::Reload),
            ToolbarAction::Stop => self.page.stop_loading().map_err(Error::Ladybird),
            ToolbarAction::Go(text) => {
                let Some(url) = ladybird::address(&text) else {
                    app.notice(&format!("Invalid address: {text}"));
                    return Ok(());
                };
                self.page.navigate(&url).map_err(Error::Ladybird)?;
                self.toolbar.address = url;
                self.toolbar.title.clear();
                self.show(app)
            }
            _ => Ok(()),
        }
    }

    fn show(&self, app: &mut App) -> Result<(), Error> {
        if self.show_toolbar {
            app.set_toolbar(Some(&self.toolbar)).map_err(Error::App)?;
        }
        Ok(())
    }

    fn zoom_to(&mut self, app: &mut App, zoom: f64) -> Result<(), Error> {
        self.zoom = zoom;
        self.apply_zoom(app, true)
    }

    fn apply_zoom(&self, app: &mut App, announce: bool) -> Result<(), Error> {
        let fit = self
            .viewport
            .map_or(1.0, |css| fit_zoom(app, self.surface, css));
        self.page
            .set_zoom(fit * self.zoom)
            .map_err(Error::Ladybird)?;
        if announce {
            app.notice(&format!("Zoom {:.0}%", self.zoom * 100.0));
        }
        Ok(())
    }

    fn on_page(
        &mut self,
        app: &mut App,
        global: &GlobalOptions,
        event: RendererEvent,
    ) -> Result<(), Error> {
        let toolbar = &mut self.toolbar;
        match event {
            RendererEvent::Title(title) => toolbar.title = title,
            RendererEvent::Url(url) => {
                toolbar.address = url;
                toolbar.title.clear();
            }
            RendererEvent::Loading(loading) => toolbar.loading = loading,
            RendererEvent::History { back, forward } => {
                toolbar.back = back;
                toolbar.forward = forward;
            }
            RendererEvent::Error(RendererError::Failed(error)) => {
                match error.downcast_ref::<LadybirdError>() {
                    Some(LadybirdError::Crashed { reason }) => {
                        app.notice(&format!(
                            "Page crashed: {reason}. Press {} to reload",
                            self.reload
                        ));
                    }
                    _ => app.notice(&format!("Ladybird error: {error}")),
                }
            }
            RendererEvent::Closed => self.restart(app, global)?,
            _ => return Ok(()),
        }
        self.show(app)
    }

    fn restart(&mut self, app: &mut App, global: &GlobalOptions) -> Result<(), Error> {
        if self.restarted {
            return Err(Error::Ladybird(LadybirdError::Unexpected(
                "Ladybird host stopped again".to_owned(),
            )));
        }
        self.restarted = true;
        app.notice("Ladybird stopped; restarting...");
        let renderer = start(global, &self.toolbar.address)?;
        self.page = renderer.page();
        app.replace_renderer(self.surface, Box::new(renderer))
            .map_err(Error::App)?;
        self.toolbar.loading = true;
        self.toolbar.back = false;
        self.toolbar.forward = false;
        self.apply_zoom(app, false)
    }
}

fn fit_zoom(app: &App, surface: SurfaceId, css: CssSize) -> f64 {
    let Some(size) = app.surface_size(surface) else {
        return 1.0;
    };
    let ratio = f64::from(app.device_pixel_ratio());
    let width = f64::from(size.width) / (ratio * f64::from(css.width.get()));
    let height = f64::from(size.height) / (ratio * f64::from(css.height.get()));
    width
        .min(height)
        .clamp(ZOOM_LEVELS[0], ZOOM_LEVELS[ZOOM_LEVELS.len() - 1])
}

#[cfg(test)]
mod tests {
    use tgk::term::KeyKind;

    use super::*;

    fn press(key: Key, modifiers: Modifiers) -> KeyEvent {
        KeyEvent::press(key, modifiers)
    }

    #[test]
    fn a_macs_keys_are_taken_with_command_or_control() {
        let keys = Keys::new(Keyboard::Mac, true);
        let command = Modifiers::SUPER;
        let control = Modifiers::CTRL;
        for (key, modifiers, expected) in [
            (Key::Char('l'), command, Some(Action::Location)),
            (Key::Char('l'), control, Some(Action::Location)),
            (Key::Char('r'), command, Some(Action::Reload)),
            (Key::Char('r'), control, Some(Action::Reload)),
            (Key::Char('['), command, Some(Action::Back)),
            (Key::Char(']'), control, Some(Action::Forward)),
            (
                Key::Char('='),
                command | Modifiers::SHIFT,
                Some(Action::ZoomIn),
            ),
            (Key::Char('+'), control, Some(Action::ZoomIn)),
            (Key::Char('-'), command, Some(Action::ZoomOut)),
            (Key::Char('0'), control, Some(Action::ZoomReset)),
            (Key::Left, command, None),
            (Key::Left, Modifiers::ALT, None),
            (Key::Char('b'), Modifiers::ALT, None),
            (Key::Char('c'), command, None),
            (Key::F(5), Modifiers::NONE, None),
            (Key::Char('l'), Modifiers::NONE, None),
        ] {
            assert_eq!(
                keys.action(&press(key, modifiers)),
                expected,
                "{key:?} {modifiers}"
            );
        }
        let release = press(Key::Char('r'), command).with_kind(KeyKind::Release);
        assert_eq!(keys.action(&release), None);
    }

    #[test]
    fn a_pcs_keys_are_taken_with_ctrl_or_alt() {
        let keys = Keys::new(Keyboard::Pc, true);
        let shifted = Modifiers::CTRL | Modifiers::SHIFT;
        for (key, modifiers, expected) in [
            (Key::Char('l'), Modifiers::CTRL, Some(Action::Location)),
            (Key::F(5), Modifiers::NONE, Some(Action::Reload)),
            (Key::Left, Modifiers::ALT, Some(Action::Back)),
            (Key::Char('f'), Modifiers::ALT, Some(Action::Forward)),
            (Key::Char('='), shifted, Some(Action::ZoomIn)),
            (Key::Char('-'), Modifiers::CTRL, Some(Action::ZoomOut)),
            (Key::Char('0'), Modifiers::CTRL, Some(Action::ZoomReset)),
            (Key::Char('l'), Modifiers::SUPER, None),
            (Key::Char('l'), Modifiers::NONE, None),
            (Key::Left, Modifiers::NONE, None),
        ] {
            assert_eq!(
                keys.action(&press(key, modifiers)),
                expected,
                "{key:?} {modifiers}"
            );
        }
        let release = press(Key::F(5), Modifiers::NONE).with_kind(KeyKind::Release);
        assert_eq!(keys.action(&release), None);
    }

    #[test]
    fn without_the_status_row_the_page_has_the_address_keys() {
        for keyboard in [Keyboard::Mac, Keyboard::Pc] {
            let keys = Keys::new(keyboard, false);
            assert!(
                keys.chords
                    .iter()
                    .all(|&(_, action)| action != Action::Location)
            );
            assert_eq!(keys.action(&press(Key::Char('l'), Modifiers::CTRL)), None);
            assert!(!keys.hint(None, &|_| true).contains("address"));
        }
    }

    #[test]
    fn the_hint_names_keys_that_reach_tg_in_the_terminal() {
        let quit = Some(KeyChord::new(Key::Char('q'), Modifiers::CTRL));
        let mac = Keys::new(Keyboard::Mac, true);
        let hint = |protocol, terminal| mac.hint(quit, &|chord| reaches(chord, protocol, terminal));
        assert_eq!(
            hint(true, Some("ghostty")),
            "⌘L address · ⌘R reload · ⌃[ ⌃] history · ⌃= ⌃- ⌃0 zoom · ⌃Q quit"
        );
        assert_eq!(
            hint(true, Some("kitty")),
            "⌃L address · ⌃R reload · ⌘[ ⌘] history · ⌃= ⌃- ⌃0 zoom · ⌃Q quit"
        );
        assert_eq!(
            hint(true, None),
            "⌘L address · ⌘R reload · ⌘[ ⌘] history · ⌃= ⌃- ⌃0 zoom · ⌃Q quit"
        );
        // Without the kitty keyboard protocol (e.g. tmux), ⌘ chords never arrive.
        assert_eq!(
            hint(false, Some("tmux")),
            "⌃L address · ⌃R reload · ⌃[ ⌃] history · ⌃= ⌃- ⌃0 zoom · ⌃Q quit"
        );
        assert_eq!(
            mac.label(Action::Reload, &|chord| reaches(chord, true, Some("kitty"))),
            "⌃R"
        );
        let pc = Keys::new(Keyboard::Pc, true).hint(quit, &|chord| reaches(chord, true, None));
        assert_eq!(
            pc,
            "Ctrl+L address · Ctrl+R reload · Alt+←/→ history · Ctrl+=/-/0 zoom · Ctrl+Q quit"
        );
        assert!(pc.chars().count() <= 80);
        // Fall back to the first chord when none are reachable.
        assert_eq!(mac.label(Action::Location, &|_| false), "⌘L");
    }

    #[test]
    fn terminals_keep_the_keys_of_their_defaults() {
        let command = |c| KeyChord::new(Key::Char(c), Modifiers::SUPER);
        for c in ['=', '+', '-', '0'] {
            assert!(kept(None, command(c)), "{c}");
        }
        assert!(kept(Some("Ghostty"), command('[')) && !kept(Some("kitty"), command('[')));
        assert!(kept(Some("kitty"), command('l')) && !kept(Some("ghostty"), command('l')));
        assert!(!kept(
            Some("kitty"),
            KeyChord::new(Key::Char('l'), Modifiers::CTRL)
        ));
        assert!(!reaches(command('l'), false, Some("ghostty")));
        assert!(reaches(command('l'), true, Some("ghostty")));
    }
}
