//! End-to-end tests for [`Model`]: state transitions, replies, rasterization, and hygiene rules.

use std::num::NonZeroU32;

use super::*;
use crate::kitty::{
    AnimationControl, Compose, Delete, FrameEdit, ImageId, Medium, Pixels, Placement as Place,
    PlacementId, Put, Quiet, Transmit,
};
use crate::placeholder::Writer;

/// 20×10 cells of 4×4 pixels.
fn model() -> Model {
    Model::new(Geometry {
        cols: 20,
        rows: 10,
        cell_width: 4,
        cell_height: 4,
    })
}

fn id(id: u32) -> ImageId {
    ImageId::new(id).unwrap()
}

fn pid(id: u32) -> PlacementId {
    PlacementId::new(id).unwrap()
}

fn byte(value: u32) -> u8 {
    u8::try_from(value % 256).unwrap()
}

/// RGBA pixels where pixel (x, y) is `[x, y, tag, 255]`.
fn pattern(width: u32, height: u32, tag: u8) -> Vec<u8> {
    (0..height)
        .flat_map(|y| (0..width).flat_map(move |x| [byte(x), byte(y), tag, 255]))
        .collect()
}

/// RGBA pixels all of one color.
fn solid(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    rgba.repeat(usize::try_from(width * height).unwrap())
}

fn feed<M: Media>(model: &mut Model<M>, encode: impl FnOnce(&mut Vec<u8>)) {
    let mut out = Vec::new();
    encode(&mut out);
    model.feed(&out);
}

/// Sends image `image` of `width` × `height` pixels inline, placed at the cursor with
/// placement id 1, leaving the cursor where it is.
fn show(model: &mut Model, image: u32, width: u32, height: u32, rgba: &[u8]) {
    feed(model, |out| {
        Transmit::new(id(image), Pixels::rgba(width, height, Medium::Inline(rgba)))
            .display(Place::new().id(PlacementId::ONE).keep_cursor())
            .quiet(Quiet::Silent)
            .encode(out);
    });
}

fn rules(model: &Model) -> Vec<Rule> {
    model
        .violations()
        .iter()
        .map(|violation| violation.rule.clone())
        .collect()
}

fn assert_clean(model: &Model) {
    let violations: Vec<String> = model.violations().iter().map(ToString::to_string).collect();
    assert!(violations.is_empty(), "{violations:#?}");
}

/// The canvas of the cells at `col`, `row`, `cols` × `rows`.
fn draw(model: &Model, col: u16, row: u16, cols: u16, rows: u16) -> Canvas {
    model.rasterize(Area {
        col,
        row,
        cols,
        rows,
    })
}

fn reply(text: &str) -> Vec<u8> {
    format!("\x1b_G{text}\x1b\\").into_bytes()
}

mod transmission {
    use super::*;

    #[test]
    fn stores_the_pixels_and_replies() {
        let mut model = model();
        let rgba = pattern(3, 2, 7);
        feed(&mut model, |out| {
            Transmit::new(id(5), Pixels::rgba(3, 2, Medium::Inline(&rgba)))
                .transient()
                .encode(out);
        });
        assert_eq!(model.take_replies(), reply("i=5;OK"));
        let image = model.image(5).unwrap();
        assert_eq!(
            (image.width(), image.height(), image.pixels()),
            (3, 2, &rgba[..])
        );
        assert_eq!(
            (image.id(), image.number(), image.version()),
            (Some(5), None, 1)
        );
        assert!(image.is_transient() && !image.is_rgb());
        assert_eq!(image.placements(), []);
        assert_clean(&model);
    }

    #[test]
    fn rgb_becomes_opaque_rgba() {
        let mut model = model();
        feed(&mut model, |out| {
            Transmit::new(
                id(1),
                Pixels::rgb(2, 1, Medium::Inline(&[1, 2, 3, 4, 5, 6])),
            )
            .encode(out);
        });
        let image = model.image(1).unwrap();
        assert_eq!(image.pixels(), [1, 2, 3, 255, 4, 5, 6, 255]);
        assert!(image.is_rgb());
    }

    #[test]
    fn quiet_levels_suppress_replies() {
        let mut model = model();
        let good = pattern(1, 1, 0);
        let bad = [0_u8; 3];
        for (quiet, rgba, expected) in [
            (Quiet::Normal, &good[..], reply("i=1;OK")),
            (Quiet::ErrorsOnly, &good[..], Vec::new()),
            (Quiet::Silent, &good[..], Vec::new()),
            (
                Quiet::ErrorsOnly,
                &bad[..],
                reply("i=1;EINVAL:image data does not match its dimensions"),
            ),
            (Quiet::Silent, &bad[..], Vec::new()),
        ] {
            feed(&mut model, |out| {
                Transmit::new(id(1), Pixels::rgba(1, 1, Medium::Inline(rgba)))
                    .quiet(quiet)
                    .encode(out);
            });
            assert_eq!(model.take_replies(), expected, "{quiet:?}");
        }
    }

    #[test]
    fn refuses_bad_data() {
        let mut model = model();
        for (command, expected) in [
            (
                "a=t,i=1,s=1,v=1;AAAA",
                "EINVAL:image data does not match its dimensions",
            ),
            ("a=t,i=1,v=1;AAAAAA==", "EINVAL:dimensions required"),
            (
                "a=t,i=1,s=10001,v=1;AAAAAA==",
                "EINVAL:dimensions too large",
            ),
            ("a=t,i=1,f=8,s=1,v=1;AA==", "EINVAL:unsupported format"),
        ] {
            model.feed(format!("\x1b_G{command}\x1b\\").as_bytes());
            assert_eq!(
                model.take_replies(),
                reply(&format!("i=1;{expected}")),
                "{command}"
            );
        }
        assert_eq!(model.images(), []);
        assert_clean(&model);
    }

    #[test]
    fn needs_an_id_to_reply() {
        let mut model = model();
        let rgba = solid(4, 4, [9, 9, 9, 255]);
        model.feed(b"\x1b_Ga=T,s=4,v=4,C=1;");
        let mut payload = Vec::new();
        crate::base64::encode(&rgba, &mut payload);
        model.feed(&payload);
        model.feed(b"\x1b\\");
        assert_eq!(model.replies(), b"");
        assert_eq!(rules(&model), [Rule::MissingImageId]);
        // Shown all the same, under no id.
        assert_eq!(model.images()[0].id(), None);
        assert_eq!(draw(&model, 0, 0, 1, 1).pixels(), rgba);
    }

    #[test]
    fn refuses_an_id_with_a_number() {
        let mut model = model();
        model.feed(b"\x1b_Ga=t,i=1,I=2,s=1,v=1;AAAAAA==\x1b\\");
        assert_eq!(
            model.take_replies(),
            reply("i=1,I=2;EINVAL:image id and number are mutually exclusive")
        );
        assert_eq!(model.images(), []);
        assert!(matches!(rules(&model)[..], [Rule::Malformed { .. }]));
    }

    #[test]
    fn numbers_take_the_lowest_free_id() {
        let mut model = model();
        show(&mut model, 1, 1, 1, &pattern(1, 1, 0));
        for _ in 0..2 {
            model.feed(b"\x1b_Ga=t,I=7,s=1,v=1;AAAA/w==\x1b\\");
        }
        assert_eq!(
            model.take_replies(),
            [reply("i=2,I=7;OK"), reply("i=3,I=7;OK")].concat()
        );
        assert_eq!(rules(&model), [Rule::PileUp, Rule::PileUp]);
        // A placement by number shows the newest.
        model.feed(b"\x1b_Ga=p,I=7,p=4,C=1\x1b\\");
        assert_eq!(model.take_replies(), reply("i=3,I=7,p=4;OK"));
        assert_eq!(model.image(3).unwrap().placements().len(), 1);
        assert_eq!(model.image(2).unwrap().placements(), []);
    }

    #[test]
    fn sending_an_id_again_replaces_the_image_and_its_placements() {
        let mut model = model();
        show(&mut model, 1, 4, 4, &solid(4, 4, [1, 1, 1, 255]));
        show(&mut model, 2, 4, 4, &solid(4, 4, [2, 2, 2, 255]));
        feed(&mut model, |out| {
            Transmit::new(
                id(1),
                Pixels::rgba(4, 4, Medium::Inline(&solid(4, 4, [3; 4]))),
            )
            .encode(out);
        });
        let image = model.image(1).unwrap();
        assert_eq!((image.pixels()[0], image.placements().len()), (3, 0));
        // It keeps its place in the stacking order.
        assert_eq!(model.images()[0].id(), Some(1));
        assert_clean(&model);
    }

    #[test]
    fn queries_load_but_store_nothing() {
        let mut model = model();
        show(&mut model, 9, 1, 1, &pattern(1, 1, 0));
        model.media_mut().create_shared_memory("/probe", vec![0; 3]);
        feed(&mut model, |out| {
            let shm = Medium::SharedMemory {
                name: "/probe",
                size: 3,
            };
            crate::kitty::Query::new(id(9), Pixels::rgb(1, 1, shm)).encode(out);
        });
        assert_eq!(model.take_replies(), reply("i=9;OK"));
        // The object is gone, and image 9 is untouched.
        assert!(!model.media().has_shared_memory(b"/probe"));
        assert_eq!(model.image(9).unwrap().placements().len(), 1);
        assert_clean(&model);
    }

