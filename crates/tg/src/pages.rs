//! Embedded offline demo pages shared by `tg demo`, `tg dev`, and `tg bench --renderer ladybird`.
//!
//! Animated pages respond to `{"auto": true|false}` over the page bridge. The map also sends
//! `{"auto": false}` when grabbed by the user, and the chart walkthrough accepts
//! `{"scene": "next"|"previous"}`.

use tgk::json::Json;
use tgk::ladybird::{BRIDGE, Page};
use tgk::{Rgba8, SyntheticControl, Viewport, Workload};

use crate::Error;
use crate::chart::{ECHARTS, LIQUID_FILL, WORD_CLOUD, echarts_theme};
use crate::ladybird;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DemoPage {
    Walkthrough,
    Map,
    Dashboard,
    Article,
    Input,
}

impl DemoPage {
    pub(crate) fn moving_as(workload: Workload) -> Option<Self> {
        match workload {
            Workload::Motion => Some(Self::Map),
            Workload::Partial => Some(Self::Dashboard),
            Workload::Text => Some(Self::Article),
            _ => None,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Walkthrough => "walkthrough",
            Self::Map => "map",
            Self::Dashboard => "dashboard",
            Self::Article => "article",
            Self::Input => "input tester",
        }
    }

    pub(crate) fn html(self, background: Rgba8) -> String {
        let (page, scripts) = self.files();
        let background = self.on_terminal_background().then_some(background);
        ladybird::document(page, scripts, background)
    }

    // Chart pages blend into the terminal background; the map, article, and input tester style
    // their own surfaces.
    fn on_terminal_background(self) -> bool {
        matches!(self, Self::Walkthrough | Self::Dashboard)
    }

    fn files(self) -> (&'static str, &'static [(&'static str, &'static str)]) {
        match self {
            Self::Walkthrough => (
                include_str!("../../../assets/demos/walkthrough.html"),
                &[
                    ("bridge.js", BRIDGE),
                    ("echarts.min.js", ECHARTS),
                    WORD_CLOUD,
                    LIQUID_FILL,
                    (
                        "walkthrough.js",
                        include_str!("../../../assets/demos/walkthrough.js"),
                    ),
                ],
            ),
            Self::Map => (
                include_str!("../../../assets/demos/map.html"),
                &[
                    ("bridge.js", BRIDGE),
                    ("map.js", include_str!("../../../assets/demos/map.js")),
                ],
            ),
            Self::Dashboard => (
                include_str!("../../../assets/demos/dashboard.html"),
                &[
                    ("bridge.js", BRIDGE),
                    ("echarts.min.js", ECHARTS),
                    (
                        "dashboard.js",
                        include_str!("../../../assets/demos/dashboard.js"),
                    ),
                ],
            ),
            Self::Article => (
                include_str!("../../../assets/demos/article.html"),
                &[("bridge.js", BRIDGE)],
            ),
            Self::Input => (
                include_str!("../../../assets/demos/input.html"),
                &[("bridge.js", BRIDGE)],
            ),
        }
    }
}

pub(crate) enum Mover {
    Synthetic(SyntheticControl),
    Page(Page),
}

impl Mover {
    pub(crate) fn set_moving(&self, moving: bool) -> Result<(), Error> {
        match self {
            Self::Synthetic(control) => {
                control.set_paused(!moving);
                Ok(())
            }
            Self::Page(page) => page.post_message(&motion(moving)).map_err(Error::Ladybird),
        }
    }
}

pub(crate) fn start(page: &Page, viewport: Viewport, moving: bool) -> Result<(), Error> {
    page.post_message(&colors(viewport))
        .and_then(|()| page.post_message(&motion(moving)))
        .map_err(Error::Ladybird)
}

pub(crate) fn motion(moving: bool) -> Json {
    Json::object([("auto", Json::Bool(moving))])
}

pub(crate) fn stopped(message: &Json) -> bool {
    message.get("auto") == Some(&Json::Bool(false))
}

pub(crate) fn scene(forward: bool) -> Json {
    let which = if forward { "next" } else { "previous" };
    Json::object([("scene", Json::from(which))])
}

pub(crate) fn chart_shown(message: &Json) -> Option<(u64, u64)> {
    let number = |key| message.get(key).and_then(Json::as_u64);
    Some((number("scene")?, number("scenes")?))
}

