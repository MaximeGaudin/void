//! `void` without a command, in a terminal: the inbox as an interface.
//!
//! Reads go through the store like `void inbox` does. Everything that changes
//! something runs the matching `void` command, so remote mode, the sync daemon
//! and the sending rules apply exactly as on the command line.

mod app;
mod data;
mod editor;
mod text;
mod theme;
mod ui;

use std::io::IsTerminal;
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyEventKind,
};
use ratatui::crossterm::execute;

use app::{App, Effect};
use theme::Theme;

/// How often keys are looked for, which is also the smoothness of the rest.
const TICK: Duration = Duration::from_millis(100);
/// How often the store is read again.
const REFRESH: Duration = Duration::from_secs(10);
/// Longest wait, when quitting, for commands still running.
const QUIT_WAIT: Duration = Duration::from_secs(30);

/// Whether an interface can be shown: a person on both ends.
pub fn available() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Options given to this process that the commands it runs need too.
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub config: Option<String>,
    pub store: Option<String>,
}

type JobDone = (u64, Result<String, String>);

pub fn run(options: &Options) -> anyhow::Result<()> {
    if !available() {
        anyhow::bail!("the interface needs a terminal; see `void --help` for the commands");
    }
    let (requests, for_reader) = channel();
    let (to_app, replies) = channel();
    std::thread::spawn(move || data::serve(&for_reader, &to_app));
    let (job_done, jobs) = channel::<JobDone>();

    let host = crate::context::is_remote()
        .then(|| crate::context::get().remote_host().unwrap_or_default());
    let mut app = App::new(Theme::detect(), host);
    // Also restores the terminal when the program panics.
    let mut terminal = ratatui::try_init()?;
    let _ = execute!(std::io::stdout(), EnableBracketedPaste);
    let result = event_loop(
        &mut terminal,
        &mut app,
        options,
        &requests,
        &replies,
        &job_done,
        &jobs,
    );
    let _ = execute!(std::io::stdout(), DisableBracketedPaste);
    ratatui::restore();
    result?;
    finish(&mut app, &jobs)
}

fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    options: &Options,
    requests: &Sender<data::Request>,
    replies: &Receiver<data::Reply>,
    job_done: &Sender<JobDone>,
    jobs: &Receiver<JobDone>,
) -> anyhow::Result<()> {
    let mut last_refresh = Instant::now();
    loop {
        for reply in replies.try_iter() {
            app.on_reply(reply);
        }
        for (id, result) in jobs.try_iter() {
            app.job_done(id, result);
        }
        app.tick(Instant::now());
        if last_refresh.elapsed() >= REFRESH {
            last_refresh = Instant::now();
            app.refresh();
        }
        for effect in app.take_effects() {
            match effect {
                Effect::Load(request) => {
                    let _ = requests.send(request.into());
                }
                Effect::Run(id, args) => spawn_command(options, id, args, job_done.clone()),
                Effect::Open(url) => {
                    if let Err(e) = open::that_detached(&url) {
                        app.say(app::Tone::Error, format!("Cannot open the link: {e}"));
                    }
                }
                Effect::Quit => return Ok(()),
            }
        }
        terminal.draw(|frame| ui::draw(frame, app, chrono::Local::now()))?;
        // Take every key already typed (a paste, a held arrow) before drawing
        // again.
        let mut wait = TICK;
        while event::poll(wait)? {
            wait = Duration::ZERO;
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => app.on_key(key),
                Event::Paste(text) => app.on_paste(&text),
                _ => {}
            }
        }
    }
}

/// Let the last commands end: a message on its way must not be cut off.
fn finish(app: &mut App, jobs: &Receiver<JobDone>) -> anyhow::Result<()> {
    if app.busy() > 0 {
        eprintln!("Finishing {} action(s)…", app.busy());
    }
    let deadline = Instant::now() + QUIT_WAIT;
    let mut failed = Vec::new();
    while app.busy() > 0 {
        let left = deadline.saturating_duration_since(Instant::now());
        match jobs.recv_timeout(left) {
            Ok((id, result)) => {
                if let Err(e) = &result {
                    failed.push(e.clone());
                }
                app.job_done(id, result);
            }
            Err(_) => anyhow::bail!(
                "{} action(s) did not finish in time; check with `void inbox`",
                app.busy()
            ),
        }
    }
    if !failed.is_empty() {
        anyhow::bail!("{}", failed.join("\n"));
    }
    Ok(())
}

fn spawn_command(options: &Options, id: u64, args: Vec<String>, done: Sender<JobDone>) {
    let options = options.clone();
    std::thread::spawn(move || {
        let _ = done.send((id, run_command(&options, &args)));
    });
}

/// Run `void <args>`: its output, or why it failed.
fn run_command(options: &Options, args: &[String]) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut command = Command::new(exe);
    for (flag, value) in [("--config", &options.config), ("--store", &options.store)] {
        if let Some(value) = value {
            command.arg(flag).arg(value);
        }
    }
    let output = command
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.success() {
        let text = if stdout.trim().is_empty() {
            stderr
        } else {
            stdout
        };
        return Ok(text.into_owned());
    }
    Err(error_message(&stderr))
}

/// The `Error: …` line of a failed command, or the last thing it said.
fn error_message(stderr: &str) -> String {
    let mut lines = stderr.lines().map(str::trim).filter(|l| !l.is_empty());
    lines
        .clone()
        .find_map(|l| {
            l.strip_prefix("Error: ")
                .or_else(|| l.strip_prefix("error: "))
        })
        .or_else(|| lines.next_back())
        .unwrap_or("the command failed without a message")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::error_message;

    #[test]
    fn a_failure_is_told_in_one_line() {
        let text = "warning: slow\nError: Slack refused\n\nCaused by:\n    0: x\n";
        assert_eq!(error_message(text), "Slack refused");
        assert_eq!(error_message("something\nlast words\n"), "last words");
        assert!(error_message("").contains("without a message"));
    }
}
