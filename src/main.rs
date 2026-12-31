use std::env;
use std::fmt;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

mod args;
use args::{Args, Direction, Modifier};
use clap::Parser;
use rmpv::{decode, encode, Value};

const MAX_ANCESTOR_DEPTH: u32 = 20;

impl Direction {
    fn niri_action(self, modifier: Option<Modifier>) -> &'static str {
        match (self, modifier) {
            (Direction::Up, None) => "FocusWindowUp",
            (Direction::Up, Some(Modifier::Workspace)) => "FocusWindowOrWorkspaceUp",
            (Direction::Up, Some(Modifier::Monitor)) => "FocusWindowOrMonitorUp",
            (Direction::Down, None) => "FocusWindowDown",
            (Direction::Down, Some(Modifier::Workspace)) => "FocusWindowOrWorkspaceDown",
            (Direction::Down, Some(Modifier::Monitor)) => "FocusWindowOrMonitorDown",
            (Direction::Left, _) => "FocusColumnLeft",
            (Direction::Right, _) => "FocusColumnRight",
        }
    }
}

impl fmt::Display for Direction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Direction::Up => "up",
            Direction::Down => "down",
            Direction::Left => "left",
            Direction::Right => "right",
        })
    }
}

fn main() {
    let args = Args::parse();

    let timeout = Duration::from_secs_f64(
        env::var("VIM_NIRI_NAV_TIMEOUT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.1_f64),
    );

    let runtime_dir = env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());

    let vim_navigated = focused_pid()
        .map(|pid| try_vim_nav(&runtime_dir, pid, args.direction, timeout))
        .unwrap_or(false);

    if vim_navigated {
        return;
    }

    niri_focus(args.direction, args.modifier);
}

fn is_servername_file(name: &str) -> bool {
    name.starts_with("vim-niri-nav.") && name.ends_with(".servername")
}

fn server_for_entry(entry: fs::DirEntry, focused_pid: u32) -> Option<(String, String)> {
    let name = entry.file_name();
    let name = name.to_string_lossy();

    if !is_servername_file(&name) {
        return None;
    }

    let vim_pid: u32 = name["vim-niri-nav.".len()..name.len() - ".servername".len()]
        .parse()
        .ok()?;

    if !is_descendant(vim_pid, focused_pid) {
        return None;
    }

    let content = fs::read_to_string(entry.path()).ok()?;
    let mut parts = content.trim().splitn(2, ' ');
    let program = parts.next()?.to_owned();
    let servername = parts.next().filter(|s| !s.is_empty())?.to_owned();

    Some((program, servername))
}

fn try_vim_nav(
    runtime_dir: &str,
    focused_pid: u32,
    direction: Direction,
    timeout: Duration,
) -> bool {
    let Ok(entries) = fs::read_dir(runtime_dir) else {
        return false;
    };

    entries
        .flatten()
        .find_map(|entry| {
            let (program, servername) = server_for_entry(entry, focused_pid)?;
            let expr = format!("VimNiriNav('{direction}', 1)");
            Some(match program.as_str() {
                "nvim" => nvim_eval(&servername, &expr, timeout) == Some(true),
                "vim" => vim_remote_expr(&servername, &expr, timeout) == Some(true),
                _ => false,
            })
        })
        .unwrap_or(false)
}

/// Sends one line of JSON to niri and returns its one-line reply.
///
/// Speaks the protocol directly, as the `niri-ipc` crate's Rust API changes between niri versions.
fn niri_request(socket_path: impl AsRef<Path>, request: &str) -> Option<String> {
    let mut stream = UnixStream::connect(socket_path).ok()?;
    stream.write_all(format!("{request}\n").as_bytes()).ok()?;

    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).ok()?;
    Some(reply)
}

