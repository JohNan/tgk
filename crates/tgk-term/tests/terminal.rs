//! Integration tests for [`Terminal`] over a scripted pseudo-terminal: probing, orderly and
//! emergency restoration, signals, resizes, and input delivery.

use std::os::unix::process::ExitStatusExt;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use rustix::process::Signal;
use rustix::termios::{LocalModes, Termios};
use tgk_term::harness::{Harness, Link, Outcome, Profile, Session, find};
use tgk_term::{
    Batch, BatchId, Key, Mode, Modifiers, Options, Signal as TermSignal, TermEvent, Terminal,
    TtySource,
};

const TIMEOUT: Duration = Duration::from_secs(20);

/// What a child writes once its terminal is set up, so the test knows when to act.
const READY: &[u8] = b"<ready>";

fn text(output: &[u8]) -> String {
    String::from_utf8_lossy(output).replace("\r\n", "\n")
}

/// Waits for the child to end, and returns how it did and its output as text.
fn finish(session: Session) -> (Outcome, String) {
    let outcome = session.wait(TIMEOUT).expect("the child ends");
    let output = text(&outcome.output);
    (outcome, output)
}

/// The capabilities a terminal session finds in the terminal `harness` plays, as JSON.
fn probed(harness: Harness) -> String {
    let session = harness
        .run(|| {
            let (terminal, _received) = open();
            let json = terminal.capabilities().to_json().to_string();
            terminal.close().expect("the terminal closes");
            println!("{json}");
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    output
}

/// Opens the terminal with its events going to a channel.
fn open() -> (Terminal, Receiver<TermEvent>) {
    let (events, received) = mpsc::channel();
    let terminal = Terminal::open(Options::default(), events).expect("the terminal opens");
    (terminal, received)
}

/// Writes `bytes` and waits until the writer reports them written.
fn write_and_wait(terminal: &mut Terminal, received: &Receiver<TermEvent>, bytes: &[u8]) {
    let id = terminal
        .submit(Batch::from(bytes.to_vec()))
        .expect("the writer takes it");
    wait_written(received, id);
}

fn wait_written(received: &Receiver<TermEvent>, id: BatchId) {
    loop {
        match received.recv_timeout(TIMEOUT) {
            Ok(TermEvent::Written(written)) if written >= id => return,
            Ok(_) => {}
            Err(error) => panic!("no Written event: {error}"),
        }
    }
}

/// Whether the terminal is back in its normal, line-editing mode.
fn restored(termios: &Termios) -> bool {
    termios
        .local_modes
        .contains(LocalModes::ICANON | LocalModes::ECHO | LocalModes::ISIG)
}

#[test]
fn probes_a_scripted_ghostty() {
    let output = probed(Harness::new(Profile::ghostty()).size(100, 30));
    for part in [
        r#""identity":{"name":"ghostty","version":"1.4.0"}"#,
        r#""device_attributes":[62,22,52]"#,
        r#""shared_memory":{"status":"works","detail":null}"#,
        r#""temporary_file":{"status":"works","detail":null}"#,
        r#""file":{"status":"works","detail":null}"#,
        r#""inline":{"status":"works","detail":null}"#,
        r#""updates":{"png":true,"edits":true,"png_edits":true,"copies":true}"#,
        r#""feature_queries":[]"#,
        r#"{"mode":2033,"name":"visibility reports","state":"reset"}"#,
        r#""keyboard":{"supported_flags":31,"current_flags":0}"#,
        r#""window":{"cols":100,"rows":30,"pixels":{"width_px":1600,"height_px":1020}}"#,
        r#""cell":{"width_px":16,"height_px":34}"#,
        r#""text_area":{"width_px":1600,"height_px":1020}"#,
        r#""device_pixel_ratio":2"#,
        r##""colors":{"foreground":"#ffffff","background":"#282c34","content_scheme":"dark","reported_scheme":"light"}"##,
        r#""term":"xterm-ghostty""#,
        r#""complete":true"#,
        r#""tty":"standard stream""#,
    ] {
        assert!(output.contains(part), "{part} not in {output}");
    }
}

#[test]
fn probes_a_remote_kitty_and_cleans_up_after_it() {
    let output = probed(Harness::new(Profile::kitty().over_ssh()));
    for part in [
        r#""identity":{"name":"kitty","version":"0.51.1"}"#,
        r#""device_attributes":[62,52]"#,
        r#""local":false"#,
        r#""shared_memory":{"status":"fails","detail":"EBADF: Failed to read image file"}"#,
        r#""inline":{"status":"works","detail":null}"#,
        r#"{"action":"T","keys":{"f":"100","N":"1","U":"1"}},{"action":"f","keys":{"r":"1","X":"1"}}"#,
        r#"{"mode":2033,"name":"visibility reports","state":"reset"}"#,
        r#""ssh":true"#,
    ] {
        assert!(output.contains(part), "{part} not in {output}");
    }
}

#[test]
fn probes_a_terminal_without_image_updates() {
    let output = probed(Harness::new(Profile::iterm2().over_ssh()));
    for part in [
        r#""updates":{"png":true,"edits":false,"png_edits":false,"copies":false}"#,
        r#""feature_queries":[{"action":"T","keys":{"f":"100","N":"1","U":"1"}}]"#,
    ] {
        assert!(output.contains(part), "{part} not in {output}");
    }
}

#[test]
fn a_distant_terminal_is_waited_for() {
    let link = Link {
        bytes_per_second: 1_000_000,
        latency: Duration::from_millis(700),
    };
    let output = probed(Harness::new(Profile::ghostty().over_ssh()).link(link));
    assert!(output.contains(r#""complete":true"#), "{output}");
}

#[test]
fn probes_a_terminal_without_graphics() {
    let session = Harness::new(Profile::no_graphics())
        .run(|| {
            let (terminal, _received) = open();
            let report = terminal.capabilities().to_string();
            terminal.close().expect("the terminal closes");
            print!("{report}");
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    for line in [
        "Terminal          unknown (no XTVERSION reply)\n",
        "Graphics          Terminal Graphics Protocol not supported\n",
        "Keyboard          legacy encoding only\n",
        "Session           TERM=xterm-256color, remote or sandboxed",
    ] {
        assert!(output.contains(line), "{line:?} not in {output}");
    }
    assert!(!output.contains("did not respond in time"), "{output}");
}

#[test]
fn a_panic_restores_the_terminal() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let (mut terminal, received) = open();
            let mut last = None;
            for mode in [
                Mode::AlternateScreen,
                Mode::KEYBOARD,
                Mode::HiddenCursor,
                Mode::Mouse { pixels: true },
                Mode::BracketedPaste,
            ] {
                last = Some(terminal.enter(mode).expect("the mode is entered"));
            }
            wait_written(&received, last.expect("a mode"));
            panic!("a deliberate panic");
        })
        .expect("the session starts");
    let outcome = session.wait(TIMEOUT).expect("the child ends");
    let output = outcome.output;
    assert_eq!(outcome.status.code(), Some(101), "{}", text(&output));
    let entered =
        b"\x1b[?1049h\x1b[>27u\x1b[?25l\x1b[?1003h\x1b[?1006h\x1b[?1016h\x1b[?2004h".as_slice();
    let restore = b"\x18\x1b\\\x1b[?2026l\x1b[?2004l\x1b[?1016l\x1b[?1006l\x1b[?1003l\x1b[?25h\
                    \x1b[<u\x1b[?1049l"
        .as_slice();
    let entered_at = find(&output, entered).expect("the modes were entered");
    let restored_at = find(&output, restore).expect("every mode was undone");
    let message_at = find(&output, b"a deliberate panic").expect("the panic message");
    assert!(
        entered_at < restored_at && restored_at < message_at,
        "{}",
        text(&output)
    );
    // Undone exactly once: the drop during unwinding must not write again.
    let after = &output[restored_at + restore.len()..];
    assert_eq!(find(after, b"\x1b[?1049l"), None, "{}", text(&output));
    assert!(restored(&outcome.termios), "raw mode is left");
}

#[test]
fn closing_undoes_the_modes_and_drains_replies() {
    let session = Harness::new(Profile::kitty())
        .run(|| {
            let (mut terminal, _received) = open();
            terminal.enter(Mode::HiddenCursor).expect("entered");
            terminal.enter(Mode::FocusReports).expect("entered");
            terminal.close().expect("the terminal closes");
            print!("<closed>");
        })
        .expect("the session starts");
    let outcome = session.wait(TIMEOUT).expect("the child ends");
    let output = outcome.output;
    assert!(outcome.status.success(), "{}", text(&output));
    let close = b"\x1b[?1004l\x1b[?25h\x1b[5n<closed>".as_slice();
    assert!(find(&output, close).is_some(), "{}", text(&output));
    assert!(restored(&outcome.termios));
}

#[test]
fn suspending_hands_the_terminal_back_and_resumes() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let (mut terminal, received) = open();
            terminal.enter(Mode::AlternateScreen).expect("entered");
            terminal.enter(Mode::HiddenCursor).expect("entered");
            // The harness's process group has no job-control shell above it, so the stop is
            // ignored and the terminal resumes at once, as a continued one does.
            terminal.suspend().expect("suspended and resumed");
            write_and_wait(&mut terminal, &received, b"<resumed>");
            // While suspended the terminal was cooked; now it is raw again.
            let raw = rustix::termios::tcgetattr(rustix::stdio::stdin()).expect("termios");
            print!("{}", if restored(&raw) { "<cooked>" } else { "<raw>" });
            let size = terminal.window_size().expect("the window size");
            print!("<{}×{}>", size.grid.cols, size.grid.rows);
            // A full queue hands batches back instead of waiting.
            let mut full = 0;
            while full < 64 {
                match terminal.try_submit(Batch::from(b"".to_vec())) {
                    Ok(_) => full += 1,
                    Err(tgk_term::TrySubmitError::Full(_)) => break,
                    Err(other) => panic!("{other}"),
                }
            }
            terminal.close().expect("the terminal closes");
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    // Entered, undone with the drain query, entered again in the same order, and undone at
    // the end.
    let suspend = "\x1b[?1049h\x1b[?25l\x1b[?25h\x1b[?1049l\x1b[5n\x1b[?1049h\x1b[?25l<resumed>";
    assert!(output.contains(suspend), "{output:?}");
    // What the closure printed comes last, when the process exits and flushes it.
    assert!(
        output.ends_with("\x1b[?25h\x1b[?1049l\x1b[5n<raw><80×24>"),
        "{output:?}"
    );
    assert!(restored(&outcome.termios));
}

#[test]
fn a_termination_signal_is_an_event() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let (mut terminal, received) = open();
            write_and_wait(&mut terminal, &received, READY);
            let signal = loop {
                match received.recv_timeout(TIMEOUT) {
                    Ok(TermEvent::Signal(signal)) => break signal,
                    Ok(_) => {}
                    Err(error) => panic!("no signal: {error}"),
                }
            };
            terminal.close().expect("the terminal closes");
            print!("<got {signal}>");
        })
        .expect("the session starts");
    assert!(session.wait_for(READY, TIMEOUT));
    session.signal(Signal::TERM).expect("the child is alive");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert!(output.contains("<got SIGTERM>"), "{output}");
}

