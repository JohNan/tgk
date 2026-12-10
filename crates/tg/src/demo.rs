//! `tg demo` (animated ECharts showcase) and hidden `tg dev` (motion and input test galleries).

use std::fmt::Write as _;
use std::io::{self, Write as _};

use tgk::ladybird::{LadybirdError, LadybirdRenderer};
use tgk::log::Level;
use tgk::term::{Key, KeyEvent, Modifiers};
use tgk::{
    App, AppError, ConsoleLevel, DisplayMode, Event, Exit, KeyChord, Keyboard, Renderer,
    RendererEvent, Shortcuts, Step, SurfaceId, SurfaceOptions, SyntheticRenderer, Workload,
};

use crate::Error;
use crate::cli::{self, Dev, GlobalOptions};
use crate::ladybird;
use crate::pages::{self, DemoPage, Mover};
use crate::session;

const GALLERIES: [(&str, &str); 2] = [
    (
        "motion",
        "fullscreen motion with dynamic resolution (synthetic, map, dashboard)",
    ),
    (
        "input",
        "interactive tester for keyboard, pointer, wheel, and paste events",
    ),
];

pub(crate) fn run(global: &GlobalOptions) -> Result<(), Error> {
    gallery(global, Keys::Charts, vec![WALKTHROUGH])
}