    #[test]
    fn queries_need_an_id() {
        let mut model = model();
        model.feed(b"\x1b_Ga=q,I=3,s=1,v=1;AAAA/w==\x1b\\");
        assert_eq!(model.replies(), b"");
        assert_eq!(rules(&model), [Rule::MissingImageId]);
    }
}

mod feature_queries {
    use super::*;

    #[test]
    fn echo_the_keys_kitty_supports_for_the_action() {
        let mut model = model();
        for (query, answer) in [
            // tgk's probe: frame edits that replace pixels, and blending them.
            ("a=q,i=31,e=f,r=1,X=1", "i=31,e=f,r=1,X=1;OK"),
            // Defaults and keys the action does not take are left out; formats only those
            // every action decodes.
            (
                "a=q,i=32,e=T,f=24,s=3,v=2,o=z,U=1,C=0,z=-2,m=1",
                "i=32,e=T,o=z,f=24,s=3,v=2,U=1,z=-2;OK",
            ),
            ("a=q,i=33,e=p,p=4,c=2,X=0,H=-1", "i=33,e=p,p=4,c=2,H=-1;OK"),
            ("a=q,i=34,e=d,d=I,z=1", "i=34,e=d,d=I,z=1;OK"),
            ("a=q,i=35,e=a,s=4,v=2", "i=35,e=a,v=2;OK"),
            ("a=q,i=36,e=f,s=20000,N=1", "i=36,e=f,N=1;OK"),
            // Actions there are not: only the id.
            ("a=q,i=37,e=Z", "i=37;OK"),
        ] {
            model.feed(format!("\x1b_G{query}\x1b\\").as_bytes());
            assert_eq!(model.take_replies(), reply(answer), "{query}");
        }
        // Quiet, or without an id, there is no answer.
        model.feed(b"\x1b_Ga=q,i=38,e=f,q=1\x1b\\\x1b_Ga=q,e=f\x1b\\");
        assert_eq!(model.replies(), b"");
        assert_eq!(model.images(), []);
        assert_clean(&model);
    }

    #[test]
    fn leave_a_transmission_in_progress_alone() {
        let mut model = model();
        // 40×30 RGBA: two chunks.
        let rgba = pattern(40, 30, 1);
        let mut out = Vec::new();
        Transmit::new(id(5), Pixels::rgba(40, 30, Medium::Inline(&rgba))).encode(&mut out);
        let split = out.windows(2).position(|pair| pair == b"\x1b\\").unwrap() + 2;
        model.feed(&out[..split]);
        model.feed(b"\x1b_Ga=q,i=31,e=f,r=1\x1b\\");
        assert!(model.is_loading());
        model.feed(&out[split..]);
        let mut expected = reply("i=31,e=f,r=1;OK");
        expected.extend(reply("i=5;OK"));
        assert_eq!(model.take_replies(), expected);
        assert_eq!(model.image(5).unwrap().pixels(), rgba);
        // Asked between chunks, which some terminals take for one.
        assert_eq!(rules(&model), [Rule::Interleaved]);
    }
}

mod chunks {
    use super::*;

    /// An image big enough for several chunks: 40×30 RGBA is 4800 bytes, 6400 in base64.
    fn big() -> Vec<u8> {
        pattern(40, 30, 1)
    }

    /// The first chunk of a 1×2 RGBA image: six of its eight bytes, and `AAA=` the rest.
    const FIRST_OF_TWO: &[u8] = b"\x1b_Ga=t,i=1,s=1,v=2,m=1;AAAAAAAA\x1b\\";

    #[test]
    fn complete_at_the_last_chunk() {
        let mut model = model();
        let rgba = big();
        let mut out = Vec::new();
        Transmit::new(id(3), Pixels::rgba(40, 30, Medium::Inline(&rgba)))
            .display(Place::new().id(pid(1)).keep_cursor())
            .encode(&mut out);
        let split = out.windows(2).position(|pair| pair == b"\x1b\\").unwrap() + 2;
        model.feed(&out[..split]);
        assert!(model.is_loading());
        assert_eq!(model.images(), []);
        assert_eq!(model.replies(), b"");
        model.feed(&out[split..]);
        assert!(!model.is_loading());
        assert_eq!(model.take_replies(), reply("i=3,p=1;OK"));
        assert_eq!(model.image(3).unwrap().pixels(), rgba);
        assert_eq!(draw(&model, 0, 0, 10, 8).pixels()[..16], rgba[..16]);
        assert_clean(&model);
    }

    #[test]
    fn frame_edits_complete_at_the_last_chunk() {
        let mut model = model();
        show(&mut model, 3, 40, 30, &solid(40, 30, [0, 0, 0, 255]));
        let patch = big();
        feed(&mut model, |out| {
            FrameEdit::root(id(3), Pixels::rgba(40, 30, Medium::Inline(&patch)), 0, 0)
                .quiet(Quiet::ErrorsOnly)
                .encode(out);
        });
        assert_eq!(model.replies(), b"");
        assert_eq!(model.image(3).unwrap().pixels(), patch);
        assert_clean(&model);
    }

    #[test]
    fn a_later_chunk_may_change_the_quiet_level() {
        let mut model = model();
        model.feed(FIRST_OF_TWO);
        model.feed(b"\x1b_Gq=1,m=0;AAA=\x1b\\");
        assert_eq!(model.replies(), b"");
        assert_eq!(rules(&model), [Rule::ContinuationKeys]);
        assert_eq!(model.image(1).unwrap().height(), 2);
    }

    #[test]
    fn a_split_group_is_reported_and_dropped() {
        let mut model = model();
        model.feed(b"\x1b_Ga=t,i=1,s=1,v=1,m=1;AAA\x1b\\");
        assert_eq!(rules(&model), [Rule::UnalignedChunk { len: 3 }]);
        assert!(!model.is_loading());
    }

    #[test]
    fn continuation_keys_are_checked() {
        let mut model = model();
        model.feed(FIRST_OF_TWO);
        model.feed(b"\x1b_Ga=f,m=0;AAA=\x1b\\");
        assert_eq!(rules(&model), [Rule::ContinuationKeys]);
        assert_eq!(model.take_replies(), reply("i=1;OK"));
    }

    #[test]
    fn inline_commands_between_chunks_become_part_of_the_load() {
        let mut model = model();
        model.feed(FIRST_OF_TWO);
        model.feed(b"\x1b_Ga=t,i=2,s=1,v=1;AAA=\x1b\\");
        assert_eq!(rules(&model), [Rule::Interleaved]);
        assert_eq!(model.take_replies(), reply("i=1;OK"));
        assert!(model.image(2).is_none());
    }

    #[test]
    fn a_deletion_between_chunks_abandons_the_load() {
        let mut model = model();
        model.feed(FIRST_OF_TWO);
        feed(&mut model, |out| Delete::visible().encode(out));
        assert!(!model.is_loading());
        model.feed(b"\x1b_Gm=0;AAAA\x1b\\");
        assert_eq!(rules(&model), [Rule::Interleaved, Rule::OrphanChunk]);
        assert_eq!(model.images(), []);
    }

    #[test]
    fn a_transmission_from_elsewhere_abandons_the_load() {
        let mut model = model();
        model.media_mut().create_file("/a.rgb", vec![1, 2, 3]);
        model.feed(FIRST_OF_TWO);
        feed(&mut model, |out| {
            let file = Medium::File {
                path: b"/a.rgb",
                size: None,
            };
            Transmit::new(id(2), Pixels::rgb(1, 1, file)).encode(out);
        });
        assert!(!model.is_loading());
        assert_eq!(model.take_replies(), reply("i=2;OK"));
        assert_eq!(rules(&model), [Rule::Interleaved]);
    }

    #[test]
    fn placements_between_chunks_are_executed() {
        let mut model = model();
        show(&mut model, 9, 1, 1, &pattern(1, 1, 0));
        model.feed(FIRST_OF_TWO);
        feed(&mut model, |out| {
            Put::new(id(9), Place::new().id(pid(2)).keep_cursor()).encode(out);
        });
        assert!(model.is_loading());
        model.feed(b"\x1b_Gm=0;AAA=\x1b\\");
        assert_eq!(
            model.take_replies(),
            [reply("i=9,p=2;OK"), reply("i=1;OK")].concat()
        );
        assert_eq!(rules(&model), [Rule::Interleaved]);
    }

    #[test]
    fn orphans_are_dropped() {
        let mut model = model();
        model.feed(b"\x1b_Gm=0;AAAA\x1b\\\x1b_Ga=f,q=2,m=1;AAAA\x1b\\");
        assert_eq!(rules(&model), [Rule::OrphanChunk, Rule::OrphanChunk]);
        assert!(!model.is_loading());
    }

    #[test]
    fn replacing_in_chunks_leaves_a_hole_until_the_end_in_most_terminals() {
        let hole: &[_] = &[Rule::ChunkedReplacement { id: 3 }];
        for (mut model, meanwhile, broken) in [
            (model(), [0; 4], hole),
            (model().keeping_replaced_images(), [5, 5, 5, 255], &[]),
        ] {
            show(&mut model, 3, 40, 30, &solid(40, 30, [5, 5, 5, 255]));
            let rgba = big();
            let mut out = Vec::new();
            Transmit::new(id(3), Pixels::rgba(40, 30, Medium::Inline(&rgba)))
                .display(Place::new().id(pid(1)).keep_cursor())
                .quiet(Quiet::Silent)
                .encode(&mut out);
            let split = out.windows(2).position(|pair| pair == b"\x1b\\").unwrap() + 2;
            model.feed(&out[..split]);
            assert_eq!(draw(&model, 0, 0, 1, 1).pixels(), meanwhile.repeat(16));
            model.feed(&out[split..]);
            assert_eq!(draw(&model, 0, 0, 1, 1).pixel(1, 2), [1, 2, 1, 255]);
            assert_eq!(model.images().len(), 1);
            assert_eq!(rules(&model), broken);
        }
    }
}

