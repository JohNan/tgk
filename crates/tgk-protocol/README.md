# tgk-protocol

Encode and parse Terminal Graphics Protocol commands, Unicode placeholders, and terminal replies for [Terminal Graphics Kit](https://github.com/terminal-graphics/tgk).

Most apps should depend on [`tgk`](https://docs.rs/tgk) instead, which re-exports this crate as `tgk::protocol`.

- **Cargo features:** `model` (off by default) enables an in-memory terminal model (`tgk_protocol::model`) for tests.
- [API documentation](https://docs.rs/tgk-protocol)
- [Repository](https://github.com/terminal-graphics/tgk)

## License

[MIT](https://github.com/terminal-graphics/tgk/blob/main/LICENSE)