pub(crate) fn colors(viewport: Viewport) -> Json {
    Json::object([
        ("theme", echarts_theme(viewport.color_scheme)),
        ("background", Json::from(viewport.background.to_string())),
    ])
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::Duration;

    use tgk::{ColorScheme, ConsoleLevel, PixelSize, Renderer, RendererEvent, Rgba8};

    use super::*;

    const PAGES: [DemoPage; 5] = [
        DemoPage::Walkthrough,
        DemoPage::Map,
        DemoPage::Dashboard,
        DemoPage::Article,
        DemoPage::Input,
    ];

    #[test]
    fn every_page_holds_its_scripts_and_the_charts_are_on_the_terminals_background() {
        let background = Rgba8::new(0x28, 0x2c, 0x34, 0xff);
        for page in PAGES {
            let html = page.html(background);
            ladybird::assert_holds_scripts(&html, page.files().1);
            if matches!(page, DemoPage::Walkthrough | DemoPage::Dashboard) {
                ladybird::assert_painted_on(&html, background);
                assert!(html.contains("version:\"6.1.0\""), "{page:?}");
            } else {
                assert!(!html.contains(":root { background:"), "{page:?}");
            }
        }
    }

    #[test]
    fn messages_start_and_stop_pages_and_give_them_colors() {
        assert_eq!(motion(true).to_string(), "{\"auto\":true}");
        assert!(stopped(&motion(false)));
        assert!(!stopped(&motion(true)));
        assert!(!stopped(&Json::Null));
        let viewport = Viewport::new(PixelSize::new(800, 600))
            .with_colors(ColorScheme::Dark, Rgba8::new(0x28, 0x2c, 0x34, 0xff));
        assert_eq!(
            colors(viewport).to_string(),
            "{\"theme\":\"dark\",\"background\":\"#282c34\"}"
        );
        let light = viewport.with_colors(ColorScheme::Light, Rgba8::WHITE);
        assert_eq!(
            colors(light).to_string(),
            "{\"theme\":null,\"background\":\"#ffffff\"}"
        );
        assert_eq!(scene(true).to_string(), "{\"scene\":\"next\"}");
        assert_eq!(scene(false).to_string(), "{\"scene\":\"previous\"}");
        let shown = Json::parse("{\"scene\":2,\"scenes\":13}").unwrap();
        assert_eq!(chart_shown(&shown), Some((2, 13)));
        assert_eq!(chart_shown(&scene(true)), None);
        assert_eq!(chart_shown(&motion(true)), None);
    }

    #[test]
    fn the_walk_goes_where_it_is_asked_and_round_its_charts() {
        let Some(host) = ladybird::development_host() else {
            return;
        };
        let background = Rgba8::new(0x28, 0x2c, 0x34, 0xff);
        let viewport =
            Viewport::new(PixelSize::new(640, 400)).with_colors(ColorScheme::Dark, background);
        let (mut renderer, events) =
            ladybird::start_page(&host, &DemoPage::Walkthrough.html(background), viewport);
        let page = renderer.page();
        let mut frames = 0;
        let mut next = |wait: Duration| loop {
            match events.recv_timeout(wait) {
                Ok(RendererEvent::Frame(_)) => frames += 1,
                Ok(RendererEvent::Console(entry)) => {
                    assert_ne!(entry.level, ConsoleLevel::Error, "{}", entry.text);
                }
                Ok(event) => break Some(event),
                Err(RecvTimeoutError::Timeout) => break None,
                Err(error) => panic!("{error}"),
            }
        };
        let patience = Duration::from_secs(30);
        loop {
            match next(patience) {
                Some(RendererEvent::Ready) => break,
                Some(_) => {}
                None => panic!("walkthrough page did not load"),
            }
        }
        let post = |message: Json| page.post_message(&message).expect("message should post");
        // Run at 32x speed so the full cycle completes quickly in tests.
        post(Json::object([("pace", Json::Int(32))]));
        post(colors(viewport));
        post(motion(false));
        let mut shown = |wait| loop {
            match next(wait) {
                Some(RendererEvent::Message(message)) => {
                    if let Some(shown) = chart_shown(&message) {
                        break Some(shown);
                    }
                }
                Some(_) => {}
                None => break None,
            }
        };
        let (first, scenes) = shown(patience).expect("walkthrough should emit initial scene");
        assert_eq!(first, 0);
        assert!(scenes > 10, "{scenes} scenes");
        post(scene(false));
        assert_eq!(shown(patience), Some((scenes - 1, scenes)));
        post(scene(true));
        assert_eq!(shown(patience), Some((0, scenes)));
        assert_eq!(
            shown(Duration::from_secs(1)),
            None,
            "walkthrough advanced while paused"
        );
        post(motion(true));
        for scene in (1..scenes).chain([0]) {
            assert_eq!(shown(patience), Some((scene, scenes)));
        }
        assert!(frames > 0, "expected at least one frame");
        renderer.stop().expect("host should stop");
    }

    #[test]
    fn workloads_have_pages_that_move_as_they_do() {
        let pages = Workload::ALL.map(DemoPage::moving_as);
        assert_eq!(
            pages,
            [
                Some(DemoPage::Map),
                Some(DemoPage::Dashboard),
                Some(DemoPage::Article)
            ]
        );
    }
}