#[test]
fn a_second_termination_signal_restores_and_ends_the_process() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let (mut terminal, received) = open();
            terminal.enter(Mode::HiddenCursor).expect("entered");
            write_and_wait(&mut terminal, &received, READY);
            // Acknowledge the first signal, but never shut down.
            loop {
                if let Ok(TermEvent::Signal(TermSignal::Terminate)) = received.recv() {
                    write_and_wait(&mut terminal, &received, b"<first>");
                }
            }
        })
        .expect("the session starts");
    assert!(session.wait_for(READY, TIMEOUT));
    session.signal(Signal::TERM).expect("alive");
    assert!(session.wait_for(b"<first>", TIMEOUT));
    session.signal(Signal::TERM).expect("alive");
    let outcome = session.wait(TIMEOUT).expect("the child ends");
    assert_eq!(
        outcome.status.signal(),
        Some(15),
        "{}",
        text(&outcome.output)
    );
    assert!(find(&outcome.output, b"\x18\x1b\\\x1b[?2026l\x1b[?25h").is_some());
    assert!(restored(&outcome.termios));
}

#[test]
fn a_signal_nobody_receives_ends_the_process_at_once() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let (mut terminal, received) = open();
            // Nobody receives events from before the test can signal.
            drop(received);
            terminal
                .submit(Batch::from(READY.to_vec()))
                .expect("the writer takes it");
            loop {
                std::thread::park();
            }
        })
        .expect("the session starts");
    assert!(session.wait_for(READY, TIMEOUT));
    session.signal(Signal::HUP).expect("alive");
    let outcome = session.wait(TIMEOUT).expect("the child ends");
    assert_eq!(
        outcome.status.signal(),
        Some(1),
        "{}",
        text(&outcome.output)
    );
    assert!(restored(&outcome.termios));
}

