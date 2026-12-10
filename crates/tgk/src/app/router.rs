//! Pure input router mapping raw terminal mouse and key events to surfaces and the application.
//!
//! Tracks pointer hover/leave transitions, drag capture, multi-click counting, scroll burst
//! acceleration, and paired key presses/releases without touching terminal I/O directly.

use std::time::{Duration, Instant};

use tgk_core::{
    Buttons, CellSize, InputEvent, KeyEvent, KeyKind, Modifiers, MouseButton, PixelPoint,
    PixelRect, PointerEvent, PointerKind, WheelEvent,
};
use tgk_term::{MouseEvent, MouseKind, MousePosition, ScrollDirection};

use super::surface::SurfaceId;

const CLICK_INTERVAL: Duration = Duration::from_millis(500);
const CLICK_DISTANCE: f32 = 4.0;
const WHEEL_BURST: Duration = Duration::from_millis(40);
/// Scroll step multiplier in eighths (starts at 1×, ramps up to 2× during rapid wheel bursts).
const WHEEL_EIGHTHS: (u32, u32) = (8, 16);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) id: SurfaceId,
    pub(crate) rect: PixelRect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Routed {
    Surface(SurfaceId, InputEvent),
    Mouse(MouseEvent),
    Key(KeyEvent),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Capture {
    Surface(SurfaceId),
    Application,
}

#[derive(Debug, Clone, Copy)]
struct Press {
    button: MouseButton,
    at: (i64, i64),
    time: Instant,
    count: u32,
}

/// Multi-click detector that counts consecutive presses (single, double, triple click) occurring
/// close together in time and position.
#[derive(Debug, Clone, Copy, Default)]
pub struct Clicks {
    last: Option<Press>,
}

impl Clicks {
    /// Records a press of `button` at device-pixel coordinates `at` and timestamp `now` (with
    /// device pixel ratio `ratio`) and returns the updated click count (`1` for a new series).
    pub fn press(&mut self, button: MouseButton, at: (i64, i64), ratio: f32, now: Instant) -> u32 {
        #[expect(clippy::cast_possible_truncation, reason = "small pixel threshold")]
        let distance = (CLICK_DISTANCE * ratio).round() as i64;
        let count = match self.last {
            Some(last)
                if last.button == button
                    && now.saturating_duration_since(last.time) < CLICK_INTERVAL
                    && (last.at.0 - at.0).abs() <= distance
                    && (last.at.1 - at.1).abs() <= distance =>
            {
                last.count.saturating_add(1)
            }
            _ => 1,
        };
        self.last = Some(Press {
            button,
            at,
            time: now,
            count,
        });
        count
    }

    /// Returns the click count of the most recent press (or `0` if none has been recorded).
    #[must_use]
    pub fn count(&self) -> u32 {
        self.last.map_or(0, |press| press.count)
    }
}

#[derive(Debug)]
pub(crate) struct Router {
    buttons: Buttons,
    capture: Option<Capture>,
    hover: Option<SurfaceId>,
    last: Option<(SurfaceId, PixelPoint)>,
    clicks: Clicks,
    focus: Option<SurfaceId>,
    /// Synthetic release events queued for keys currently held down in the focused surface.
    down: Vec<KeyEvent>,
    wheel: Option<(ScrollDirection, Instant)>,
    wheel_eighths: u32,
}

impl Router {
    pub(crate) fn new() -> Self {
        Self {
            buttons: Buttons::NONE,
            capture: None,
            hover: None,
            last: None,
            clicks: Clicks::default(),
            focus: None,
            down: Vec::new(),
            wheel: None,
            wheel_eighths: WHEEL_EIGHTHS.0,
        }
    }

    /// The surface keys go to.
    pub(crate) fn focus(&self) -> Option<SurfaceId> {
        self.focus
    }

    /// The surface the pointer is over, or that has the drag under way.
    pub(crate) fn pointer_surface(&self) -> Option<SurfaceId> {
        self.owner(self.hover)
    }

    /// Whether a drag is under way: buttons are held, and their reports go where it started.
    pub(crate) fn dragging(&self) -> bool {
        self.capture.is_some()
    }

    /// The pointer went over the chrome, which takes it, and off every surface: the one it was
    /// over gets a leave.
    pub(crate) fn leave(&mut self, out: &mut Vec<Routed>) {
        self.hover_over(None, out);
    }

    /// The surface the pointer belongs to when it is over `over`: the one with the drag under
    /// way, if any; none while the application has the drag.
    fn owner(&self, over: Option<SurfaceId>) -> Option<SurfaceId> {
        match self.capture {
            Some(Capture::Surface(id)) => Some(id),
            Some(Capture::Application) => None,
            None => over,
        }
    }

    /// Gives the keyboard focus to `id`, or to nothing: the keys still down in the surface that
    /// had it are released there.
    pub(crate) fn set_focus(&mut self, id: Option<SurfaceId>, out: &mut Vec<Routed>) {
        if self.focus != id {
            self.release_keys(out);
            self.focus = id;
        }
    }

    /// The terminal lost the keyboard focus, or the program is about to stop: the keys and
    /// buttons still down are released, as the terminal will report no releases for them.
    pub(crate) fn release_all(&mut self, out: &mut Vec<Routed>) {
        self.release_keys(out);
        self.release_buttons(None, out);
    }

    /// Surface `id` has a new renderer, which saw none of the keys and buttons held there: they
    /// are forgotten, and their releases go to the application.
    pub(crate) fn forget_held(&mut self, id: SurfaceId) {
        if self.focus == Some(id) {
            self.down.clear();
        }
        if self.capture == Some(Capture::Surface(id)) {
            self.capture = None;
            self.buttons = Buttons::NONE;
        }
    }

    /// Surface `id` is gone: nothing more goes to it.
    pub(crate) fn remove(&mut self, id: SurfaceId) {
        if self.focus == Some(id) {
            self.focus = None;
            self.down.clear();
        }
        if self.capture == Some(Capture::Surface(id)) {
            self.capture = None;
            self.buttons = Buttons::NONE;
        }
        if self.hover == Some(id) {
            self.hover = None;
        }
        if self.last.is_some_and(|(last, _)| last == id) {
            self.last = None;
        }
    }

    fn release_keys(&mut self, out: &mut Vec<Routed>) {
        let Some(id) = self.focus else {
            self.down.clear();
            return;
        };
        for release in self.down.drain(..) {
            out.push(Routed::Surface(id, InputEvent::Key(release)));
        }
    }

    /// Routes a mouse report: to the surface the pointer is over, or that a drag started over,
    /// with its position in the surface's pixels; or to the application. `targets` are the
    /// surfaces that take input, the topmost last; `ratio` is device pixels per CSS pixel.
    pub(crate) fn mouse(
        &mut self,
        mouse: MouseEvent,
        cell: CellSize,
        targets: &[Target],
        ratio: f32,
        now: Instant,
        out: &mut Vec<Routed>,
    ) {
        let at = position(mouse.position, cell);
        let over = targets
            .iter()
            .rev()
            .find(|target| contains(target.rect, at))
            .map(|target| target.id);
        let report = Report {
            mouse,
            at,
            targets,
            over,
        };
        match mouse.kind {
            MouseKind::Press(button) => self.press(&report, button, ratio, now, out),
            MouseKind::Release(button) => self.release(&report, button, out),
            MouseKind::Move(held) => self.motion(&report, held, out),
            MouseKind::Scroll(direction) => self.scroll(&report, direction, cell, now, out),
            _ => out.push(Routed::Mouse(mouse)),
        }
    }

    fn press(
        &mut self,
        report: &Report<'_>,
        button: MouseButton,
        ratio: f32,
        now: Instant,
        out: &mut Vec<Routed>,
    ) {
        // A press while another button is held belongs to the drag under way.
        let capture = match self.capture {
            Some(capture) if !self.buttons.is_empty() => capture,
            _ => report.over.map_or(Capture::Application, Capture::Surface),
        };
        self.capture = Some(capture);
        self.buttons = self.buttons.with(button);
        let Capture::Surface(id) = capture else {
            out.push(Routed::Mouse(report.mouse));
            return;
        };
        self.clicks.press(button, report.at, ratio, now);
        if report.over == Some(id) {
            self.hover_over(Some(id), out);
        }
        self.send(report, id, PointerKind::Press(button), out);
    }

    fn release(&mut self, report: &Report<'_>, button: MouseButton, out: &mut Vec<Routed>) {
        let held = self.buttons.contains(button) || matches!(button, MouseButton::Other(_));
        self.buttons = self.buttons.without(button);
        let capture = self.capture;
        if self.buttons.is_empty() {
            self.capture = None;
        }
        match capture {
            // A release of a button the surface never saw pressed is not its business.
            Some(Capture::Surface(id)) if held => {
                self.send(report, id, PointerKind::Release(button), out);
                // Once the drag is over, the pointer may be over something else.
                if self.capture.is_none() {
                    self.hover_over(report.over, out);
                }
            }
            Some(Capture::Surface(_)) => {}
            Some(Capture::Application) | None => out.push(Routed::Mouse(report.mouse)),
        }
    }

    fn motion(&mut self, report: &Report<'_>, held: Option<MouseButton>, out: &mut Vec<Routed>) {
        if held.is_none() && !self.buttons.is_empty() {
            // The terminal says no button is held: a release was lost, as when it happened
            // outside the window. The content gets one, so that it does not stay in a drag.
            self.release_buttons(Some(report), out);
        }
        match self.capture {
            Some(Capture::Surface(id)) => self.send(report, id, PointerKind::Move, out),
            Some(Capture::Application) => out.push(Routed::Mouse(report.mouse)),
            None => {
                self.hover_over(report.over, out);
                match report.over {
                    Some(id) => self.send(report, id, PointerKind::Move, out),
                    None => out.push(Routed::Mouse(report.mouse)),
                }
            }
        }
    }

    /// Releases every button held in the surface that has the drag: where `report` puts the
    /// pointer, or where that surface last saw it.
    fn release_buttons(&mut self, report: Option<&Report<'_>>, out: &mut Vec<Routed>) {
        if let Some(Capture::Surface(id)) = self.capture {
            for button in self.buttons.iter() {
                self.buttons = self.buttons.without(button);
                let kind = PointerKind::Release(button);
                match report {
                    Some(report) => self.send(report, id, kind, out),
                    None => self.send_last(id, kind, out),
                }
            }
        }
        self.buttons = Buttons::NONE;
        self.capture = None;
    }

    /// The pointer is over surface `id` now, or over none: the one it was over before gets a
    /// leave.
    fn hover_over(&mut self, id: Option<SurfaceId>, out: &mut Vec<Routed>) {
        if self.hover == id {
            return;
        }
        if let Some(previous) = self.hover {
            self.send_last(previous, PointerKind::Leave, out);
        }
        self.hover = id;
    }

    /// Sends surface `id` a pointer event of `kind` where `report` puts the pointer, clamped to
    /// the surface: a drag that leaves it goes on at its edge.
    fn send(
        &mut self,
        report: &Report<'_>,
        id: SurfaceId,
        kind: PointerKind,
        out: &mut Vec<Routed>,
    ) {
        let Some(target) = report.targets.iter().find(|target| target.id == id) else {
            return;
        };
        let position = local(target.rect, report.at);
        self.last = Some((id, position));
        out.push(Routed::Surface(
            id,
            self.pointer(kind, position, report.mouse.modifiers),
        ));
    }

    /// Sends surface `id` a pointer event of `kind` where it last saw the pointer, with no
    /// report to say which modifiers are held.
    fn send_last(&mut self, id: SurfaceId, kind: PointerKind, out: &mut Vec<Routed>) {
        let position = match self.last {
            Some((last, position)) if last == id => position,
            _ => PixelPoint::ORIGIN,
        };
        out.push(Routed::Surface(
            id,
            self.pointer(kind, position, Modifiers::NONE),
        ));
    }

    fn pointer(&self, kind: PointerKind, position: PixelPoint, modifiers: Modifiers) -> InputEvent {
        let clicks = match kind {
            PointerKind::Press(_) | PointerKind::Release(_) => self.clicks.count(),
            _ => 0,
        };
        InputEvent::Pointer(PointerEvent {
            kind,
            position,
            buttons: self.buttons,
            modifiers,
            clicks,
        })
    }

    fn scroll(
        &mut self,
        report: &Report<'_>,
        direction: ScrollDirection,
        cell: CellSize,
        now: Instant,
        out: &mut Vec<Routed>,
    ) {
        let id = self.owner(report.over);
        let Some(target) = id.and_then(|id| report.targets.iter().find(|target| target.id == id))
        else {
            out.push(Routed::Mouse(report.mouse));
            return;
        };
        let eighths = self.wheel_eighths(direction, now);
        // A cell per report, as Ghostty sends a report for each cell a trackpad scrolls, so
        // that the content follows the fingers; farther within a burst.
        let step = |cell_pixels: u32| {
            i32::try_from(u64::from(cell_pixels) * u64::from(eighths) / 8).unwrap_or(i32::MAX)
        };
        let (delta_x, delta_y) = match direction {
            ScrollDirection::Up => (0, -step(cell.height_px)),
            ScrollDirection::Down => (0, step(cell.height_px)),
            ScrollDirection::Left => (-step(cell.width_px), 0),
            ScrollDirection::Right => (step(cell.width_px), 0),
        };
        let position = local(target.rect, report.at);
        self.last = Some((target.id, position));
        out.push(Routed::Surface(
            target.id,
            InputEvent::Wheel(WheelEvent {
                position,
                delta_x,
                delta_y,
                modifiers: report.mouse.modifiers,
            }),
        ));
    }

    /// How far a scroll report in `direction` at `now` goes, in eighths of a step.
    fn wheel_eighths(&mut self, direction: ScrollDirection, now: Instant) -> u32 {
        let burst = self.wheel.is_some_and(|(last, time)| {
            last == direction && now.saturating_duration_since(time) < WHEEL_BURST
        });
        self.wheel_eighths = if burst {
            (self.wheel_eighths + 1).min(WHEEL_EIGHTHS.1)
        } else {
            WHEEL_EIGHTHS.0
        };
        self.wheel = Some((direction, now));
        self.wheel_eighths
    }

    /// Routes a key: to the focused surface, or to the application when no surface has the
    /// focus or the application `claimed` it. A surface gets a repeat or a release only of a
    /// key it got the press of, and the release right after the press when `releases` is
    /// false: when the terminal reports no releases.
    pub(crate) fn key(
        &mut self,
        key: KeyEvent,
        claimed: bool,
        releases: bool,
        out: &mut Vec<Routed>,
    ) {
        let Some(id) = self.focus else {
            out.push(Routed::Key(key));
            return;
        };
        let down = self.down.iter().position(|down| down.key == key.key);
        match key.kind {
            KeyKind::Press if claimed => out.push(Routed::Key(key)),
            KeyKind::Press if !releases => {
                let release = key.release();
                out.push(Routed::Surface(id, InputEvent::Key(key)));
                out.push(Routed::Surface(id, InputEvent::Key(release)));
            }
            KeyKind::Press => {
                if down.is_none() {
                    self.down.push(key.release());
                }
                out.push(Routed::Surface(id, InputEvent::Key(key)));
            }
            KeyKind::Repeat | KeyKind::Release => match down {
                Some(index) => {
                    if key.kind == KeyKind::Release {
                        self.down.swap_remove(index);
                    }
                    out.push(Routed::Surface(id, InputEvent::Key(key)));
                }
                // Its press went to the application, or came before the surface had the focus.
                None => out.push(Routed::Key(key)),
            },
        }
    }
}

/// A mouse report, where it puts the pointer, and what is there.
struct Report<'a> {
    mouse: MouseEvent,
    /// The pointer, in device pixels from the top-left of the grid.
    at: (i64, i64),
    targets: &'a [Target],
    /// The topmost surface under the pointer.
    over: Option<SurfaceId>,
}

