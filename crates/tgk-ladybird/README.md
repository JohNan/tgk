# tgk-ladybird

Render web pages, charts, SVG, and images in a separate Ladybird browser process for [Terminal Graphics Kit](https://github.com/terminal-graphics/tgk) on macOS and Linux.

Most apps should depend on [`tgk`](https://docs.rs/tgk) instead, which re-exports this crate as `tgk::ladybird` (enabled by default via the `ladybird` feature).

[Installing `tg`](https://github.com/terminal-graphics/tgk#installing-tg) provides the Ladybird runtime. Any app using this crate finds an installed `tg` on `PATH` automatically. Keep `tg` and your `tgk` crates in step; on a version mismatch, the error names which side to update.

- [API documentation](https://docs.rs/tgk-ladybird)
- [Repository](https://github.com/terminal-graphics/tgk)

## License

[MIT](https://github.com/terminal-graphics/tgk/blob/main/LICENSE)