mod media {
    use super::*;

    #[test]
    fn shared_memory_is_read_and_unlinked() {
        let mut model = model();
        let rgba = pattern(2, 2, 3);
        model
            .media_mut()
            .create_shared_memory("/tgk-a", rgba.clone());
        feed(&mut model, |out| {
            let shm = Medium::SharedMemory {
                name: "/tgk-a",
                size: 16,
            };
            Transmit::new(id(1), Pixels::rgba(2, 2, shm)).encode(out);
        });
        assert_eq!(model.take_replies(), reply("i=1;OK"));
        assert_eq!(model.image(1).unwrap().pixels(), rgba);
        assert_eq!(model.media().shared_memory_count(), 0);
        assert_clean(&model);
    }

    #[test]
    fn missing_or_short_data_is_unreadable() {
        let mut model = model();
        model.media_mut().create_shared_memory("/short", vec![0; 3]);
        for name in ["/missing", "/short"] {
            feed(&mut model, |out| {
                let shm = Medium::SharedMemory { name, size: 4 };
                Transmit::new(id(1), Pixels::rgba(1, 1, shm)).encode(out);
            });
        }
        let unreadable = reply("i=1;EBADF:failed to read the image data");
        assert_eq!(
            model.take_replies(),
            [unreadable.clone(), unreadable].concat()
        );
        // Opened, so unlinked, even though it was too short.
        assert!(!model.media().has_shared_memory(b"/short"));
    }

    #[test]
    fn names_must_not_repeat() {
        let mut model = model();
        for _ in 0..2 {
            model.media_mut().create_shared_memory("/same", vec![0; 4]);
            feed(&mut model, |out| {
                let shm = Medium::SharedMemory {
                    name: "/same",
                    size: 4,
                };
                Transmit::new(id(1), Pixels::rgba(1, 1, shm)).encode(out);
            });
        }
        assert_eq!(
            rules(&model),
            [Rule::SharedMemoryReused {
                name: "/same".to_owned()
            }]
        );
    }

    #[test]
    fn without_a_size_only_the_pixels_are_read() {
        let mut model = model();
        // macOS rounds objects up to whole pages.
        model
            .media_mut()
            .create_shared_memory("/page", vec![7; 4096]);
        model.feed(b"\x1b_Ga=t,i=1,t=s,f=24,s=2,v=1;L3BhZ2U=\x1b\\");
        assert_eq!(model.take_replies(), reply("i=1;OK"));
        assert_eq!(rules(&model), [Rule::SharedMemoryWithoutSize]);
    }

    #[test]
    fn temporary_files_are_deleted_once_read() {
        let mut model = model();
        let path = b"/tmp/tgk-tty-graphics-protocol/f1";
        model.media_mut().create_file(&path[..], pattern(1, 1, 0));
        feed(&mut model, |out| {
            let file = Medium::TempFile {
                path,
                size: Some(4),
            };
            Transmit::new(id(1), Pixels::rgba(1, 1, file)).encode(out);
        });
        assert_eq!(model.take_replies(), reply("i=1;OK"));
        assert!(!model.media().has_file(path));
    }

    #[test]
    fn temporary_files_must_be_named_for_the_protocol() {
        let mut model = model();
        model.media_mut().create_file("/tmp/f1", pattern(1, 1, 0));
        feed(&mut model, |out| {
            let file = Medium::TempFile {
                path: b"/tmp/f1",
                size: None,
            };
            Transmit::new(id(1), Pixels::rgba(1, 1, file)).encode(out);
        });
        assert_eq!(
            model.take_replies(),
            reply("i=1;EINVAL:temporary file not named correctly")
        );
        assert!(model.media().has_file(b"/tmp/f1"));
    }

    #[test]
    fn files_are_read_from_an_offset_and_kept() {
        let mut model = model();
        model
            .media_mut()
            .create_file("/a", vec![9, 9, 1, 2, 3, 4, 9]);
        model.feed(b"\x1b_Ga=t,i=1,t=f,s=1,v=1,O=2,S=4;L2E=\x1b\\");
        assert_eq!(model.take_replies(), reply("i=1;OK"));
        assert_eq!(model.image(1).unwrap().pixels(), [1, 2, 3, 4]);
        assert!(model.media().has_file(b"/a"));
        // Past the end.
        model.feed(b"\x1b_Ga=t,i=1,t=f,s=1,v=1,O=4,S=4;L2E=\x1b\\");
        assert_eq!(
            model.take_replies(),
            reply("i=1;EBADF:failed to read the image data")
        );
    }

    /// Media whose "zlib" is a marker byte before the data, and whose "PNG" is a fixed image.
    #[derive(Default)]
    struct Fake {
        memory: InMemory,
        limits: Vec<usize>,
    }

    impl Media for Fake {
        fn take_shared_memory(&mut self, name: &[u8]) -> Result<Vec<u8>, MediaError> {
            self.memory.take_shared_memory(name)
        }

        fn read_file(&mut self, path: &[u8]) -> Result<Vec<u8>, MediaError> {
            self.memory.read_file(path)
        }

        fn take_file(&mut self, path: &[u8]) -> Result<Vec<u8>, MediaError> {
            self.memory.take_file(path)
        }

        fn inflate(&mut self, data: &[u8], limit: usize) -> Result<Vec<u8>, MediaError> {
            self.limits.push(limit);
            match data.split_first() {
                Some((b'Z', rest)) if rest.len() <= limit => Ok(rest.to_vec()),
                _ => Err(MediaError::Corrupt),
            }
        }

        fn decode_png(&mut self, data: &[u8]) -> Result<DecodedImage, MediaError> {
            match data {
                b"PNG" => Ok(DecodedImage {
                    width: 1,
                    height: 1,
                    rgba: vec![1, 2, 3, 4],
                }),
                _ => Err(MediaError::Corrupt),
            }
        }
    }

    fn fake() -> Model<Fake> {
        Model::with_media(
            Geometry {
                cols: 4,
                rows: 4,
                cell_width: 1,
                cell_height: 1,
            },
            Fake::default(),
        )
    }

    #[test]
    fn compressed_data_is_inflated_by_the_media() {
        let mut model = fake();
        let mut data = vec![b'Z'];
        data.extend(pattern(1, 1, 0));
        feed(&mut model, |out| transmit_compressed(&data, out));
        assert_eq!(model.take_replies(), reply("i=1;OK"));
        assert_eq!(model.media().limits, [4]);
        feed(&mut model, |out| transmit_compressed(b"X", out));
        assert_eq!(model.take_replies(), reply("i=1;EINVAL:failed to inflate"));
        assert_eq!(model.violations(), []);
    }

    #[test]
    fn png_is_decoded_by_the_media() {
        let mut model = fake();
        feed(&mut model, |out| transmit_png(b"PNG", out));
        assert_eq!(model.take_replies(), reply("i=1;OK"));
        assert_eq!(model.image(1).unwrap().pixels(), [1, 2, 3, 4]);
        feed(&mut model, |out| transmit_png(b"GIF", out));
        assert_eq!(
            model.take_replies(),
            reply("i=1;EBADPNG:failed to decode the PNG data")
        );
    }

    /// Sends `data` as image 1 in PNG format.
    fn transmit_png(data: &[u8], out: &mut Vec<u8>) {
        Transmit::new(id(1), Pixels::png(Medium::Inline(data))).encode(out);
    }

    /// Sends `data` as image 1, one RGBA pixel compressed.
    fn transmit_compressed(data: &[u8], out: &mut Vec<u8>) {
        Transmit::new(id(1), Pixels::rgba(1, 1, Medium::Inline(data)).compressed()).encode(out);
    }

    #[test]
    fn media_without_decoders_are_reported() {
        let mut model = super::model();
        feed(&mut model, |out| transmit_png(b"PNG", out));
        feed(&mut model, |out| transmit_compressed(b"Z", out));
        assert_eq!(
            model.take_replies(),
            [
                reply("i=1;EBADPNG:failed to decode the PNG data"),
                reply("i=1;EINVAL:failed to inflate"),
            ]
            .concat()
        );
        assert!(matches!(
            rules(&model)[..],
            [Rule::Unsupported { .. }, Rule::Unsupported { .. }]
        ));
    }
}

mod placement {
    use super::*;

    fn put(model: &mut Model, image: u32, place: Place) {
        feed(model, |out| Put::new(id(image), place).encode(out));
    }

    #[test]
    fn at_the_cursor() {
        let mut model = model();
        feed(&mut model, |out| {
            Transmit::new(id(1), Pixels::rgba(8, 4, Medium::Inline(&pattern(8, 4, 0)))).encode(out);
        });
        model.feed(b"\x1b[3;5H");
        put(
            &mut model,
            1,
            Place::new().id(pid(2)).keep_cursor().z_index(-4),
        );
        assert_eq!(
            model.take_replies(),
            [reply("i=1;OK"), reply("i=1,p=2;OK")].concat()
        );
        let placement = model.image(1).unwrap().placement(2).unwrap();
        assert_eq!(placement.anchor(), Anchor::Cell { col: 4, row: 2 });
        assert_eq!(
            (placement.cells(), placement.z_index(), placement.id()),
            ((2, 1), -4, Some(2))
        );
        assert_eq!(model.cursor(), (4, 2));
        assert_clean(&model);
    }

