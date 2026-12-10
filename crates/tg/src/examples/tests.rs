//! Unit and Ladybird-backed tests for the vendored ECharts examples and harness page.

use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;

use tgk::ladybird::{CaptureError, LadybirdOptions, LadybirdRenderer};
use tgk::{ColorScheme, FrameHandle, PixelSize, Renderer, RendererEvent, Rgba8, Viewport};

use super::*;
use crate::Error;
use crate::chart::Drawing;
use crate::cli::value::ChartRenderer;
use crate::ladybird::{self, Content, capture_offline};

#[test]
fn every_example_has_its_script_and_its_data() {
    for example in all() {
        assert!(
            example
                .code
                .starts_with("/*\n * Licensed to the Apache Software Foundation"),
            "{}",
            example.name
        );
        assert!(!example.title.is_empty(), "{}", example.name);
        assert_eq!(find(example.name), Some(example));
        for (path, json) in example.data {
            assert!(
                example.code.contains(&format!("ROOT_PATH + '{path}'"))
                    || example.code.contains(&format!("ROOT_PATH + \"{path}\"")),
                "{} loads {path}",
                example.name
            );
            assert!(
                Json::parse(json).is_ok(),
                "{path} of {} is JSON",
                example.name
            );
        }
    }
    assert_eq!(find("no-such-example"), None);
}

#[test]
fn the_page_holds_its_scripts_and_is_painted_on_the_examples_background() {
    let background = Rgba8::new(0x28, 0x2c, 0x34, 0xff);
    ladybird::assert_painted_on(&page(Some(background)), background);
    let page = page(None);
    ladybird::assert_holds_scripts(&page, &CHART_SCRIPTS);
    ladybird::assert_holds_scripts(&page, &[EXAMPLE]);
    assert!(page.contains("version:\"6.1.0\""));
    assert!(page.contains("window.tgk = {"));
}

#[test]
fn specs_carry_the_example_and_how_it_is_drawn() {
    let example = find("line-aqi").unwrap();
    let spec = example.spec(Drawing {
        scheme: ColorScheme::Dark,
        renderer: ChartRenderer::Svg,
        background: Some(Rgba8::new(0x28, 0x2c, 0x34, 0xff)),
        still: true,
    });
    assert_eq!(spec.get("code").and_then(Json::as_str), Some(example.code));
    let data = spec
        .get("data")
        .and_then(|data| data.get("/data/asset/data/aqi-beijing.json"))
        .and_then(Json::as_str)
        .unwrap();
    assert!(data.starts_with("[[\"2000-06-05\",116]"), "{data:.40}");
    assert_eq!(spec.get("theme"), Some(&Json::from("dark")));
    assert_eq!(spec.get("renderer"), Some(&Json::from("svg")));
    assert_eq!(spec.get("background"), Some(&Json::from("#282c34")));
    assert_eq!(spec.get("still"), Some(&Json::Bool(true)));
    let light = example.spec(Drawing {
        scheme: ColorScheme::Light,
        background: None,
        ..STILL
    });
    assert_eq!(light.get("theme"), Some(&Json::Null));
    assert_eq!(light.get("background"), Some(&Json::Null));
}

pub(super) fn start(
    host: &Path,
    viewport: Viewport,
) -> (LadybirdRenderer, Receiver<RendererEvent>) {
    ladybird::start_page(host, &page(STILL.background), viewport)
}

pub(super) const STILL: Drawing = Drawing {
    scheme: ColorScheme::Light,
    renderer: ChartRenderer::Canvas,
    background: Some(Rgba8::WHITE),
    still: true,
};

fn picture(host: PathBuf, example: &Example) -> Result<FrameHandle, Error> {
    let renderer =
        LadybirdRenderer::new(&LadybirdOptions::new().host(Some(host))).expect("host should start");
    let viewport = Viewport::new(PixelSize::new(400, 300));
    let options = ladybird::rendered_capture(&example.spec(STILL));
    capture_offline(
        renderer,
        Content::Html(&page(STILL.background)),
        viewport,
        options,
    )
}

