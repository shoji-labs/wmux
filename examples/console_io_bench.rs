//! Measures what a person at the terminal waits for: how long a keystroke
//! takes to come back on screen, how fast a burst of output gets through, and
//! how long attaching takes, with the program run directly, in wmux, and in
//! tmux (WSL).
//!
//! The harness is the terminal: it runs the client (`wmux attach`,
//! `tmux attach`, or the program itself) in a pseudoconsole of its own, types
//! into it, and times what comes out. The program in the session is this
//! example again, as `--echo`: it answers each key it reads with `<n>`,
//! where n counts the keys, alone on its line, so the answer is told apart
//! from anything else drawn and from a repaint of an earlier one; and it
//! answers `F` with a burst of lines followed by `<done n>`.
//!
//!     cargo run --release --example console_io_bench -- [--keys 200] [--burst-lines 20000]

use std::io::{Read, Write};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, CommandBuilder, PtySize};

const COLS: u16 = 120;
const ROWS: u16 = 40;
const BURST_LINE: &str =
    "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefghijklmnopqrstuvwxyz";
const PATIENCE: Duration = Duration::from_secs(60);
const SESSION: &str = "iobench";
/// wmux's server for the measurement: one of its own (`-L`), so it is the
/// build being measured and not whichever server the user already runs.
const SERVER: &str = "iobench";

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--echo") {
        return echo(args.get(1).and_then(|v| v.parse().ok()).unwrap_or(20_000));
    }
    let number = |flag: &str, default: usize| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let keys = number("--keys", 200);
    let burst = number("--burst-lines", 20_000);
    let only = args
        .iter()
        .position(|a| a == "--only")
        .and_then(|i| args.get(i + 1).cloned());

    let me = std::env::current_exe()?;
    let wmux = me
        .parent()
        .and_then(|examples| examples.parent())
        .map(|dir| dir.join("wmux.exe"))
        .expect("the example sits in target/<profile>/examples");
    let lines = burst.to_string();

    let mut cases: Vec<Case> = vec![
        Case {
            name: "direct (no multiplexer)",
            setup: vec![],
            client: vec![me.display().to_string(), "--echo".into(), lines.clone()],
            teardown: vec![],
        },
        Case {
            name: "wmux",
            setup: vec![
                vec![
                    wmux.display().to_string(),
                    "-L".into(),
                    SERVER.into(),
                    "kill".into(),
                    SESSION.into(),
                ],
                vec![
                    wmux.display().to_string(),
                    "-L".into(),
                    SERVER.into(),
                    "new".into(),
                    "-d".into(),
                    "-s".into(),
                    SESSION.into(),
                    "--".into(),
                    me.display().to_string(),
                    "--echo".into(),
                    lines.clone(),
                ],
            ],
            client: vec![
                wmux.display().to_string(),
                "-L".into(),
                SERVER.into(),
                "attach".into(),
                SESSION.into(),
            ],
            teardown: vec![vec![
                wmux.display().to_string(),
                "-L".into(),
                SERVER.into(),
                "kill".into(),
                SESSION.into(),
            ]],
        },
    ];
    if wsl_has_tmux() {
        let windows_program = wsl_path(&me);
        cases.push(Case {
            name: "tmux 3 in WSL, Windows program",
            setup: vec![
                tmux(&["kill-session", "-t", SESSION]),
                tmux(&[
                    "new-session",
                    "-d",
                    "-s",
                    SESSION,
                    "-x",
                    &COLS.to_string(),
                    "-y",
                    &(ROWS - 1).to_string(),
                    &windows_program,
                    "--echo",
                    &burst.to_string(),
                ]),
            ],
            client: tmux(&["attach", "-t", SESSION]),
            teardown: vec![tmux(&["kill-session", "-t", SESSION])],
        });
        cases.push(Case {
            name: "tmux 3 in WSL, Linux program",
            setup: vec![
                tmux(&["kill-session", "-t", SESSION]),
                tmux(&[
                    "new-session",
                    "-d",
                    "-s",
                    SESSION,
                    "-x",
                    &COLS.to_string(),
                    "-y",
                    &(ROWS - 1).to_string(),
                    "bash",
                    "-c",
                    &linux_echo(burst),
                ]),
            ],
            client: tmux(&["attach", "-t", SESSION]),
            teardown: vec![tmux(&["kill-session", "-t", SESSION])],
        });
    }
    if let Some(only) = &only {
        cases.retain(|c| c.name.starts_with(only.as_str()));
    }

    println!("| Case | Attach, ms | Key to screen p50, ms | p95 | max | Burst of {burst} lines, ms | MB/s |");
    println!("|---|---|---|---|---|---|---|");
    for case in &cases {
        match case.measure(keys) {
            Ok(r) => println!(
                "| {} | {:.0} | {:.1} | {:.1} | {:.1} | {:.0} | {:.1} |",
                case.name,
                r.attach.as_secs_f64() * 1e3,
                r.p(0.50),
                r.p(0.95),
                r.p(1.0),
                r.burst.as_secs_f64() * 1e3,
                (burst * (BURST_LINE.len() + 2)) as f64 / r.burst.as_secs_f64() / 1e6,
            ),
            Err(e) => println!("| {} | failed: {e} |", case.name),
        }
        for step in &case.teardown {
            let _ = run(step);
        }
    }
    if only
        .as_deref()
        .is_none_or(|o| "wmux server".starts_with(o) || o.starts_with("wmux"))
    {
        match server_burst(&wmux, &me, burst) {
            Ok(time) => println!(
                "| wmux server, no client or terminal | | | | | {:.0} | {:.1} |",
                time.as_secs_f64() * 1e3,
                (burst * (BURST_LINE.len() + 2)) as f64 / time.as_secs_f64() / 1e6,
            ),
            Err(e) => println!("| wmux server, no client or terminal | failed: {e} |"),
        }
    }
    Ok(())
}

