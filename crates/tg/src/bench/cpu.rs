//! Measures CPU time for the host terminal process (via `/proc` on Linux or `ps` elsewhere).
//!
//! Finds the terminal by walking parent PIDs until the first ancestor without a controlling tty
//! (inside tmux this resolves to the tmux server).

use std::fs;
use std::process::{Command, Stdio};
use std::time::Duration;

const MAX_DEPTH: usize = 32;
// Linux `/proc/<pid>/stat` ticks per second (`USER_HZ = 100` on supported targets).
const USER_HZ: u64 = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Process {
    pub(crate) pid: u32,
    pub(crate) name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Status {
    parent: u32,
    has_terminal: bool,
    name: String,
}

impl Process {
    pub(crate) fn terminal() -> Option<Self> {
        let mut current = status(std::process::id())?;
        if !current.has_terminal {
            return None;
        }
        for _ in 0..MAX_DEPTH {
            let pid = current.parent;
            if pid <= 1 {
                return None;
            }
            current = status(pid)?;
            if !current.has_terminal {
                return Some(Self {
                    pid,
                    name: current.name,
                });
            }
        }
        None
    }

    pub(crate) fn cpu_time(&self) -> Option<Duration> {
        if cfg!(target_os = "linux") {
            parse_proc_stat(&proc_stat(self.pid)?).map(|(_, time)| time)
        } else {
            parse_ps_time(&ps(self.pid, "time=")?)
        }
    }
}

fn status(pid: u32) -> Option<Status> {
    if cfg!(target_os = "linux") {
        parse_proc_stat(&proc_stat(pid)?).map(|(status, _)| status)
    } else {
        parse_ps_status(&ps(pid, "ppid=,tty=,comm=")?)
    }
}

fn proc_stat(pid: u32) -> Option<String> {
    fs::read_to_string(format!("/proc/{pid}/stat")).ok()
}

fn ps(pid: u32, format: &str) -> Option<String> {
    let output = Command::new("/bin/ps")
        .args(["-o", format, "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

// Parses `ppid tty comm` from `ps`; detached processes report `?` or `??`.
fn parse_ps_status(line: &str) -> Option<Status> {
    let (parent, rest) = line.trim_start().split_once(char::is_whitespace)?;
    let (tty, command) = rest.trim_start().split_once(char::is_whitespace)?;
    Some(Status {
        parent: parent.parse().ok()?,
        has_terminal: !matches!(tty, "?" | "??"),
        name: program_name(command.trim()),
    })
}

// Parses `ps` elapsed CPU time (`[[days-]hours:]minutes:seconds[.frac]`).
fn parse_ps_time(text: &str) -> Option<Duration> {
    let (days, clock) = match text.split_once('-') {
        Some((days, clock)) => (days.parse::<u64>().ok()?, clock),
        None => (0, text),
    };
    let fields: Vec<&str> = clock.rsplit(':').collect();
    let (seconds, larger) = fields.split_first()?;
    if larger.len() > 2 {
        return None;
    }
    let seconds = seconds.parse::<f64>().ok()?;
    let mut whole = 0_u64;
    for (field, unit) in larger.iter().zip([60, 3600]) {
        whole += field.parse::<u64>().ok()? * unit;
    }
    let whole = Duration::from_secs(whole + days * 86_400);
    Some(whole + Duration::try_from_secs_f64(seconds).ok()?)
}

fn parse_proc_stat(text: &str) -> Option<(Status, Duration)> {
    // Process names are wrapped in parentheses and may contain spaces or nested parentheses.
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let name = text.get(open + 1..close)?.to_owned();
    let fields: Vec<&str> = text.get(close + 1..)?.split_whitespace().collect();
    // Fields after `(comm)`: state(0), ppid(1), pgrp(2), session(3), tty_nr(4), ..., utime(11), stime(12).
    let number = |index: usize| fields.get(index)?.parse::<u64>().ok();
    let status = Status {
        parent: u32::try_from(number(1)?).ok()?,
        has_terminal: fields.get(4)?.parse::<i64>().ok()? != 0,
        name,
    };
    let ticks = number(11)? + number(12)?;
    let time = Duration::from_secs(ticks / USER_HZ)
        + Duration::from_nanos(ticks % USER_HZ * (1_000_000_000 / USER_HZ));
    Some((status, time))
}

// Strip path prefix and leading `-` from login shells.
fn program_name(command: &str) -> String {
    let command = command.strip_prefix('-').unwrap_or(command);
    command.rsplit('/').next().unwrap_or(command).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps_statuses() {
        assert_eq!(
            parse_ps_status(" 7907 ??       /Applications/Ghostty.app/Contents/MacOS/ghostty"),
            Some(Status {
                parent: 7907,
                has_terminal: false,
                name: "ghostty".to_owned(),
            })
        );
        assert_eq!(
            parse_ps_status("9114 ttys002  -/bin/zsh"),
            Some(Status {
                parent: 9114,
                has_terminal: true,
                name: "zsh".to_owned(),
            })
        );
        let spaced = parse_ps_status("1 ?  /opt/My Terminal/bin/term").unwrap();
        assert_eq!(spaced.name, "term");
        assert_eq!(parse_ps_status(""), None);
        assert_eq!(parse_ps_status("x ttys001 zsh"), None);
    }

    #[test]
    fn ps_times() {
        assert_eq!(parse_ps_time("0:00.41"), Some(Duration::from_millis(410)));
        assert_eq!(
            parse_ps_time("72:18.91"),
            Some(Duration::from_millis(72 * 60_000 + 18_910))
        );
        assert_eq!(
            parse_ps_time("1:02:03"),
            Some(Duration::from_secs(3600 + 2 * 60 + 3))
        );
        assert_eq!(parse_ps_time("2-01:00:00"), Some(Duration::from_hours(49)));
        assert_eq!(parse_ps_time("soon"), None);
        assert_eq!(parse_ps_time("1:2:3:4"), None);
    }

    #[test]
    fn proc_stats() {
        let line = "4242 (my (odd) term) S 1 4242 4242 0 -1 4194560 100 0 0 0 1234 567 0 0 \
                    20 0 12 0 100 0 0";
        let (status, time) = parse_proc_stat(line).unwrap();
        assert_eq!(
            status,
            Status {
                parent: 1,
                has_terminal: false,
                name: "my (odd) term".to_owned(),
            }
        );
        assert_eq!(time, Duration::from_millis(18_010));
        let shell = "77 (bash) S 4242 77 77 34816 77 0 0 0 0 0 1 2 0 0 20 0 1 0 1 0 0";
        assert!(parse_proc_stat(shell).unwrap().0.has_terminal);
        assert_eq!(parse_proc_stat("77 (bash"), None);
    }

    #[test]
    fn this_process_has_a_status() {
        assert!(status(std::process::id()).is_some());
    }
}