fn red(picture: &FrameHandle) -> f64 {
    let view = picture.view();
    let size = view.size();
    let red = (0..size.height)
        .flat_map(|y| view.row(y).as_chunks::<4>().0)
        .filter(|&&[blue, green, red, _]| [blue, green, red] == [0, 0, 0xff])
        .count();
    #[expect(clippy::cast_precision_loss, reason = "a few hundred thousand pixels")]
    let share = red as f64 / size.area() as f64;
    share
}

#[test]
fn still_examples_are_drawn_once_their_requests_and_timeouts_have_run() {
    let Some(host) = ladybird::development_host() else {
        return;
    };
    let example = Example {
        name: "late",
        title: "Late",
        code: "var cleared = setTimeout(function () { throw new Error('a cleared timeout ran'); }, 1);\n\
               clearTimeout(cleared);\n\
               myChart.showLoading();\n\
               $.get(ROOT_PATH + '/data/bars.json', function (values) {\n\
                 setTimeout(function () {\n\
                   myChart.hideLoading();\n\
                   myChart.setOption({\n\
                     grid: { left: 0, right: 0, top: 0, bottom: 0 },\n\
                     xAxis: { type: 'category', show: false, data: ['a', 'b'] },\n\
                     yAxis: { show: false, max: 5 },\n\
                     series: [{ type: 'bar', data: values, barWidth: '100%',\n\
                       itemStyle: { color: '#f00' } }]\n\
                   });\n\
                 }, 300);\n\
               });\n\
               setInterval(function () { throw new Error('an interval ran'); }, 1);\n",
        data: &[("/data/bars.json", "[5, 5]")],
    };
    let picture = picture(host, &example).expect("capture should succeed");
    assert!(red(&picture) > 0.9, "{}", red(&picture));
}

#[test]
fn examples_that_ask_for_data_they_were_not_given_fail() {
    let Some(host) = ladybird::development_host() else {
        return;
    };
    let example = Example {
        name: "missing",
        title: "Missing",
        code: "$.getJSON(ROOT_PATH + '/data/missing.json', function () {});\n\
               option = { series: [] };\n",
        data: &[],
    };
    let error = picture(host, &example).expect_err("missing data should fail");
    assert!(
        matches!(
            &error,
            Error::Capture(CaptureError::Page(text)) if text == "example requested missing \
                data URL: https://example.invalid/examples/data/missing.json"
        ),
        "{error}"
    );
}

#[test]
fn examples_draw_the_same_random_numbers_each_time() {
    let Some(host) = ladybird::development_host() else {
        return;
    };
    let mut drawn = Vec::new();
    for _ in 0..2 {
        let (mut renderer, events) = start(&host, Viewport::new(PixelSize::new(100, 100)));
        let page = renderer.page();
        let example = Example {
            name: "random",
            title: "Random",
            code: "tgk.postMessage({ random: [Math.random(), Math.random()] });\n\
                   option = { series: [] };\n",
            data: &[],
        };
        let mut sent = false;
        let random = loop {
            match events.recv_timeout(std::time::Duration::from_secs(20)) {
                Ok(RendererEvent::Ready) if !sent => {
                    sent = true;
                    page.post_message(&example.spec(STILL))
                        .expect("message should post");
                }
                Ok(RendererEvent::Message(message)) => {
                    if let Some(random) = message.get("random") {
                        break random.clone();
                    }
                }
                Ok(_) => {}
                Err(error) => panic!("no numbers received: {error}"),
            }
        };
        renderer.stop().expect("host should stop");
        drawn.push(random);
    }
    assert_eq!(drawn[0], drawn[1]);
    let numbers: Vec<f64> = drawn[0]
        .as_array()
        .unwrap()
        .iter()
        .map(|number| number.as_f64().unwrap())
        .collect();
    assert!(
        (numbers[0] - numbers[1]).abs() > f64::EPSILON,
        "{numbers:?}"
    );
    assert!(
        numbers.iter().all(|n| (0.0..1.0).contains(n)),
        "{numbers:?}"
    );
}