pub(crate) fn dev(dev: &Dev, global: &GlobalOptions) -> Result<(), Error> {
    if dev.list {
        let mut list = String::new();
        for (name, description) in GALLERIES {
            let _ = writeln!(list, "{name:<8} {description}");
        }
        return io::stdout()
            .lock()
            .write_all(list.as_bytes())
            .map_err(Error::Output);
    }
    match &dev.gallery {
        None => gallery(global, Keys::Showcase, showcase()),
        Some(cli::Gallery::Motion) => gallery(
            global,
            Keys::Motion,
            MOTION.map(|(_, exhibit, _)| exhibit).to_vec(),
        ),
        Some(cli::Gallery::Input) => {
            session::require_terminal()?;
            let renderer = ladybird::start_interactive(global)?;
            let mut app = session::open(session::options(global, global.trace.clone()))?;
            let shown = input(&mut app, renderer);
            let closed = app.close().map_err(Error::App);
            shown.and(closed)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Exhibit {
    Synthetic(Workload),
    Page(DemoPage),
}

const WALKTHROUGH: Exhibit = Exhibit::Page(DemoPage::Walkthrough);

impl Exhibit {
    fn needs_ladybird(self) -> bool {
        !matches!(self, Self::Synthetic(_))
    }

    fn title(self) -> &'static str {
        match self {
            Self::Synthetic(Workload::Motion) => "Synthetic full motion",
            Self::Synthetic(Workload::Partial) => "Moving boxes",
            Self::Synthetic(_) => "Scrolling text",
            Self::Page(DemoPage::Walkthrough) => "Chart showcase",
            Self::Page(DemoPage::Map) => "Pannable map",
            Self::Page(DemoPage::Dashboard) => "Streaming dashboard",
            Self::Page(DemoPage::Article) => "Article",
            Self::Page(DemoPage::Input) => "Input tester",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Synthetic(_) => "synthetic motion",
            Self::Page(page) => page.name(),
        }
    }
}

const MOTION: [(char, Exhibit, &str); 5] = [
    ('1', Exhibit::Synthetic(Workload::Motion), "motion"),
    ('2', Exhibit::Synthetic(Workload::Partial), "boxes"),
    ('3', Exhibit::Synthetic(Workload::Text), "text"),
    ('4', Exhibit::Page(DemoPage::Map), "map"),
    ('5', Exhibit::Page(DemoPage::Dashboard), "charts"),
];

const PAUSE: KeyChord = KeyChord::new(Key::Char(' '), Modifiers::NONE);
const PREVIOUS: KeyChord = KeyChord::new(Key::Left, Modifiers::NONE);
const NEXT: KeyChord = KeyChord::new(Key::Right, Modifiers::NONE);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Keys {
    Charts,
    Motion,
    Showcase,
}

impl Keys {
    fn shortcuts(self) -> Shortcuts {
        match self {
            Self::Charts => Shortcuts::default().with_application([PREVIOUS, NEXT, PAUSE]),
            Self::Motion => Shortcuts::default().with_application(
                MOTION
                    .map(|(digit, ..)| KeyChord::new(Key::Char(digit), Modifiers::NONE))
                    .into_iter()
                    .chain([PAUSE]),
            ),
            Self::Showcase => Shortcuts::default().with_application([PREVIOUS, NEXT]),
        }
    }

    fn status_row(self) -> bool {
        self != Self::Charts
    }
}

fn showcase() -> Vec<Exhibit> {
    MOTION
        .map(|(_, exhibit, _)| exhibit)
        .into_iter()
        .chain([Exhibit::Page(DemoPage::Input)])
        .collect()
}

struct Gallery<'a> {
    global: &'a GlobalOptions,
    keys: Keys,
    exhibits: Vec<Exhibit>,
    index: usize,
    surface: SurfaceId,
    mover: Mover,
    paused: bool,
    without_ladybird: bool,
}

fn gallery(global: &GlobalOptions, keys: Keys, exhibits: Vec<Exhibit>) -> Result<(), Error> {
    let mut index = 0;
    let mut unavailable = None;
    let (renderer, mover) = match exhibits[0] {
        Exhibit::Synthetic(workload) => synthetic(workload),
        exhibit @ Exhibit::Page(_) => {
            session::require_terminal()?;
            match ladybird::start_interactive(global) {
                Ok(renderer) => {
                    let page = renderer.page();
                    (Box::new(renderer) as Box<dyn Renderer>, Mover::Page(page))
                }
                Err(error) => {
                    let Some((without, workload)) = first_synthetic(&exhibits) else {
                        return Err(error);
                    };
                    index = without;
                    unavailable = Some(needs_ladybird(exhibit, &error));
                    synthetic(workload)
                }
            }
        }
    };
    let options = session::options(global, global.trace.clone()).shortcuts(keys.shortcuts());
    let mut app = session::open(options)?;
    let shown = (|| {
        let surface = app
            .add_surface(
                DisplayMode::Fullscreen {
                    chrome_rows: u16::from(keys.status_row()),
                },
                SurfaceOptions::default().interactive(true),
                Some(renderer),
            )
            .map_err(Error::App)?;
        if let Some(problem) = &unavailable {
            session::warn(&mut app, problem);
        }
        let mut gallery = Gallery {
            global,
            keys,
            exhibits,
            index,
            surface,
            mover,
            paused: false,
            without_ladybird: unavailable.is_some(),
        };
        gallery.load(&app)?;
        gallery.run(&mut app)
    })();
    let closed = app.close().map_err(Error::App);
    shown.and(closed)
}

fn synthetic(workload: Workload) -> (Box<dyn Renderer>, Mover) {
    let (renderer, control) = SyntheticRenderer::new(workload);
    (Box::new(renderer), Mover::Synthetic(control))
}

fn first_synthetic(exhibits: &[Exhibit]) -> Option<(usize, Workload)> {
    exhibits
        .iter()
        .enumerate()
        .find_map(|(index, exhibit)| match exhibit {
            Exhibit::Synthetic(workload) => Some((index, *workload)),
            Exhibit::Page(_) => None,
        })
}

fn needs_ladybird(exhibit: Exhibit, error: &Error) -> String {
    format!("{} requires Ladybird: {error}", exhibit.name())
}

impl Gallery<'_> {
    fn run(&mut self, app: &mut App) -> Result<(), Error> {
        self.show_status(app);
        loop {
            match app.next(None).map_err(Error::App)? {
                Step::Event(Event::Key(key)) => self.key(app, &key)?,
                Step::Event(Event::Surface(_, event)) => self.on_page(app, event)?,
                Step::Exit(Exit::Quit) => return Ok(()),
                Step::Exit(exit) => return Err(Error::App(AppError::Interrupted(exit))),
                _ => continue,
            }
            self.show_status(app);
        }
    }

    fn key(&mut self, app: &mut App, key: &KeyEvent) -> Result<(), Error> {
        let chosen = match self.keys {
            Keys::Charts | Keys::Motion if PAUSE.matches(key) => {
                self.paused = !self.paused;
                return self.mover.set_moving(!self.paused);
            }
            Keys::Charts if PREVIOUS.matches(key) || NEXT.matches(key) => {
                return self.turn(NEXT.matches(key));
            }
            Keys::Motion => MOTION.iter().position(|&(digit, ..)| {
                KeyChord::new(Key::Char(digit), Modifiers::NONE).matches(key)
            }),
            Keys::Showcase if PREVIOUS.matches(key) => Some(self.step(false)),
            Keys::Showcase if NEXT.matches(key) => Some(self.step(true)),
            Keys::Charts | Keys::Showcase => None,
        };
        match chosen {
            Some(index) if index != self.index => self.show(app, index),
            _ => Ok(()),
        }
    }

    fn turn(&self, forward: bool) -> Result<(), Error> {
        match &self.mover {
            Mover::Page(page) => page
                .post_message(&pages::scene(forward))
                .map_err(Error::Ladybird),
            Mover::Synthetic(_) => Ok(()),
        }
    }

    fn step(&self, forward: bool) -> usize {
        let count = self.exhibits.len();
        let mut index = self.index;
        loop {
            index = if forward {
                (index + 1) % count
            } else {
                (index + count - 1) % count
            };
            let passed_over = self.without_ladybird && self.exhibits[index].needs_ladybird();
            if index == self.index || !passed_over {
                return index;
            }
        }
    }

    fn show(&mut self, app: &mut App, index: usize) -> Result<(), Error> {
        let exhibit = self.exhibits[index];
        match (exhibit, &self.mover) {
            (Exhibit::Synthetic(workload), Mover::Synthetic(control)) => {
                control.set_workload(workload);
            }
            (Exhibit::Synthetic(workload), Mover::Page(_)) => {
                let (renderer, control) = SyntheticRenderer::new(workload);
                control.set_paused(self.paused);
                app.replace_renderer(self.surface, Box::new(renderer))
                    .map_err(Error::App)?;
                self.mover = Mover::Synthetic(control);
            }
            (Exhibit::Page(_), Mover::Page(_)) => {}
            (Exhibit::Page(_), Mover::Synthetic(_)) => {
                let renderer = match ladybird::start_interactive(self.global) {
                    Ok(renderer) => renderer,
                    Err(error) => {
                        self.without_ladybird = true;
                        session::warn(app, &needs_ladybird(exhibit, &error));
                        return Ok(());
                    }
                };
                let page = renderer.page();
                app.replace_renderer(self.surface, Box::new(renderer))
                    .map_err(Error::App)?;
                self.mover = Mover::Page(page);
            }
        }
        self.index = index;
        self.load(app)
    }

    fn load(&self, app: &App) -> Result<(), Error> {
        let Mover::Page(page) = &self.mover else {
            return Ok(());
        };
        let Exhibit::Page(demo) = self.exhibits[self.index] else {
            return Ok(());
        };
        let background = ladybird::surface_viewport(app, self.surface).background;
        page.load_html(&demo.html(background))
            .map_err(Error::Ladybird)
    }

    fn on_page(&mut self, app: &mut App, event: RendererEvent) -> Result<(), Error> {
        let Mover::Page(page) = &self.mover else {
            return Ok(());
        };
        let exhibit = self.exhibits[self.index];
        match event {
            RendererEvent::Ready => {
                let viewport = ladybird::surface_viewport(app, self.surface);
                pages::start(page, viewport, !self.paused)?;
            }
            RendererEvent::Message(message)
                if self.keys == Keys::Motion && pages::stopped(&message) =>
            {
                self.paused = true;
            }
            RendererEvent::Message(message) => {
                if let Some((chart, charts)) = pages::chart_shown(&message) {
                    tgk::log::write(
                        Level::Info,
                        module_path!(),
                        format_args!("walkthrough showing chart {} of {charts}", chart + 1),
                    );
                }
            }
            RendererEvent::Console(entry) if entry.level == ConsoleLevel::Error => {
                let what = format!("{} error: {}", exhibit.name(), entry.text);
                self.fail(app, Error::Chart(what))?;
            }
            RendererEvent::Error(error) => self.fail(app, Error::App(AppError::Renderer(error)))?,
            RendererEvent::Closed => {
                let Some((synthetic, _)) = first_synthetic(&self.exhibits) else {
                    return Err(Error::Ladybird(LadybirdError::Stopped));
                };
                session::warn(app, "Ladybird host stopped");
                self.show(app, synthetic)?;
            }
            _ => {}
        }
        Ok(())
    }

    // Warn in the status row when present; otherwise abort so errors aren't swallowed silently.
    fn fail(&self, app: &mut App, failure: Error) -> Result<(), Error> {
        if !self.keys.status_row() {
            return Err(failure);
        }
        session::warn(app, &failure.to_string());
        Ok(())
    }

    fn show_status(&self, app: &mut App) {
        let status = match self.keys {
            Keys::Charts => return,
            Keys::Motion => {
                motion_status(self.exhibits[self.index], self.paused, Keyboard::current())
            }
            Keys::Showcase => showcase_status(
                self.index,
                self.exhibits.len(),
                self.exhibits[self.index].title(),
                Keyboard::current(),
            ),
        };
        app.set_status(&status);
    }
}

