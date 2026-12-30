# tgk-term

Manage interactive terminal sessions on macOS and Linux for [Terminal Graphics Kit](https://github.com/terminal-graphics/tgk). It handles raw mode and cleanup on exit, capability probing, input decoding, and buffered output.

Most apps should depend on [`tgk`](https://docs.rs/tgk) instead, which re-exports this crate as `tgk::term`.

- **Cargo features:** `harness` (off by default) enables a pseudo-terminal test harness (`tgk_term::harness`) for interactive tests.
- [API documentation](https://docs.rs/tgk-term)
- [Repository](https://github.com/terminal-graphics/tgk)

## License

[MIT](https://github.com/terminal-graphics/tgk/blob/main/LICENSE)