/// Where a report puts the pointer, in device pixels from the top-left of the grid: its pixel
/// with SGR-Pixels, else the center of its cell.
pub(crate) fn position(position: MousePosition, cell: CellSize) -> (i64, i64) {
    match position {
        MousePosition::Pixel { x, y } => (i64::from(x), i64::from(y)),
        MousePosition::Cell { col, row } => {
            let center =
                |index: u16, size: u32| i64::from(index) * i64::from(size) + i64::from(size / 2);
            (center(col, cell.width_px), center(row, cell.height_px))
        }
    }
}

fn contains(rect: PixelRect, (x, y): (i64, i64)) -> bool {
    u32::try_from(x)
        .ok()
        .zip(u32::try_from(y).ok())
        .is_some_and(|(x, y)| rect.contains(PixelPoint::new(x, y)))
}

/// `at` in the pixels of `rect`, clamped to it.
fn local(rect: PixelRect, (x, y): (i64, i64)) -> PixelPoint {
    let clamp = |value: i64, start: u32, len: u32| {
        let offset = (value - i64::from(start)).clamp(0, i64::from(len.max(1)) - 1);
        u32::try_from(offset).unwrap_or(0)
    };
    PixelPoint::new(clamp(x, rect.x, rect.width), clamp(y, rect.y, rect.height))
}