/// The burst as the server delivers it to an attached client, read off the
/// session's pipe: the server's share of the time, with no client and no
/// terminal after it.
fn server_burst(
    wmux: &std::path::Path,
    me: &std::path::Path,
    burst: usize,
) -> anyhow::Result<Duration> {
    use wmux::pipe::PipeConn;
    use wmux::protocol::{ClientMsg, ServerMsg};

    let wmux = wmux.display().to_string();
    let _ = run(&[
        wmux.clone(),
        "-L".into(),
        SERVER.into(),
        "kill".into(),
        SESSION.into(),
    ]);
    run(&[
        wmux.clone(),
        "-L".into(),
        SERVER.into(),
        "new".into(),
        "-d".into(),
        "-s".into(),
        SESSION.into(),
        "-x".into(),
        COLS.to_string(),
        "-y".into(),
        (ROWS - 1).to_string(),
        "--".into(),
        me.display().to_string(),
        "--echo".into(),
        burst.to_string(),
    ])?;
    std::env::set_var(wmux::session::SOCKET_ENV, SERVER);
    let conn = PipeConn::connect(&wmux::session::Server::from_environment().pipe_path(SESSION)?)?;
    ClientMsg::Attach {
        cols: COLS,
        rows: ROWS,
    }
    .write_to(&mut &conn)?;
    let mut seen = Vec::new();
    // Waits for `needle`: the bytes and the messages it took.
    let mut until = |needle: &[u8]| -> anyhow::Result<(usize, usize)> {
        let (mut received, mut messages) = (0usize, 0usize);
        loop {
            if let Some(at) = find(&seen, needle) {
                seen.drain(..at + needle.len());
                return Ok((received, messages));
            }
            match ServerMsg::read_from(&mut &conn)? {
                ServerMsg::Output(bytes) | ServerMsg::Repaint(bytes) => {
                    // Only a tail that can hold a needle split across messages.
                    received += bytes.len();
                    messages += 1;
                    let keep = seen.len().saturating_sub(needle.len());
                    seen.drain(..keep);
                    seen.extend_from_slice(&bytes);
                }
                ServerMsg::Exited(_) | ServerMsg::Detached | ServerMsg::Error(_) => {
                    anyhow::bail!("the session ended")
                }
                _ => {}
            }
        }
    };
    until(b"<ready>")?;
    std::thread::sleep(Duration::from_millis(300));
    let sent = Instant::now();
    ClientMsg::Input(b"F".to_vec()).write_to(&mut &conn)?;
    let (received, messages) = until(b"<done 1>")?;
    let time = sent.elapsed();
    eprintln!("server sent {received} bytes in {messages} messages for the burst");
    let _ = run(&[
        wmux,
        "-L".into(),
        SERVER.into(),
        "kill".into(),
        SESSION.into(),
    ]);
    Ok(time)
}