    #[test]
    fn the_same_id_replaces() {
        let mut model = model();
        show(&mut model, 1, 4, 4, &pattern(4, 4, 0));
        model.feed(b"\x1b[5;5H");
        put(
            &mut model,
            1,
            Place::new().id(PlacementId::ONE).keep_cursor(),
        );
        let placements = model.image(1).unwrap().placements();
        assert_eq!(placements.len(), 1);
        assert_eq!(placements[0].anchor(), Anchor::Cell { col: 4, row: 4 });
        assert_clean(&model);
    }

    #[test]
    fn without_ids_they_pile_up() {
        let mut model = model();
        show(&mut model, 1, 4, 4, &pattern(4, 4, 0));
        put(&mut model, 1, Place::new().keep_cursor());
        put(&mut model, 1, Place::new().keep_cursor());
        assert_eq!(model.image(1).unwrap().placements().len(), 3);
        assert_eq!(rules(&model), [Rule::PileUp, Rule::PileUp]);
    }

    #[test]
    fn of_an_unknown_image_fail() {
        let mut model = model();
        put(&mut model, 7, Place::new().id(pid(1)).keep_cursor());
        assert_eq!(
            model.take_replies(),
            reply("i=7,p=1;ENOENT:image not found")
        );
        assert_eq!(rules(&model), [Rule::UnknownImage { key: 'i', value: 7 }]);
    }

    #[test]
    fn move_the_cursor_without_c1() {
        let mut model = model();
        show(&mut model, 1, 8, 8, &pattern(8, 8, 0));
        model.feed(b"\x1b[2;3H");
        put(&mut model, 1, Place::new().id(pid(2)));
        // Right by two columns and down by one of its two rows.
        assert_eq!(model.cursor(), (4, 2));
        // Past the last column: to the start of the next line.
        model.feed(b"\x1b[2;19H");
        put(&mut model, 1, Place::new().id(pid(3)));
        assert_eq!(model.cursor(), (0, 3));
        assert_eq!(rules(&model), [Rule::CursorMovement, Rule::CursorMovement]);
    }

    #[test]
    fn past_the_bottom_scroll_the_screen() {
        let mut model = model();
        show(&mut model, 1, 4, 12, &pattern(4, 12, 0));
        model.feed(b"\x1b[9;1H");
        put(&mut model, 1, Place::new().id(pid(2)));
        // Three rows from row 8 end on row 10, one past the bottom: everything moves up.
        assert_eq!(model.cursor(), (1, 9));
        let image = model.image(1).unwrap();
        assert_eq!(
            image.placement(1).unwrap().anchor(),
            Anchor::Cell { col: 0, row: -1 }
        );
        assert_eq!(
            image.placement(2).unwrap().anchor(),
            Anchor::Cell { col: 0, row: 7 }
        );
    }

    #[test]
    fn cover_cells_as_kitty_computes_them() {
        let mut model = model();
        show(&mut model, 1, 10, 6, &pattern(10, 6, 0));
        for (number, place, cells) in [
            // Native size: 10×6 pixels over 4×4 cells.
            (2, Place::new(), (3, 2)),
            // With an offset that pushes it into another cell.
            (3, Place::new().cell_offset(3, 3), (4, 3)),
            // Columns given: rows keep the aspect ratio, 16 px wide is 9.6 high.
            (4, Place::new().cells(4, 0), (4, 3)),
            // Rows given: 8 px high is 13.3 wide.
            (5, Place::new().cells(0, 2), (4, 2)),
            (6, Place::new().cells(7, 1), (7, 1)),
            // A source rectangle of 3×6 from x=8, clamped to the image: 2×6.
            (7, Place::new().source(8, 0, 3, 6), (1, 2)),
        ] {
            put(&mut model, 1, place.id(pid(number)).keep_cursor());
            let placement = model.image(1).unwrap().placement(number).unwrap();
            assert_eq!(placement.cells(), cells, "placement {number}");
        }
        let clamped = model.image(1).unwrap().placement(7).unwrap();
        assert_eq!(clamped.source(), (8, 0, 2, 6));
    }

    #[test]
    fn offsets_stay_inside_the_cell() {
        let mut model = model();
        show(&mut model, 1, 1, 1, &pattern(1, 1, 0));
        put(
            &mut model,
            1,
            Place::new().id(pid(2)).keep_cursor().cell_offset(9, 2),
        );
        let placement = model.image(1).unwrap().placement(2).unwrap();
        assert_eq!(placement.cell_offset(), (3, 2));
    }

    #[test]
    fn relative_placements_are_not_modeled() {
        let mut model = model();
        show(&mut model, 1, 1, 1, &pattern(1, 1, 0));
        show(&mut model, 2, 1, 1, &pattern(1, 1, 0));
        put(
            &mut model,
            2,
            Place::new()
                .id(pid(2))
                .keep_cursor()
                .relative_to(id(1), Some(PlacementId::ONE), 1, 1),
        );
        assert_eq!(model.image(2).unwrap().placements().len(), 1);
        assert!(matches!(rules(&model)[..], [Rule::Unsupported { .. }]));
        // An image without an id that cannot be placed is not kept.
        model.feed(b"\x1b_Ga=T,s=1,v=1,P=1,C=1;AAAA/w==\x1b\\");
        assert_eq!(model.images().len(), 2);
        assert!(matches!(
            rules(&model)[1..],
            [Rule::MissingImageId, Rule::Unsupported { .. }]
        ));
    }
}

mod pixels {
    use super::*;

    #[test]
    fn unscaled_images_are_exact_with_offsets_and_sources() {
        let mut model = model();
        let rgba = pattern(6, 5, 2);
        feed(&mut model, |out| {
            Transmit::new(id(1), Pixels::rgba(6, 5, Medium::Inline(&rgba))).encode(out);
        });
        model.feed(b"\x1b[2;2H");
        feed(&mut model, |out| {
            let place = Place::new()
                .id(pid(1))
                .keep_cursor()
                .source(1, 2, 4, 3)
                .cell_offset(2, 1);
            Put::new(id(1), place).encode(out);
        });
        let canvas = draw(&model, 1, 1, 2, 1);
        // The cell starts at pixel (4, 4); the image at (6, 5), showing source (1, 2) onwards.
        assert_eq!(canvas.pixel(0, 0), [0; 4]);
        assert_eq!(canvas.pixel(2, 1), [1, 2, 2, 255]);
        assert_eq!(canvas.pixel(5, 3), [4, 4, 2, 255]);
        // The source's last row, image row 4, lands on pixel row 7: the next row of cells
        // is empty.
        assert_eq!(canvas.pixel(2, 3), [1, 4, 2, 255]);
        assert_eq!(draw(&model, 1, 2, 2, 1).pixels(), vec![0; 8 * 4 * 4]);
    }

    #[test]
    fn stretching_interpolates_between_pixel_centers() {
        let mut model = model();
        let rgba = [[0, 0, 0, 255], [255, 255, 255, 255]].concat();
        feed(&mut model, |out| {
            Transmit::new(id(1), Pixels::rgba(2, 1, Medium::Inline(&rgba)))
                .display(Place::new().id(pid(1)).keep_cursor().cells(1, 1))
                .encode(out);
        });
        let canvas = draw(&model, 0, 0, 1, 1);
        // Two pixels stretched over four: centers at 0.25, 0.75, 1.25 and 1.75 of the source.
        let row: Vec<u8> = canvas.pixels()[..16].iter().step_by(4).copied().collect();
        assert_eq!(row, [0, 64, 191, 255]);
        // Every row is the same: one source row, clamped.
        assert_eq!(canvas.pixels()[..16], canvas.pixels()[48..]);
    }

    #[test]
    fn one_given_side_keeps_the_aspect_ratio() {
        let mut model = model();
        let rgba = solid(2, 1, [9, 9, 9, 255]);
        feed(&mut model, |out| {
            Transmit::new(id(1), Pixels::rgba(2, 1, Medium::Inline(&rgba)))
                .display(Place::new().id(pid(1)).keep_cursor().cells(2, 0))
                .encode(out);
        });
        // 8 pixels wide, so 4 high: the first cell row only.
        let canvas = draw(&model, 0, 0, 2, 2);
        assert_eq!(canvas.pixel(7, 3), [9, 9, 9, 255]);
        assert_eq!(canvas.pixel(7, 4), [0; 4]);
        assert_eq!(model.image(1).unwrap().placements()[0].cells(), (2, 1));
    }

    #[test]
    fn higher_z_and_later_images_are_on_top() {
        let mut model = model();
        let place = |z| Place::new().id(pid(1)).keep_cursor().z_index(z);
        for (image, z, color) in [(1, 5, 1), (2, 5, 2), (3, -1, 3)] {
            feed(&mut model, |out| {
                let rgba = solid(4, 4, [color, 0, 0, 255]);
                Transmit::new(id(image), Pixels::rgba(4, 4, Medium::Inline(&rgba)))
                    .display(place(z))
                    .encode(out);
            });
        }
        assert_eq!(draw(&model, 0, 0, 1, 1).pixel(0, 0), [2, 0, 0, 255]);
        // Raised above, image 1 wins; an image sent again keeps its place.
        feed(&mut model, |out| Put::new(id(1), place(6)).encode(out));
        assert_eq!(draw(&model, 0, 0, 1, 1).pixel(0, 0), [1, 0, 0, 255]);
    }