#[cfg(test)]
mod tests {
    use tgk_core::{Key, Modifiers};

    use super::*;

    const CELL: CellSize = CellSize::new(10, 20);

    /// Two surfaces side by side: 1 at x 0–99, 2 at x 100–199, both y 0–99.
    fn targets() -> [Target; 2] {
        [
            Target {
                id: SurfaceId(1),
                rect: PixelRect::new(0, 0, 100, 100),
            },
            Target {
                id: SurfaceId(2),
                rect: PixelRect::new(100, 0, 100, 100),
            },
        ]
    }

    fn mouse(kind: MouseKind, x: i32, y: i32) -> MouseEvent {
        MouseEvent {
            kind,
            modifiers: Modifiers::NONE,
            position: MousePosition::Pixel { x, y },
        }
    }

    /// Routes `reports` at `now`, a millisecond apart, and returns where they went.
    fn route(router: &mut Router, reports: &[MouseEvent], now: Instant) -> Vec<Routed> {
        let mut out = Vec::new();
        for (index, &report) in reports.iter().enumerate() {
            let at = now + Duration::from_millis(index as u64);
            router.mouse(report, CELL, &targets(), 2.0, at, &mut out);
        }
        out
    }

    fn pointer_at(
        id: u32,
        kind: PointerKind,
        x: u32,
        y: u32,
        buttons: Buttons,
        clicks: u32,
    ) -> Routed {
        Routed::Surface(
            SurfaceId(id),
            InputEvent::Pointer(PointerEvent {
                kind,
                position: PixelPoint::new(x, y),
                buttons,
                modifiers: Modifiers::NONE,
                clicks,
            }),
        )
    }