/// The Linux side's echo, for tmux hosting a Linux program: the same answers
/// as `--echo`, from bash.
fn linux_echo(burst: usize) -> String {
    format!(
        "stty raw -echo; n=0; printf '<ready>'; \
         while IFS= read -rsn1 c; do \
         if [ \"$c\" = F ]; then yes {BURST_LINE} | head -n {burst} | sed 's/$/\\r/'; \
         n=$((n+1)); printf '<done %d>' $n; \
         else n=$((n+1)); printf '\\r\\033[K<%d>' $n; fi; done"
    )
}

struct Case {
    name: &'static str,
    setup: Vec<Vec<String>>,
    client: Vec<String>,
    teardown: Vec<Vec<String>>,
}

struct Measured {
    attach: Duration,
    keys: Vec<f64>,
    burst: Duration,
}

impl Measured {
    fn p(&self, q: f64) -> f64 {
        let mut sorted = self.keys.clone();
        sorted.sort_by(f64::total_cmp);
        let i = ((sorted.len() as f64 - 1.0) * q).round() as usize;
        sorted[i]
    }
}

impl Case {
    fn measure(&self, keys: usize) -> anyhow::Result<Measured> {
        for step in &self.setup {
            let _ = run(step);
        }
        std::thread::sleep(Duration::from_millis(500));
        let pty = native_pty_system().openpty(PtySize {
            rows: ROWS,
            cols: COLS,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        let mut command = CommandBuilder::new(&self.client[0]);
        command.args(&self.client[1..]);
        let started = Instant::now();
        let mut child = pty.slave.spawn_command(command)?;
        drop(pty.slave);
        let mut screen = Screen::new(pty.master.try_clone_reader()?);
        let mut typing = pty.master.take_writer()?;

        // Attached: the program's first answer is on screen.
        screen.wait_for(b"<ready>", started)?;
        let attach = started.elapsed();
        std::thread::sleep(Duration::from_millis(300));
        screen.drain();

        let mut times = Vec::with_capacity(keys);
        for n in 1..=keys {
            let answer = format!("<{n}>");
            let sent = Instant::now();
            typing.write_all(b"k")?;
            typing.flush()?;
            screen.wait_for(answer.as_bytes(), sent)?;
            times.push(sent.elapsed().as_secs_f64() * 1e3);
            std::thread::sleep(Duration::from_millis(10));
        }

        std::thread::sleep(Duration::from_millis(200));
        screen.drain();
        let done = format!("<done {}>", keys + 1);
        let sent = Instant::now();
        typing.write_all(b"F")?;
        typing.flush()?;
        screen.wait_for(done.as_bytes(), sent)?;
        let burst_time = sent.elapsed();

        let _ = child.kill();
        Ok(Measured {
            attach,
            keys: times,
            burst: burst_time,
        })
    }
}

/// What the terminal was sent, read on a thread of its own so the pseudoconsole
/// never stalls on a full pipe.
struct Screen {
    chunks: Receiver<Vec<u8>>,
    seen: Vec<u8>,
}

impl Screen {
    fn new(mut reader: Box<dyn Read + Send>) -> Screen {
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Screen {
            chunks: rx,
            seen: Vec::new(),
        }
    }

    fn drain(&mut self) {
        while self.chunks.try_recv().is_ok() {}
        self.seen.clear();
    }

    /// Waits until `needle` has arrived since the last match.
    fn wait_for(&mut self, needle: &[u8], since: Instant) -> anyhow::Result<()> {
        loop {
            if let Some(at) = find(&self.seen, needle) {
                self.seen.drain(..at + needle.len());
                return Ok(());
            }
            let left = PATIENCE.saturating_sub(since.elapsed());
            match self.chunks.recv_timeout(left) {
                Ok(chunk) => {
                    if std::env::var_os("BENCH_TRACE").is_some() {
                        eprintln!(
                            "{:>8.1} ms {:?}",
                            since.elapsed().as_secs_f64() * 1e3,
                            String::from_utf8_lossy(&chunk[..chunk.len().min(160)])
                        );
                    }
                    // Keep only a tail long enough to hold a needle split
                    // across chunks: a burst is megabytes.
                    let keep = self.seen.len().saturating_sub(needle.len());
                    self.seen.drain(..keep);
                    self.seen.extend_from_slice(&chunk);
                }
                Err(_) => anyhow::bail!("{} never appeared", String::from_utf8_lossy(needle)),
            }
        }
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn run(args: &[String]) -> std::io::Result<std::process::ExitStatus> {
    std::process::Command::new(&args[0])
        .args(&args[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
}

fn tmux(args: &[&str]) -> Vec<String> {
    let mut all = vec!["wsl.exe".to_string(), "-e".into(), "tmux".into()];
    all.extend(args.iter().map(|a| a.to_string()));
    all
}

fn wsl_has_tmux() -> bool {
    run(&["wsl.exe".into(), "-e".into(), "tmux".into(), "-V".into()])
        .map(|s| s.success())
        .unwrap_or(false)
}

/// `X:\\a\\b.exe` as WSL sees it: `/mnt/x/a/b.exe`.
fn wsl_path(path: &std::path::Path) -> String {
    let text = path.display().to_string().replace('\\', "/");
    match text.split_once(":/") {
        Some((drive, rest)) => format!("/mnt/{}/{rest}", drive.to_lowercase()),
        None => text,
    }
}

/// The session's program: raw keys in, `<n>` answers out.
#[cfg(windows)]
fn echo(burst: usize) -> anyhow::Result<()> {
    use windows_sys::Win32::System::Console::{
        GetConsoleMode, GetStdHandle, SetConsoleMode, ENABLE_VIRTUAL_TERMINAL_INPUT,
        STD_INPUT_HANDLE,
    };
    // SAFETY: the process's own standard input handle.
    unsafe {
        let input = GetStdHandle(STD_INPUT_HANDLE);
        let mut mode = 0;
        GetConsoleMode(input, &mut mode);
        SetConsoleMode(input, ENABLE_VIRTUAL_TERMINAL_INPUT);
    }
    let mut out = std::io::stdout().lock();
    let mut input = std::io::stdin().lock();
    write!(out, "<ready>")?;
    out.flush()?;
    let mut n = 0u64;
    let mut byte = [0u8; 1];
    let mut lines = String::with_capacity(burst * (BURST_LINE.len() + 2));
    for _ in 0..burst {
        lines.push_str(BURST_LINE);
        lines.push_str("\r\n");
    }
    while input.read(&mut byte)? == 1 {
        n += 1;
        if byte[0] == b'F' {
            out.write_all(lines.as_bytes())?;
            write!(out, "<done {n}>")?;
        } else {
            write!(out, "\r\x1b[K<{n}>")?;
        }
        out.flush()?;
    }
    Ok(())
}

#[cfg(not(windows))]
fn echo(_burst: usize) -> anyhow::Result<()> {
    anyhow::bail!("the echo program is for Windows")
}