    #[test]
    fn transparent_pixels_blend_over_what_is_below() {
        let mut model = model();
        show(&mut model, 1, 4, 4, &solid(4, 4, [100, 0, 0, 255]));
        show(&mut model, 2, 4, 4, &solid(4, 4, [200, 0, 0, 128]));
        assert_eq!(draw(&model, 0, 0, 1, 1).pixel(0, 0), [150, 0, 0, 255]);
    }

    #[test]
    fn areas_are_clipped_to_the_screen() {
        let model = model();
        let canvas = draw(&model, 18, 9, 5, 5);
        assert_eq!((canvas.width(), canvas.height()), (8, 4));
        assert_eq!(draw(&model, 30, 30, 5, 5).pixels(), b"");
    }

    #[test]
    fn placements_scroll_with_the_text() {
        let mut model = model();
        model.feed(b"\x1b[10;1H");
        show(&mut model, 1, 4, 4, &solid(4, 4, [1, 1, 1, 255]));
        model.feed(b"\n\n");
        assert_eq!(draw(&model, 0, 7, 1, 1).pixel(0, 0), [1, 1, 1, 255]);
        model.feed(&b"\n".repeat(8));
        assert_eq!(
            model.image(1).unwrap().placements()[0].anchor(),
            Anchor::Cell { col: 0, row: -1 }
        );
        assert_eq!(draw(&model, 0, 0, 20, 10).pixels(), vec![0; 80 * 40 * 4]);
    }
}

mod frame_edits {
    use super::*;

    fn edit(model: &mut Model, image: u32, width: u32, height: u32, at: (u32, u32), rgba: &[u8]) {
        feed(model, |out| {
            let pixels = Pixels::rgba(width, height, Medium::Inline(rgba));
            FrameEdit::root(id(image), pixels, at.0, at.1).encode(out);
        });
    }

    #[test]
    fn replace_a_rectangle_and_keep_placements() {
        let mut model = model();
        show(&mut model, 1, 4, 4, &solid(4, 4, [1, 1, 1, 255]));
        edit(&mut model, 1, 2, 1, (1, 2), &solid(2, 1, [7, 7, 7, 0]));
        assert_eq!(model.take_replies(), reply("i=1,r=1;OK"));
        let image = model.image(1).unwrap();
        assert_eq!((image.version(), image.placements().len()), (2, 1));
        assert_eq!(
            image.pixels()[(2 * 4 + 1) * 4..][..8],
            [7, 7, 7, 0, 7, 7, 7, 0]
        );
        // Fully transparent pixels show nothing.
        let canvas = draw(&model, 0, 0, 1, 1);
        assert_eq!(canvas.pixel(1, 2), [0; 4]);
        assert_eq!(canvas.pixel(3, 2), [1, 1, 1, 255]);
        assert_clean(&model);
    }

    #[test]
    fn without_x1_they_blend() {
        let mut model = model();
        show(&mut model, 1, 1, 1, &[100, 0, 0, 255]);
        feed(&mut model, |out| {
            let pixels = Pixels::rgba(1, 1, Medium::Inline(&[200, 0, 0, 128]));
            FrameEdit::new(id(1), pixels)
                .edit(NonZeroU32::MIN)
                .encode(out);
        });
        assert_eq!(model.image(1).unwrap().pixels(), [150, 0, 0, 255]);
    }

    #[test]
    fn need_extra_keys_in_old_kitty() {
        let [black, clear] = [[0, 0, 0, 255], [9, 9, 9, 128]].map(|rgba| solid(40, 30, rgba));
        let edit = FrameEdit::root(id(1), Pixels::rgba(40, 30, Medium::Inline(&clear)), 0, 0);
        let mut old_kitty = model().like_old_kitty();
        show(&mut old_kitty, 1, 40, 30, &black);
        feed(&mut old_kitty, |out| edit.encode(out));
        let image = old_kitty.image(1).unwrap();
        assert_eq!((image.frame_count(), image.pixels()), (2, &black[..]));
        feed(&mut old_kitty, |out| edit.for_old_kitty().encode(out));
        assert_eq!(old_kitty.image(1).unwrap().pixels(), clear);
        assert_clean(&old_kitty);
        // Other terminals should not get them.
        let mut model = model();
        show(&mut model, 1, 40, 30, &black);
        feed(&mut model, |out| edit.for_old_kitty().encode(out));
        assert_eq!(rules(&model), [Rule::ContinuationKeys]);
    }

    #[test]
    fn are_clipped_to_the_image() {
        let mut model = model();
        show(&mut model, 1, 2, 2, &solid(2, 2, [0, 0, 0, 255]));
        edit(&mut model, 1, 2, 2, (1, 1), &pattern(2, 2, 9));
        assert_eq!(model.image(1).unwrap().pixels()[12..], [0, 0, 9, 255]);
        edit(&mut model, 1, 2, 2, (5, 5), &pattern(2, 2, 9));
        assert_eq!(
            model.take_replies(),
            [reply("i=1,r=1;OK"), reply("i=1,r=1;OK")].concat()
        );
    }

    #[test]
    fn errors() {
        let mut model = model();
        show(&mut model, 1, 2, 2, &solid(2, 2, [0, 0, 0, 255]));
        edit(&mut model, 1, 3, 1, (0, 0), &pattern(3, 1, 0));
        edit(&mut model, 2, 1, 1, (0, 0), &pattern(1, 1, 0));
        model.feed(b"\x1b_Ga=f,i=1,r=1,X=1,s=1,v=1;AAAA\x1b\\");
        assert_eq!(
            model.take_replies(),
            [
                reply("i=1,r=1;EINVAL:frame larger than the image"),
                reply("i=2;ENOENT:image not found"),
                reply("i=1,r=1;ENODATA:insufficient image data"),
            ]
            .concat()
        );
        assert_eq!(rules(&model), [Rule::UnknownImage { key: 'i', value: 2 }]);
    }

    fn frame(number: u32) -> NonZeroU32 {
        NonZeroU32::new(number).unwrap()
    }

    #[test]
    fn of_other_frames_leave_the_picture_alone() {
        let mut model = model();
        show(&mut model, 1, 2, 1, &pattern(2, 1, 0));
        let red = [255, 0, 0, 255];
        feed(&mut model, |out| {
            // Add frame 2 copied from the root with its second pixel red, and a blue frame 3 with
            // its first pixel red.
            let pixels = Pixels::rgba(1, 1, Medium::Inline(&red));
            FrameEdit::new(id(1), pixels)
                .base(frame(1))
                .at(1, 0)
                .encode(out);
            FrameEdit::new(id(1), pixels)
                .background(0x0000_ffff)
                .encode(out);
            // Paint frame 2's first pixel red as well.
            FrameEdit::new(id(1), pixels).edit(frame(2)).encode(out);
        });
        assert_eq!(
            model.take_replies(),
            [
                reply("i=1,r=2;OK"),
                reply("i=1,r=3;OK"),
                reply("i=1,r=2;OK")
            ]
            .concat()
        );
        let image = model.image(1).unwrap();
        assert_eq!((image.frame_count(), image.version()), (3, 1));
        assert_eq!(image.pixels(), pattern(2, 1, 0));
        assert_eq!(image.frame(1), Some(image.pixels()));
        assert_eq!(image.frame(2), Some(&[red, red].concat()[..]));
        assert_eq!(image.frame(3), Some(&[red, [0, 0, 255, 255]].concat()[..]));
        assert_eq!((image.frame(0), image.frame(4)), (None, None));
        feed(&mut model, |out| {
            let pixels = Pixels::rgba(1, 1, Medium::Inline(&red));
            FrameEdit::new(id(1), pixels).base(frame(9)).encode(out);
        });
        assert_eq!(
            model.take_replies(),
            reply("i=1,r=4;EINVAL:no such base frame")
        );
        assert_clean(&model);
        feed(&mut model, |out| AnimationControl::new(id(1)).encode(out));
        assert!(matches!(rules(&model)[..], [Rule::Unsupported { .. }]));
    }

    #[test]
    fn copies_between_frames_move_pixels() {
        let mut model = model();
        show(&mut model, 1, 4, 4, &pattern(4, 4, 0));
        feed(&mut model, |out| {
            let pixels = Pixels::rgba(1, 1, Medium::Inline(&[9, 9, 9, 255]));
            FrameEdit::new(id(1), pixels).base(frame(1)).encode(out);
            // Scroll up one row by copying through frame 2 and back into the root frame.
            Compose::new(id(1), frame(1), frame(2))
                .size(4, 3)
                .from(0, 1)
                .overwrite()
                .encode(out);
            Compose::new(id(1), frame(2), frame(1))
                .overwrite()
                .encode(out);
        });
        assert_eq!(
            model.take_replies(),
            [reply("i=1,r=2;OK"), reply("i=1;OK"), reply("i=1;OK")].concat()
        );
        let image = model.image(1).unwrap();
        let mut scrolled = pattern(4, 4, 0)[16..].to_vec();
        scrolled.extend_from_slice(&pattern(4, 4, 0)[48..]);
        assert_eq!(image.pixels(), scrolled);
        assert_eq!(image.version(), 2, "the root changed once");
        assert_clean(&model);
    }