#[test]
fn resizes_arrive_from_the_kernel_and_in_band() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let (mut terminal, received) = open();
            write_and_wait(&mut terminal, &received, READY);
            let mut sizes = Vec::new();
            while sizes.len() < 3 {
                match received.recv_timeout(TIMEOUT) {
                    Ok(TermEvent::Resize(size)) => {
                        sizes.push(format!(
                            "{}:{:?}",
                            size.grid,
                            size.pixels.map(|p| p.to_string())
                        ));
                        if sizes.len() == 1 {
                            // From now on, in-band reports: one arrives at once.
                            terminal.enter(Mode::InBandResize).expect("entered");
                        }
                    }
                    Ok(_) => {}
                    Err(error) => panic!("no resize: {error}"),
                }
            }
            // With in-band resize active, SIGWINCH must not emit duplicate resize events.
            let mut more = 0;
            while let Ok(event) = received.recv_timeout(Duration::from_millis(300)) {
                if matches!(event, TermEvent::Resize(_)) {
                    more += 1;
                }
            }
            terminal.close().expect("the terminal closes");
            print!("<{}; {more} more>", sizes.join(" "));
        })
        .expect("the session starts");
    assert!(session.wait_for(READY, TIMEOUT));
    // SIGWINCH and the kernel's size.
    session.resize(120, 40).expect("resized");
    assert!(
        session.wait_for(b"\x1b[?2048h", TIMEOUT),
        "{}",
        text(&session.output())
    );
    // An in-band report.
    session.resize(90, 20).expect("resized");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert!(
        output.contains(
            "<120×40:Some(\"1920×1360\") 120×40:Some(\"1920×1360\") \
             90×20:Some(\"1440×680\"); 0 more>"
        ),
        "{output}"
    );
}