fn focused_pid() -> Option<u32> {
    let reply = niri_request(env::var_os("NIRI_SOCKET")?, r#""FocusedWindow""#)?;
    parse_focused_pid(&reply)
}

fn parse_focused_pid(json: &str) -> Option<u32> {
    let after = json.split("\"pid\":").nth(1)?;
    after
        .trim_start()
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

fn ppid(pid: u32) -> Option<u32> {
    let content = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    content.lines().find_map(|line| {
        line.strip_prefix("PPid:")
            .and_then(|v| v.trim().parse().ok())
    })
}

fn is_descendant(pid: u32, ancestor: u32) -> bool {
    std::iter::successors(Some(pid), |&p| ppid(p))
        .take(MAX_ANCESTOR_DEPTH as usize)
        .any(|p| p == ancestor)
}

fn niri_focus(direction: Direction, modifier: Option<Modifier>) {
    let Some(socket_path) = env::var_os("NIRI_SOCKET") else {
        return;
    };
    let action = direction.niri_action(modifier);
    niri_request(socket_path, &format!(r#"{{"Action":{{"{action}":{{}}}}}}"#));
}

fn nvim_eval(socket_path: &str, expr: &str, timeout: Duration) -> Option<bool> {
    let mut stream = UnixStream::connect(socket_path).ok()?;
    stream.set_read_timeout(Some(timeout)).ok()?;
    stream.set_write_timeout(Some(timeout)).ok()?;

    let request = Value::Array(vec![
        Value::Integer(0.into()),
        Value::Integer(1.into()),
        Value::String("nvim_eval".into()),
        Value::Array(vec![Value::String(expr.into())]),
    ]);

    let mut buf = Vec::new();
    encode::write_value(&mut buf, &request).ok()?;
    stream.write_all(&buf).ok()?;

    // msgpack-rpc response: [type=1, msgid, error, result]
    let response = decode::read_value(&mut stream).ok()?;
    let result = response.as_array()?.get(3)?;
    Some(match result {
        Value::Boolean(b) => *b,
        Value::String(s) => s.as_str() == Some("true"),
        Value::Integer(i) => i.as_i64() != Some(0),
        _ => false,
    })
}

fn vim_remote_expr(servername: &str, expr: &str, timeout: Duration) -> Option<bool> {
    let child = Command::new("vim")
        .args(["--servername", servername, "--remote-expr", expr])
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;

    let pid = nix::unistd::Pid::from_raw(child.id() as i32);
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || {
        let result = child
            .wait_with_output()
            .ok()
            .map(|o| o.stdout.starts_with(b"true"));
        tx.send(result).ok();
    });

    match rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(_) => {
            let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn test_is_servername_file_valid() {
        assert!(is_servername_file("vim-niri-nav.123.servername"));
        assert!(is_servername_file("vim-niri-nav.99999.servername"));
    }

    #[test]
    fn test_is_servername_file_invalid() {
        assert!(!is_servername_file("other.123.servername"));
        assert!(!is_servername_file("vim-niri-nav.123.txt"));
        assert!(!is_servername_file("VIM-niri-nav.123.servername"));
    }

    #[test]
    fn test_parse_focused_pid_valid() {
        let json = r#"{"id":1,"app_id":"alacritty","pid":12345}"#;
        assert_eq!(parse_focused_pid(json), Some(12345));
    }

    #[test]
    fn test_parse_focused_pid_with_spaces() {
        assert_eq!(parse_focused_pid(r#"{"pid": 99}"#), Some(99));
    }

    #[test]
    fn test_parse_focused_pid_missing() {
        assert_eq!(parse_focused_pid("{}"), None);
    }

    #[test]
    fn test_server_for_entry_valid() {
        let dir = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        let filename = format!("vim-niri-nav.{pid}.servername");
        fs::write(dir.path().join(&filename), "nvim /tmp/nvim.sock").unwrap();

        let entry = fs::read_dir(dir.path()).unwrap().flatten().next().unwrap();

        assert_eq!(
            server_for_entry(entry, pid),
            Some(("nvim".to_owned(), "/tmp/nvim.sock".to_owned()))
        );
    }

    #[test]
    fn test_server_for_entry_wrong_filename() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("not-a-match.txt"), "nvim /tmp/nvim.sock").unwrap();

        let entry = fs::read_dir(dir.path()).unwrap().flatten().next().unwrap();

        assert_eq!(server_for_entry(entry, 1), None);
    }

    #[test]
    fn test_server_for_entry_unrelated_pid() {
        let dir = tempfile::tempdir().unwrap();
        // PID 1 is init/systemd — not a descendant of the test process
        fs::write(
            dir.path().join("vim-niri-nav.1.servername"),
            "nvim /tmp/nvim.sock",
        )
        .unwrap();

        let entry = fs::read_dir(dir.path()).unwrap().flatten().next().unwrap();

        assert_eq!(server_for_entry(entry, std::process::id()), None);
    }

    #[test]
    fn test_parse_focused_pid_reply() {
        let json = r#"{"Ok":{"FocusedWindow":{"id":5,"title":"\"pid\":1","pid":23857}}}"#;
        assert_eq!(parse_focused_pid(json), Some(23857));
    }

    #[test]
    fn test_parse_focused_pid_no_window() {
        assert_eq!(parse_focused_pid(r#"{"Ok":{"FocusedWindow":null}}"#), None);
        assert_eq!(
            parse_focused_pid(r#"{"Ok":{"FocusedWindow":{"pid":null}}}"#),
            None
        );
    }

    #[test]
    fn test_niri_request() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("niri.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = String::new();
            BufReader::new(&stream).read_line(&mut request).unwrap();
            stream.write_all(b"{\"Ok\":\"Handled\"}\n").unwrap();
            request
        });

        let reply = niri_request(&path, r#""FocusedWindow""#);

        assert_eq!(reply.as_deref(), Some("{\"Ok\":\"Handled\"}\n"));
        assert_eq!(server.join().unwrap(), "\"FocusedWindow\"\n");
    }

    #[test]
    fn test_direction_niri_action() {
        use Direction::*;
        use Modifier::*;
        assert_eq!(Up.niri_action(None), "FocusWindowUp");
        assert_eq!(Up.niri_action(Some(Workspace)), "FocusWindowOrWorkspaceUp");
        assert_eq!(Up.niri_action(Some(Monitor)), "FocusWindowOrMonitorUp");
        assert_eq!(Down.niri_action(None), "FocusWindowDown");
        assert_eq!(
            Down.niri_action(Some(Workspace)),
            "FocusWindowOrWorkspaceDown"
        );
        assert_eq!(Down.niri_action(Some(Monitor)), "FocusWindowOrMonitorDown");
        for modifier in [None, Some(Workspace), Some(Monitor)] {
            assert_eq!(Left.niri_action(modifier), "FocusColumnLeft");
            assert_eq!(Right.niri_action(modifier), "FocusColumnRight");
        }
    }
}