    #[test]
    fn copies_blend_unless_told_to_overwrite() {
        let mut model = model();
        show(&mut model, 1, 1, 1, &[100, 0, 0, 255]);
        for (overwrite, expected) in [(false, [150, 0, 0, 255]), (true, [200, 0, 0, 128])] {
            feed(&mut model, |out| {
                let pixels = Pixels::rgba(1, 1, Medium::Inline(&[200, 0, 0, 128]));
                FrameEdit::new(id(1), pixels).edit(frame(2)).encode(out);
                let copy = Compose::new(id(1), frame(2), frame(1));
                if overwrite { copy.overwrite() } else { copy }.encode(out);
            });
            let image = model.image(1).unwrap();
            if overwrite {
                assert_eq!(image.pixels(), image.frame(2).unwrap());
            } else {
                assert_eq!(image.pixels(), expected);
            }
        }
    }

    #[test]
    fn copies_out_of_bounds_or_onto_themselves_are_refused() {
        let mut model = model();
        show(&mut model, 1, 4, 4, &pattern(4, 4, 0));
        let mut refused = |copy: Compose, error: &str| {
            feed(&mut model, |out| copy.encode(out));
            assert_eq!(model.take_replies(), reply(&format!("i=1;{error}")));
        };
        let within = |width, height| Compose::new(id(1), frame(1), frame(1)).size(width, height);
        let overlap = "EINVAL:source and destination rectangles overlap";
        refused(within(4, 3).from(0, 1), overlap);
        refused(within(2, 2).from(1, 1), overlap);
        refused(within(4, 2).from(0, 2).overwrite(), "OK");
        refused(
            within(4, 2).from(0, 3),
            "EINVAL:source rectangle out of bounds",
        );
        refused(
            within(2, 2).to(3, 0),
            "EINVAL:destination rectangle out of bounds",
        );
        refused(
            Compose::new(id(1), frame(1), frame(2)),
            "ENOENT:no such destination frame",
        );
        refused(
            Compose::new(id(1), frame(2), frame(1)),
            "ENOENT:no such source frame",
        );
        assert_clean(&model);
    }

    #[test]
    fn in_rgba_of_rgb_images_are_reported() {
        let mut model = model();
        feed(&mut model, |out| {
            Transmit::new(id(1), Pixels::rgb(1, 1, Medium::Inline(&[1, 2, 3]))).encode(out);
        });
        edit(&mut model, 1, 1, 1, (0, 0), &[4, 5, 6, 7]);
        assert_eq!(rules(&model), [Rule::RgbaEditOfRgbImage { id: 1 }]);
        feed(&mut model, |out| {
            let pixels = Pixels::rgb(1, 1, Medium::Inline(&[8, 9, 10]));
            FrameEdit::root(id(1), pixels, 0, 0).encode(out);
        });
        assert_eq!(model.image(1).unwrap().pixels(), [8, 9, 10, 255]);
        assert_eq!(model.violations().len(), 1);
    }

    #[test]
    fn inside_synchronized_updates_are_reported() {
        let mut model = model();
        show(&mut model, 1, 1, 1, &pattern(1, 1, 0));
        model.feed(b"\x1b[?2026h");
        edit(&mut model, 1, 1, 1, (0, 0), &pattern(1, 1, 5));
        assert_eq!(rules(&model), [Rule::FrameEditInSynchronizedUpdate]);
        // Editing a hidden frame is allowed; copying it onto the displayed root frame is not.
        feed(&mut model, |out| {
            let pixels = Pixels::rgba(1, 1, Medium::Inline(&[1, 2, 3, 255]));
            FrameEdit::new(id(1), pixels).encode(out);
        });
        assert_eq!(model.violations().len(), 1);
        feed(&mut model, |out| {
            Compose::new(id(1), frame(2), frame(1)).encode(out);
        });
        model.feed(b"\x1b[?2026l");
        assert_eq!(model.violations().len(), 2);
    }
}

mod deletion {
    use super::*;

    /// Images 1 to 3, each placed with placement ids 1 and 2 at different cells, and image 4
    /// stored without a placement.
    fn scene() -> Model {
        let mut model = model();
        for image in 1..=3 {
            let col = (image - 1) * 4;
            model.feed(format!("\x1b[1;{}H", col + 1).as_bytes());
            show(
                &mut model,
                image,
                4,
                4,
                &solid(4, 4, [byte(image), 0, 0, 255]),
            );
            model.feed(format!("\x1b[3;{}H", col + 1).as_bytes());
            feed(&mut model, |out| {
                let place = Place::new().id(pid(2)).keep_cursor().z_index(-1);
                Put::new(id(image), place).quiet(Quiet::Silent).encode(out);
            });
        }
        feed(&mut model, |out| {
            Transmit::new(id(4), Pixels::rgba(1, 1, Medium::Inline(&pattern(1, 1, 0))))
                .quiet(Quiet::Silent)
                .encode(out);
        });
        assert_clean(&model);
        model
    }

    fn delete(model: &mut Model, delete: Delete) {
        feed(model, |out| delete.encode(out));
    }

    /// Each image's id and placement ids.
    fn state(model: &Model) -> Vec<(u32, Vec<u32>)> {
        model
            .images()
            .iter()
            .map(|image| {
                let ids = image
                    .placements()
                    .iter()
                    .filter_map(Placement::id)
                    .collect();
                (image.id().unwrap(), ids)
            })
            .collect()
    }

    #[test]
    fn by_id() {
        let mut model = scene();
        delete(&mut model, Delete::image(id(1)));
        delete(&mut model, Delete::image(id(2)).free());
        delete(&mut model, Delete::placement(id(3), pid(2)).free());
        delete(&mut model, Delete::image(id(4)));
        assert_eq!(state(&model), [(1, vec![]), (3, vec![1]), (4, vec![])]);
        // Uppercase frees an image without placements.
        delete(&mut model, Delete::image(id(1)).free());
        delete(&mut model, Delete::image(id(4)).free());
        assert_eq!(state(&model), [(3, vec![1])]);
        assert_eq!(model.replies(), b"");
        assert_clean(&model);
    }

    #[test]
    fn a_placement_that_does_not_exist_frees_nothing() {
        let mut model = scene();
        delete(&mut model, Delete::placement(id(4), pid(9)).free());
        assert_eq!(state(&model).len(), 4);
    }

    #[test]
    fn of_unknown_images_are_reported() {
        let mut model = scene();
        delete(&mut model, Delete::image(id(9)).free());
        model.feed(b"\x1b_Ga=d,d=N,I=3\x1b\\");
        assert_eq!(
            rules(&model),
            [
                Rule::UnknownImage { key: 'i', value: 9 },
                Rule::UnknownImage { key: 'I', value: 3 }
            ]
        );
    }

    #[test]
    fn visible() {
        let mut model = scene();
        delete(&mut model, Delete::visible());
        assert_eq!(
            state(&model),
            [(1, vec![]), (2, vec![]), (3, vec![]), (4, vec![])]
        );
        let mut model = scene();
        // Frees the images it emptied, not the one that had no placement.
        delete(&mut model, Delete::visible().free());
        assert_eq!(state(&model), [(4, vec![])]);
    }

    #[test]
    fn by_range() {
        let mut model = scene();
        delete(&mut model, Delete::range(id(2), id(4)));
        assert_eq!(
            state(&model),
            [(1, vec![1, 2]), (2, vec![]), (3, vec![]), (4, vec![])]
        );
        delete(&mut model, Delete::range(id(2), id(4)).free());
        assert_eq!(state(&model), [(1, vec![1, 2])]);
    }

    #[test]
    fn by_cell_column_row_and_z() {
        let mut model = scene();
        // Image 2's first placement covers cell (4, 0).
        delete(&mut model, Delete::cell(4, 0));
        assert_eq!(state(&model)[1], (2, vec![2]));
        // Image 1's second placement is at z = -1.
        delete(&mut model, Delete::cell_at_z(0, 2, 0));
        assert_eq!(state(&model)[0], (1, vec![1, 2]));
        delete(&mut model, Delete::cell_at_z(0, 2, -1));
        assert_eq!(state(&model)[0], (1, vec![1]));
        delete(&mut model, Delete::column(8));
        assert_eq!(state(&model)[2], (3, vec![]));
        delete(&mut model, Delete::row(0).free());
        assert_eq!(state(&model), [(2, vec![2]), (3, vec![]), (4, vec![])]);
        delete(&mut model, Delete::z_index(-1).free());
        assert_eq!(state(&model), [(3, vec![]), (4, vec![])]);
    }

    #[test]
    fn at_the_cursor() {
        let mut model = scene();
        model.feed(b"\x1b[3;5H");
        delete(&mut model, Delete::at_cursor());
        assert_eq!(state(&model)[1], (2, vec![1]));
    }

    #[test]
    fn leave_virtual_placements_to_deletion_by_id() {
        let mut model = model();
        feed(&mut model, |out| {
            Transmit::new(id(1), Pixels::rgba(1, 1, Medium::Inline(&pattern(1, 1, 0))))
                .display(Place::new().id(pid(1)).virtual_placement())
                .encode(out);
        });
        for target in [
            Delete::visible().free(),
            Delete::cell(0, 0).free(),
            Delete::z_index(0),
        ] {
            delete(&mut model, target);
        }
        assert_eq!(model.image(1).unwrap().placements().len(), 1);
        delete(&mut model, Delete::image(id(1)).free());
        assert_eq!(model.images(), []);
    }