    const LEFT: MouseButton = MouseButton::Left;

    #[test]
    fn the_pointer_goes_to_the_surface_under_it_in_its_pixels() {
        let mut router = Router::new();
        let out = route(
            &mut router,
            &[
                mouse(MouseKind::Move(None), 150, 30),
                mouse(MouseKind::Move(None), 40, 50),
                mouse(MouseKind::Move(None), 40, 150),
            ],
            Instant::now(),
        );
        assert_eq!(
            out,
            [
                pointer_at(2, PointerKind::Move, 50, 30, Buttons::NONE, 0),
                // Moving from one surface to the other leaves the first.
                pointer_at(2, PointerKind::Leave, 50, 30, Buttons::NONE, 0),
                pointer_at(1, PointerKind::Move, 40, 50, Buttons::NONE, 0),
                // Over no surface: the application's, and the surface is left.
                pointer_at(1, PointerKind::Leave, 40, 50, Buttons::NONE, 0),
                Routed::Mouse(mouse(MouseKind::Move(None), 40, 150)),
            ]
        );
    }

    #[test]
    fn a_drag_stays_with_the_surface_it_started_in_clamped_to_it() {
        let mut router = Router::new();
        let out = route(
            &mut router,
            &[
                mouse(MouseKind::Press(LEFT), 90, 10),
                mouse(MouseKind::Move(Some(LEFT)), 150, -5),
                mouse(MouseKind::Release(LEFT), 160, 10),
            ],
            Instant::now(),
        );
        let held = Buttons::of(LEFT);
        assert_eq!(
            out,
            [
                pointer_at(1, PointerKind::Press(LEFT), 90, 10, held, 1),
                pointer_at(1, PointerKind::Move, 99, 0, held, 0),
                pointer_at(1, PointerKind::Release(LEFT), 99, 10, Buttons::NONE, 1),
                // Released over the other surface: the drag's surface is left.
                pointer_at(1, PointerKind::Leave, 99, 10, Buttons::NONE, 0),
            ]
        );
    }