#[test]
fn keys_arrive_as_events() {
    let session = Harness::new(Profile::ghostty())
        .run(|| {
            let (mut terminal, received) = open();
            terminal.enter(Mode::KEYBOARD).expect("entered");
            write_and_wait(&mut terminal, &received, READY);
            let key = loop {
                if let Ok(TermEvent::Key(key)) = received.recv_timeout(TIMEOUT) {
                    break key;
                }
            };
            terminal.close().expect("the terminal closes");
            print!("<{}+{}>", key.modifiers, key.key);
            assert_eq!(key.modifiers, Modifiers::CTRL);
            assert_eq!(key.key, Key::Char('a'));
        })
        .expect("the session starts");
    assert!(session.wait_for(READY, TIMEOUT));
    session.send(b"\x1b[97;5u").expect("typed");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert!(output.contains("<Ctrl+a>"), "{output}");
}

#[test]
fn a_terminal_that_is_not_the_controlling_one_still_works() {
    let session = Harness::new(Profile::ghostty())
        .controlling_terminal(false)
        .run(|| {
            let (terminal, _received) = open();
            let source = terminal.capabilities().probe.tty;
            let complete = terminal.capabilities().is_complete();
            terminal.close().expect("the terminal closes");
            assert_eq!(source, TtySource::Unattached);
            assert!(complete);
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
}

#[test]
fn only_one_terminal_opens_at_a_time() {
    let session = Harness::new(Profile::no_graphics())
        .run(|| {
            let (_terminal, _received) = open();
            let (events, _more) = mpsc::channel::<TermEvent>();
            let second = Terminal::open(Options::default(), events);
            assert!(matches!(second, Err(tgk_term::OpenError::AlreadyOpen)));
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
}

#[test]
fn programs_get_the_variables_given_them() {
    let session = Harness::new(Profile::no_graphics())
        .env("TGK_GIVEN", "given")
        .env("OTHER_GIVEN", "a b")
        .spawn(
            "/bin/sh",
            &["-c", "printf '<%s|%s>' \"$TGK_GIVEN\" \"$OTHER_GIVEN\""],
        )
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    assert!(output.contains("<given|a b>"), "{output}");
}

#[test]
fn a_slow_link_carries_output_at_its_rate_and_answers_late() {
    use std::io::Write as _;
    use std::time::Instant;
    use tgk_term::harness::Link;

    // 300 KB through a link of 1 MB/s with 50 ms of latency.
    let link = Link {
        bytes_per_second: 1_000_000,
        latency: Duration::from_millis(50),
    };
    let session = Harness::new(Profile::ghostty())
        .link(link)
        .run(|| {
            let (terminal, received) = open();
            // DA1 through the terminal's writer, which a fence would be, then the bulk.
            let started = Instant::now();
            let mut tty = std::fs::OpenOptions::new()
                .write(true)
                .open("/dev/tty")
                .expect("the terminal");
            tty.write_all(b"\x1b[c").expect("written");
            let answer = received
                .iter()
                .find(|event| matches!(event, TermEvent::Reply(_)))
                .expect("an answer");
            let answered = started.elapsed();
            tty.write_all(&vec![b'x'; 300_000]).expect("written");
            let written = started.elapsed();
            drop(answer);
            terminal.close().expect("closed");
            print!(
                "<answered {}><written {}>",
                answered.as_millis(),
                written.as_millis()
            );
        })
        .expect("the session starts");
    let (outcome, output) = finish(session);
    assert!(outcome.status.success(), "{output}");
    let number = |name: &str| -> u128 {
        let start = output.find(&format!("<{name} ")).expect(name) + name.len() + 2;
        output[start..start + output[start..].find('>').expect("its end")]
            .parse()
            .expect("a number")
    };
    // The answer took the latency; the bulk most of the 0.3 s the link needs for it, less what
    // the pseudo-terminal's buffer holds.
    assert!((50..1000).contains(&number("answered")), "{output:?}");
    assert!((200..2000).contains(&number("written")), "{output:?}");
}