    #[test]
    fn of_frames_is_not_modeled() {
        let mut model = scene();
        delete(&mut model, Delete::frames(id(1)));
        assert!(matches!(rules(&model)[..], [Rule::Unsupported { .. }]));
    }
}

mod screens {
    use super::*;

    #[test]
    fn clearing_frees_images_without_placements() {
        let mut model = model();
        show(&mut model, 1, 4, 4, &pattern(4, 4, 0));
        feed(&mut model, |out| {
            Transmit::new(id(2), Pixels::rgba(1, 1, Medium::Inline(&pattern(1, 1, 0)))).encode(out);
            Transmit::new(id(3), Pixels::rgba(1, 1, Medium::Inline(&pattern(1, 1, 0))))
                .display(Place::new().id(pid(1)).virtual_placement())
                .encode(out);
        });
        model.feed(b"\x1b[2J");
        let ids: Vec<Option<u32>> = model.images().iter().map(Image::id).collect();
        assert_eq!(ids, [Some(3)]);
        assert_eq!(rules(&model), [Rule::ClearedUnplacedImages { count: 1 }]);
        assert_eq!(model.violations()[0].context, "CSI 2 J");
    }

    #[test]
    fn clearing_spares_placements_above_the_screen() {
        let mut model = model();
        show(&mut model, 1, 4, 4, &pattern(4, 4, 0));
        model.feed(&b"\n".repeat(10));
        model.feed(b"\x1b[2J");
        assert_eq!(model.image(1).unwrap().placements().len(), 1);
        assert_clean(&model);
    }

    #[test]
    fn the_alternate_screen_has_its_own_images_and_saves_the_cursor() {
        let mut model = model();
        model.feed(b"\x1b[3;4H");
        show(&mut model, 1, 4, 4, &pattern(4, 4, 0));
        model.feed(b"\x1b[?1049h");
        assert!(model.is_alternate_screen());
        assert_eq!(model.images(), []);
        assert_eq!(model.cursor(), (3, 2));
        model.feed(b"\x1b[5;5H");
        show(&mut model, 2, 4, 4, &pattern(4, 4, 0));
        model.feed(b"\x1b[?1049l");
        assert!(!model.is_alternate_screen());
        assert_eq!(model.cursor(), (3, 2));
        assert_eq!(model.images().len(), 1);
        assert!(model.image(1).is_some());
        // Entering again clears it.
        model.feed(b"\x1b[?1049h");
        assert_eq!(model.images(), []);
        assert_clean(&model);
    }

    #[test]
    fn synchronized_updates_show_the_old_picture_until_they_end() {
        let mut model = model();
        show(&mut model, 1, 4, 4, &solid(4, 4, [1, 0, 0, 255]));
        model.feed(b"\x1b[?2026h");
        assert!(model.is_synchronized());
        show(&mut model, 1, 4, 4, &solid(4, 4, [2, 0, 0, 255]));
        show(&mut model, 2, 4, 4, &solid(4, 4, [3, 0, 0, 255]));
        assert_eq!(draw(&model, 0, 0, 1, 1).pixel(0, 0), [1, 0, 0, 255]);
        // The state is current; only the picture waits.
        assert_eq!(model.images().len(), 2);
        model.feed(b"\x1b[?2026l");
        assert_eq!(draw(&model, 0, 0, 1, 1).pixel(0, 0), [3, 0, 0, 255]);
        assert_clean(&model);
    }
}

mod text {
    use super::*;

    fn line(model: &Model, row: u16) -> String {
        (0..model.geometry().cols)
            .map(|col| model.screen().grid.cell(col, row).ch)
            .collect::<String>()
            .trim_end()
            .to_owned()
    }

    #[test]
    fn wraps_scrolls_and_moves() {
        let mut model = model();
        model.feed(b"\x1b[10;18Habcd");
        assert_eq!(line(&model, 8), "                 abc");
        assert_eq!(line(&model, 9), "d");
        assert_eq!(model.cursor(), (1, 9));
        model.feed(b"\r\tx\x08y\x1b[2Az\x1b[Gq\x1b[5d");
        assert_eq!(line(&model, 7), "q        z");
        assert_eq!(line(&model, 9), "d       y");
        assert_eq!(model.cursor(), (1, 4));
        model.feed(b"\x1b7\x1b[H\x1b8");
        assert_eq!(model.cursor(), (1, 4));
    }

    #[test]
    fn without_autowrap_the_last_column_is_overwritten() {
        let mut model = model();
        model.feed(b"\x1b[?7l\x1b[1;19Habc");
        assert_eq!(line(&model, 0), "                  ac");
        assert_eq!(model.cursor(), (19, 0));
    }

    #[test]
    fn erases() {
        let mut model = model();
        model.feed(b"abcdef\x1b[1;3H\x1b[K");
        assert_eq!(line(&model, 0), "ab");
        model.feed(b"\x1b[1K");
        assert_eq!(line(&model, 0), "");
        model.feed(b"\x1b[2;1Hxyz\x1b[3;1Huvw\x1b[2;2H\x1b[J");
        assert_eq!(
            (line(&model, 1), line(&model, 2)),
            ("x".to_owned(), String::new())
        );
        model.feed(b"\x1b[1J");
        assert_eq!(line(&model, 1), "");
    }

    fn virtual_image(
        model: &mut Model,
        image: u32,
        placement: u32,
        rgba: &[u8],
        size: (u32, u32),
        cells: (u32, u32),
    ) {
        feed(model, |out| {
            Transmit::new(
                id(image),
                Pixels::rgba(size.0, size.1, Medium::Inline(rgba)),
            )
            .display(
                Place::new()
                    .id(pid(placement))
                    .virtual_placement()
                    .cells(cells.0, cells.1),
            )
            .quiet(Quiet::Silent)
            .encode(out);
        });
    }

    #[test]
    fn placeholders_show_virtual_placements() {
        let mut model = model();
        let rgba = pattern(8, 8, 3);
        virtual_image(&mut model, 0x0102_0304, 1, &rgba, (8, 8), (2, 2));
        assert_eq!(model.cursor(), (0, 0));
        let writer = Writer::new(id(0x0102_0304), 2, 2).unwrap();
        let mut text = b"\x1b[3;5H".to_vec();
        writer.write_row(0, &mut text);
        text.extend_from_slice(b"\x1b[4;5H");
        writer.write_row(1, &mut text);
        model.feed(&text);
        assert_eq!(draw(&model, 4, 2, 2, 2).pixels(), rgba);
        // Virtual placements don't move the cursor and aren't anchored to a cell.
        let placement = &model.image(0x0102_0304).unwrap().placements()[0];
        assert_eq!(
            (placement.anchor(), placement.cells()),
            (Anchor::Virtual, (2, 2))
        );
        assert_clean(&model);
    }

    #[test]
    fn placeholders_fit_the_image_keeping_its_aspect_ratio() {
        let mut model = model();
        let rgba = solid(4, 2, [5, 5, 5, 255]);
        virtual_image(&mut model, 7, 1, &rgba, (4, 2), (2, 2));
        let writer = Writer::new(id(7), 2, 2).unwrap();
        let mut text = Vec::new();
        writer.write_rows(b"\r\n", &mut text);
        model.feed(&text);
        // 4×2 pixels fitted into 8×8 at twice the size: 8×4, centered, rows 2 to 5.
        let canvas = draw(&model, 0, 0, 2, 2);
        assert_eq!(canvas.pixel(3, 1), [0; 4]);
        assert_eq!(canvas.pixel(3, 2), [5, 5, 5, 255]);
        assert_eq!(canvas.pixel(7, 5), [5, 5, 5, 255]);
        assert_eq!(canvas.pixel(7, 6), [0; 4]);
    }

    #[test]
    fn placeholders_draw_the_margins_of_a_fitted_image_as_kitty_does() {
        let mut model = model();
        let rgba = solid(5, 4, [5, 5, 5, 255]);
        virtual_image(&mut model, 7, 1, &rgba, (5, 4), (2, 2));
        let writer = Writer::new(id(7), 2, 2).unwrap();
        let mut text = Vec::new();
        writer.write_rows(b"\r\n", &mut text);
        model.feed(&text);
        // 5×4 pixels fitted into 8×8: 8×6.4, with 0.8 pixels above and below. kitty starts the
        // top row of cells at the whole pixels of its margin, none, and draws the image from
        // there; below, it draws nothing beyond the image.
        let canvas = draw(&model, 0, 0, 2, 2);
        assert_eq!(canvas.pixel(3, 0), [5, 5, 5, 255]);
        assert_eq!(canvas.pixel(3, 6), [5, 5, 5, 255]);
        assert_eq!(canvas.pixel(3, 7), [0; 4]);
    }

    #[test]
    fn placeholders_choose_the_placement_by_underline_color() {
        let mut model = model();
        virtual_image(
            &mut model,
            7,
            1,
            &solid(4, 4, [1, 1, 1, 255]),
            (4, 4),
            (1, 1),
        );
        // A second virtual placement of the same image, over two cells.
        feed(&mut model, |out| {
            let place = Place::new().id(pid(2)).virtual_placement().cells(2, 1);
            Put::new(id(7), place).quiet(Quiet::Silent).encode(out);
        });
        let mut text = Vec::new();
        Writer::new(id(7), 2, 1)
            .unwrap()
            .placement(pid(2))
            .unwrap()
            .write_row(0, &mut text);
        model.feed(&text);
        // Placement 2 stretches 4×4 into 8×4 keeping the aspect ratio: 4×4, centered.
        let canvas = draw(&model, 0, 0, 2, 1);
        assert_eq!(canvas.pixel(1, 0), [0; 4]);
        assert_eq!(canvas.pixel(2, 0), [1, 1, 1, 255]);
        assert_eq!(canvas.pixel(6, 0), [0; 4]);
    }