    #[test]
    fn presses_near_in_time_and_place_count_clicks() {
        let mut router = Router::new();
        let now = Instant::now();
        let mut out = Vec::new();
        let mut press = |router: &mut Router, x, after_ms| {
            out.clear();
            let at = now + Duration::from_millis(after_ms);
            router.mouse(
                mouse(MouseKind::Press(LEFT), x, 10),
                CELL,
                &targets(),
                2.0,
                at,
                &mut out,
            );
            router.mouse(
                mouse(MouseKind::Release(LEFT), x, 10),
                CELL,
                &targets(),
                2.0,
                at,
                &mut out,
            );
            out.iter()
                .map(|routed| match routed {
                    Routed::Surface(_, InputEvent::Pointer(event)) => event.clicks,
                    other => panic!("{other:?}"),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(press(&mut router, 10, 0), [1, 1]);
        // Within 4 CSS pixels, at a ratio of 2: 8 device pixels.
        assert_eq!(press(&mut router, 18, 100), [2, 2]);
        assert_eq!(press(&mut router, 18, 200), [3, 3]);
        // Too far.
        assert_eq!(press(&mut router, 27, 300), [1, 1]);
        // Too late.
        assert_eq!(press(&mut router, 27, 900), [1, 1]);
    }

    #[test]
    fn cell_reports_point_at_the_center_of_their_cell() {
        let mut router = Router::new();
        let mut out = Vec::new();
        let report = MouseEvent {
            kind: MouseKind::Move(None),
            modifiers: Modifiers::SHIFT,
            position: MousePosition::Cell { col: 3, row: 1 },
        };
        router.mouse(report, CELL, &targets(), 1.0, Instant::now(), &mut out);
        assert_eq!(
            out,
            [Routed::Surface(
                SurfaceId(1),
                InputEvent::Pointer(PointerEvent {
                    kind: PointerKind::Move,
                    position: PixelPoint::new(35, 30),
                    buttons: Buttons::NONE,
                    modifiers: Modifiers::SHIFT,
                    clicks: 0,
                })
            )]
        );
    }

    #[test]
    fn presses_outside_surfaces_and_their_drags_are_the_applications() {
        let mut router = Router::new();
        let reports = [
            mouse(MouseKind::Press(LEFT), 50, 150),
            mouse(MouseKind::Move(Some(LEFT)), 50, 50),
            mouse(MouseKind::Release(LEFT), 50, 50),
        ];
        let out = route(&mut router, &reports, Instant::now());
        assert_eq!(out, reports.map(Routed::Mouse));
    }

    #[test]
    fn a_lost_release_is_made_up_for() {
        let mut router = Router::new();
        let out = route(
            &mut router,
            &[
                mouse(MouseKind::Press(LEFT), 10, 10),
                // No button held, says the terminal.
                mouse(MouseKind::Move(None), 20, 10),
            ],
            Instant::now(),
        );
        assert_eq!(
            out,
            [
                pointer_at(1, PointerKind::Press(LEFT), 10, 10, Buttons::of(LEFT), 1),
                pointer_at(1, PointerKind::Release(LEFT), 20, 10, Buttons::NONE, 1),
                pointer_at(1, PointerKind::Move, 20, 10, Buttons::NONE, 0),
            ]
        );
        // And when the terminal loses the focus mid-drag, the drag ends.
        let mut out = route(
            &mut router,
            &[mouse(MouseKind::Press(LEFT), 30, 10)],
            Instant::now(),
        );
        router.release_all(&mut out);
        assert_eq!(
            out.last(),
            Some(&pointer_at(
                1,
                PointerKind::Release(LEFT),
                30,
                10,
                Buttons::NONE,
                1
            ))
        );
    }

    #[test]
    fn wheel_reports_scroll_a_cell_and_bursts_farther() {
        let mut router = Router::new();
        let now = Instant::now();
        let mut deltas = Vec::new();
        for (direction, after_ms) in [
            (ScrollDirection::Down, 0),
            (ScrollDirection::Down, 10),
            (ScrollDirection::Down, 20),
            (ScrollDirection::Down, 200),
            (ScrollDirection::Up, 210),
            (ScrollDirection::Right, 500),
        ] {
            let mut out = Vec::new();
            let at = now + Duration::from_millis(after_ms);
            router.mouse(
                mouse(MouseKind::Scroll(direction), 150, 10),
                CELL,
                &targets(),
                2.0,
                at,
                &mut out,
            );
            let [Routed::Surface(SurfaceId(2), InputEvent::Wheel(wheel))] = &out[..] else {
                panic!("{out:?}");
            };
            assert_eq!(wheel.position, PixelPoint::new(50, 10));
            deltas.push((wheel.delta_x, wheel.delta_y));
        }
        // Cells are 10 × 20: a row down, then farther by an eighth per report of a burst.
        assert_eq!(
            deltas,
            [(0, 20), (0, 22), (0, 25), (0, 20), (0, -20), (10, 0)]
        );
        // Over no surface, the application's.
        let mut out = Vec::new();
        let report = mouse(MouseKind::Scroll(ScrollDirection::Up), 50, 300);
        router.mouse(report, CELL, &targets(), 2.0, now, &mut out);
        assert_eq!(out, [Routed::Mouse(report)]);
        // Bursts accelerate up to twice a step.
        let mut out = Vec::new();
        for _ in 0..20 {
            let report = mouse(MouseKind::Scroll(ScrollDirection::Down), 50, 10);
            router.mouse(report, CELL, &targets(), 2.0, now, &mut out);
        }
        assert!(
            matches!(out.last(), Some(Routed::Surface(_, InputEvent::Wheel(wheel))) if wheel.delta_y == 40)
        );
    }

    fn key(key: char, kind: KeyKind) -> KeyEvent {
        KeyEvent::press(Key::Char(key), Modifiers::NONE).with_kind(kind)
    }

    fn surface_key(id: u32, event: KeyEvent) -> Routed {
        Routed::Surface(SurfaceId(id), InputEvent::Key(event))
    }

    #[test]
    fn keys_go_to_the_focused_surface_and_releases_follow_their_presses() {
        let mut router = Router::new();
        let mut out = Vec::new();
        // Without a focused surface, the application's.
        router.key(key('a', KeyKind::Press), false, true, &mut out);
        assert_eq!(out, [Routed::Key(key('a', KeyKind::Press))]);
        out.clear();
        router.set_focus(Some(SurfaceId(1)), &mut out);
        // The release of a key pressed before the surface had the focus is not its own.
        router.key(key('a', KeyKind::Release), false, true, &mut out);
        router.key(
            key('b', KeyKind::Press).with_text("b"),
            false,
            true,
            &mut out,
        );
        router.key(key('b', KeyKind::Repeat), false, true, &mut out);
        router.key(key('b', KeyKind::Release), false, true, &mut out);
        // Claimed by the application: neither the press nor its release reach the surface.
        router.key(key('r', KeyKind::Press), true, true, &mut out);
        router.key(key('r', KeyKind::Release), false, true, &mut out);
        assert_eq!(
            out,
            [
                Routed::Key(key('a', KeyKind::Release)),
                surface_key(1, key('b', KeyKind::Press).with_text("b")),
                surface_key(1, key('b', KeyKind::Repeat)),
                surface_key(1, key('b', KeyKind::Release)),
                Routed::Key(key('r', KeyKind::Press)),
                Routed::Key(key('r', KeyKind::Release)),
            ]
        );
    }

    #[test]
    fn keys_still_down_are_released_when_the_focus_moves_or_is_lost() {
        let mut router = Router::new();
        let mut out = Vec::new();
        router.set_focus(Some(SurfaceId(1)), &mut out);
        router.key(
            key('x', KeyKind::Press).with_text("x"),
            false,
            true,
            &mut out,
        );
        out.clear();
        router.set_focus(Some(SurfaceId(2)), &mut out);
        assert_eq!(out, [surface_key(1, key('x', KeyKind::Release))]);
        out.clear();
        router.key(key('y', KeyKind::Press), false, true, &mut out);
        router.release_all(&mut out);
        assert_eq!(
            out,
            [
                surface_key(2, key('y', KeyKind::Press)),
                surface_key(2, key('y', KeyKind::Release)),
            ]
        );
        // Removed with keys down: nothing goes to a surface that is gone.
        out.clear();
        router.key(key('z', KeyKind::Press), false, true, &mut out);
        router.remove(SurfaceId(2));
        assert_eq!(router.focus(), None);
        router.release_all(&mut out);
        assert_eq!(out, [surface_key(2, key('z', KeyKind::Press))]);
    }

    #[test]
    fn a_new_renderer_gets_no_releases_of_what_it_never_saw_pressed() {
        let mut router = Router::new();
        let mut out = Vec::new();
        router.set_focus(Some(SurfaceId(1)), &mut out);
        router.key(key('x', KeyKind::Press), false, true, &mut out);
        route(
            &mut router,
            &[mouse(MouseKind::Press(MouseButton::Left), 10, 10)],
            Instant::now(),
        );
        router.forget_held(SurfaceId(1));
        out.clear();
        // The releases go to the application, and the surface keeps the focus.
        router.key(key('x', KeyKind::Release), false, true, &mut out);
        out.extend(route(
            &mut router,
            &[mouse(MouseKind::Release(MouseButton::Left), 10, 10)],
            Instant::now(),
        ));
        assert_eq!(
            out,
            [
                Routed::Key(key('x', KeyKind::Release)),
                Routed::Mouse(mouse(MouseKind::Release(MouseButton::Left), 10, 10)),
            ]
        );
        assert_eq!(router.focus(), Some(SurfaceId(1)));
    }

    #[test]
    fn terminals_without_releases_get_one_after_each_press() {
        let mut router = Router::new();
        let mut out = Vec::new();
        router.set_focus(Some(SurfaceId(1)), &mut out);
        router.key(
            key('q', KeyKind::Press).with_text("q"),
            false,
            false,
            &mut out,
        );
        assert_eq!(
            out,
            [
                surface_key(1, key('q', KeyKind::Press).with_text("q")),
                surface_key(1, key('q', KeyKind::Release)),
            ]
        );
    }
}