fn motion_status(shown: Exhibit, paused: bool, keyboard: Keyboard) -> String {
    let mut text = String::new();
    for (key, exhibit, name) in MOTION {
        if exhibit == shown {
            let _ = write!(text, " [{key} {name}]");
        } else {
            let _ = write!(text, " {key} {name}");
        }
    }
    let pause = if paused { "resume" } else { "pause" };
    let _ = write!(text, " | space {pause}{}", session::runtime_keys(keyboard));
    text
}

fn showcase_status(index: usize, count: usize, title: &str, keyboard: Keyboard) -> String {
    format!(
        " {}/{count} {title} | ← → exhibits{}",
        index + 1,
        session::runtime_keys(keyboard)
    )
}

fn input(app: &mut App, renderer: LadybirdRenderer) -> Result<(), Error> {
    let page = renderer.page();
    let surface = app
        .add_surface(
            DisplayMode::Fullscreen { chrome_rows: 1 },
            SurfaceOptions::default().interactive(true),
            Some(Box::new(renderer)),
        )
        .map_err(Error::App)?;
    let background = ladybird::surface_viewport(app, surface).background;
    page.load_html(&DemoPage::Input.html(background))
        .map_err(Error::Ladybird)?;
    app.set_status(&format!(
        " Input tester{}",
        session::runtime_keys(Keyboard::current())
    ));
    loop {
        match app.next(None).map_err(Error::App)? {
            Step::Event(Event::Surface(_, event)) => ladybird::failed(event)?,
            Step::Exit(Exit::Quit) => return Ok(()),
            Step::Exit(exit) => return Err(Error::App(AppError::Interrupted(exit))),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_showcase_names_the_exhibit_and_fits_80_columns() {
        let title = Exhibit::Page(DemoPage::Map).title();
        assert_eq!(
            showcase_status(3, 6, title, Keyboard::Pc),
            " 4/6 Pannable map | ← → exhibits | F12 HUD | Ctrl+Q quit"
        );
        assert_eq!(
            showcase_status(3, 6, title, Keyboard::Mac),
            " 4/6 Pannable map | ← → exhibits | F12 HUD | ⌃Q quit"
        );
        let showcase = showcase();
        assert_eq!(showcase.len(), MOTION.len() + 1);
        assert_eq!(showcase.first(), Some(&MOTION[0].1));
        assert_eq!(showcase.last(), Some(&Exhibit::Page(DemoPage::Input)));
        for (index, exhibit) in showcase.iter().enumerate() {
            let status = showcase_status(index, showcase.len(), exhibit.title(), Keyboard::Pc);
            assert!(status.chars().count() <= 80, "{status}");
        }
    }

    #[test]
    fn the_motion_status_row_names_the_exhibit_and_the_keys() {
        let first = motion_status(Exhibit::Synthetic(Workload::Motion), false, Keyboard::Pc);
        assert_eq!(
            first,
            " [1 motion] 2 boxes 3 text 4 map 5 charts | space pause | F12 HUD | Ctrl+Q quit"
        );
        assert!(first.chars().count() <= 80);
        assert_eq!(
            motion_status(Exhibit::Page(DemoPage::Map), true, Keyboard::Pc),
            " 1 motion 2 boxes 3 text [4 map] 5 charts | space resume | F12 HUD | Ctrl+Q quit"
        );
        assert_eq!(
            motion_status(Exhibit::Page(DemoPage::Map), true, Keyboard::Mac),
            " 1 motion 2 boxes 3 text [4 map] 5 charts | space resume | F12 HUD | ⌃Q quit"
        );
    }

    #[test]
    fn the_charts_alone_take_their_keys_and_every_row() {
        assert!(!Keys::Charts.status_row());
        assert!(Keys::Motion.status_row());
        assert!(Keys::Showcase.status_row());
        let shortcuts = Keys::Charts.shortcuts();
        for chord in [PREVIOUS, NEXT, PAUSE] {
            assert!(shortcuts.application.contains(&chord), "{chord:?}");
        }
    }
}