    #[test]
    fn erased_placeholders_hide_the_image() {
        let mut model = model();
        virtual_image(
            &mut model,
            7,
            1,
            &solid(4, 4, [1, 1, 1, 255]),
            (4, 4),
            (1, 1),
        );
        let mut text = Vec::new();
        Writer::new(id(7), 1, 1).unwrap().write_row(0, &mut text);
        model.feed(&text);
        assert_eq!(draw(&model, 0, 0, 1, 1).pixel(0, 0), [1, 1, 1, 255]);
        model.feed(b"\x1b[H\x1b[K");
        assert_eq!(draw(&model, 0, 0, 1, 1).pixel(0, 0), [0; 4]);
    }

    #[test]
    fn placeholders_of_unknown_images_show_nothing() {
        let mut model = model();
        let mut text = Vec::new();
        Writer::new(id(7), 3, 1).unwrap().write_row(0, &mut text);
        model.feed(&text);
        assert_eq!(draw(&model, 0, 0, 3, 1).pixels(), vec![0; 12 * 4 * 4]);
    }
}

mod streams {
    use super::*;

    #[test]
    fn fences_are_answered_in_order() {
        let mut model = model();
        model.feed(b"\x1b[3;7H");
        feed(&mut model, |out| {
            Transmit::new(id(1), Pixels::rgba(1, 1, Medium::Inline(&pattern(1, 1, 0)))).encode(out);
        });
        model.feed(b"\x1b[c\x1b[5n\x1b[6n\x1b[?6n");
        assert_eq!(
            model.take_replies(),
            [&reply("i=1;OK")[..], b"\x1b[?62c\x1b[0n\x1b[3;7R\x1b[?3;7R"].concat()
        );
    }

    #[test]
    fn malformed_commands_are_dropped() {
        let mut model = model();
        model.feed(b"\x1b_Ga=t,i=1,s=1,v=1,k=2;AAAA/w==\x1b\\\x1b_Ga=t,i=1,s=1,v=1;AA*A\x1b\\");
        assert_eq!(model.images(), []);
        assert_eq!(model.replies(), b"");
        let reasons: Vec<String> = model.violations().iter().map(ToString::to_string).collect();
        assert_eq!(
            reasons,
            [
                "graphics command 1 (a=t,i=1,s=1,v=1,k=2): malformed graphics command \
                 (unknown key 'k')",
                "graphics command 2 (a=t,i=1,s=1,v=1): malformed graphics command \
                 (invalid base64 character '*' at offset 2 in payload)",
            ]
        );
    }

    #[test]
    fn oversized_escape_sequences_are_reported_and_executed() {
        let mut model = model();
        let rgba = pattern(40, 30, 1);
        let mut payload = Vec::new();
        crate::base64::encode(&rgba, &mut payload);
        model.feed(b"\x1b_Ga=t,i=1,s=40,v=30;");
        model.feed(&payload);
        model.feed(b"\x1b\\");
        assert_eq!(rules(&model), [Rule::Oversized { len: 6400 }]);
        assert_eq!(model.take_replies(), reply("i=1;OK"));
    }

    #[test]
    fn canceled_sequences_are_reported() {
        let mut model = model();
        model.feed(b"\x1b_Ga=t,i=1\x18\x1b\\");
        assert_eq!(rules(&model), [Rule::Unparsable { sequences: 1 }]);
        assert_eq!(model.violations()[0].context, "the byte stream");
    }

    #[test]
    fn other_application_commands_are_ignored() {
        let mut model = model();
        model.feed(b"\x1b_tgk\x1b\\\x1b]8;;x\x1b\\\x1bP+q\x1b\\");
        assert_clean(&model);
        assert_eq!(model.replies(), b"");
    }

    #[test]
    fn a_session_as_tgk_writes_it_is_clean() {
        let mut model = model();
        let name = |frame: u32| format!("/tgk{frame}");
        let mut out = b"\x1b[?1049h\x1b[?25l".to_vec();
        for frame in 0..3 {
            let rgba = solid(16, 8, [byte(frame), 0, 0, 255]);
            let object = name(frame);
            model.media_mut().create_shared_memory(object.clone(), rgba);
            out.extend_from_slice(b"\x1b[?2026h\x1b[2;2H");
            let shm = Medium::SharedMemory {
                name: &object,
                size: 16 * 8 * 4,
            };
            Transmit::new(id(0x5a00_0001), Pixels::rgba(16, 8, shm))
                .display(Place::new().id(PlacementId::ONE).keep_cursor().cells(4, 2))
                .transient()
                .quiet(Quiet::ErrorsOnly)
                .encode(&mut out);
            out.extend_from_slice(b"\x1b[?2026l\x1b[c");
        }
        let patch = solid(4, 4, [9, 9, 9, 255]);
        FrameEdit::root(
            id(0x5a00_0001),
            Pixels::rgba(4, 4, Medium::Inline(&patch)),
            4,
            0,
        )
        .quiet(Quiet::ErrorsOnly)
        .encode(&mut out);
        Delete::image(id(0x5a00_0001))
            .free()
            .quiet(Quiet::Silent)
            .encode(&mut out);
        out.extend_from_slice(b"\x1b[?25h\x1b[?1049l\x1b[5n");
        // Fed in uneven pieces, as a terminal reads them.
        for piece in out.chunks(37) {
            model.feed(piece);
        }
        assert_clean(&model);
        assert_eq!(model.replies(), b"\x1b[?62c\x1b[?62c\x1b[?62c\x1b[0n");
        assert!(!model.is_alternate_screen());
        assert_eq!(model.images(), []);
    }
}

mod passthrough {
    use super::*;
    use crate::sequence::{self, Framing};

    #[test]
    fn wrapped_commands_reach_the_terminal() {
        let mut model = model();
        let rgba = pattern(8, 4, 3);
        let writer = Writer::new(id(0x5a00_0002), 2, 1).unwrap();
        feed(&mut model, |out| {
            Transmit::new(id(0x5a00_0002), Pixels::rgba(8, 4, Medium::Inline(&rgba)))
                .display(
                    Place::new()
                        .id(PlacementId::ONE)
                        .virtual_placement()
                        .cells(2, 1),
                )
                .quiet(Quiet::ErrorsOnly)
                .framing(Framing::Tmux)
                .encode(out);
            Framing::Tmux.write(out, sequence::query_device_attributes);
            // The placeholder text goes as any text does: tmux draws it.
            sequence::cursor_to(out, 3, 2);
            writer.write_row(0, out);
        });
        assert_clean(&model);
        assert_eq!(model.replies(), b"\x1b[?62c");
        assert_eq!(draw(&model, 3, 2, 2, 1).pixels(), rgba);
    }

    #[test]
    fn chunked_data_arrives_whole() {
        let mut model = model();
        let rgba = pattern(40, 40, 7);
        feed(&mut model, |out| {
            sequence::cursor_to(out, 0, 0);
            Transmit::new(id(4), Pixels::rgba(40, 40, Medium::Inline(&rgba)))
                .display(Place::new().id(PlacementId::ONE).keep_cursor())
                .framing(Framing::Tmux)
                .encode(out);
        });
        assert_clean(&model);
        assert_eq!(model.take_replies(), reply("i=4,p=1;OK"));
        assert_eq!(draw(&model, 0, 0, 10, 10).pixels(), rgba);
    }

    #[test]
    fn sequences_split_across_wrappers_are_reported() {
        let mut model = model();
        model.feed(b"\x1bPtmux;\x1b\x1b_Ga=d,d=I,\x1b\\\x1bPtmux;i=1\x1b\x1b\\\x1b\\");
        assert_eq!(rules(&model)[0], Rule::SplitPassthrough);
    }

    #[test]
    fn behind_tmux_only_wrapped_graphics_reach_the_terminal() {
        let mut model = model().behind_tmux();
        let rgba = pattern(8, 4, 3);
        // Before the first DA1 query, a probe cannot know it is inside tmux, so unwrapped queries
        // and test commands are allowed and ignored by tmux.
        model.feed(b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\");
        model.feed(b"\x1b_Gi=32,s=1,v=1,a=t,f=24;AAAA\x1b\\");
        assert_clean(&model);
        assert_eq!(model.replies(), b"");
        model.feed(b"\x1b[c");
        // After DA1, unwrapped graphics commands are flagged and dropped.
        feed(&mut model, |out| {
            Transmit::new(id(4), Pixels::rgba(8, 4, Medium::Inline(&rgba))).encode(out);
        });
        assert_eq!(rules(&model), [Rule::Unwrapped]);
        assert_eq!(model.images(), []);
        // Wrapped, it arrives.
        feed(&mut model, |out| {
            Transmit::new(id(4), Pixels::rgba(8, 4, Medium::Inline(&rgba)))
                .framing(Framing::Tmux)
                .encode(out);
        });
        assert_eq!(model.images().len(), 1);
        assert_eq!(rules(&model), [Rule::Unwrapped]);
    }

    #[test]
    fn other_device_control_strings_are_ignored() {
        let mut model = model();
        model.feed(b"\x1bP1$r0m\x1b\\\x1bP>|x\x1b\\");
        assert_clean(&model);
        assert_eq!(model.replies(), b"");
    }
}
