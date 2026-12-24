use std::fmt;
use std::io::{self, IsTerminal};
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::Duration;

use clap::{Parser, Subcommand};
use crossterm::event::{self, Event, KeyEventKind};

use flashrefresh::app::App;
use flashrefresh::devices;
use flashrefresh::model::DeviceInfo;
use flashrefresh::ui;

#[derive(Debug, Parser)]
#[command(
    name = "flashrefresh",
    version,
    about = "Terminal app that rewrites removable flash media in place to refresh NAND data retention",
    long_about = "FlashRefresh rewrites a removable USB flash drive, SD card, or microSD card in place. \
The controller is asked to reprogram the data, which helps against NAND charge loss on media left unpowered for long periods.\n\n\
By default every byte is refreshed. The interactive menu also offers an occupied-only mode that scans filesystem allocation metadata (FAT12/16/32, exFAT, NTFS, ext2/3/4) and refreshes only allocated blocks and filesystem metadata, skipping free space.\n\n\
Run without a subcommand for the interactive menu. Refreshing requires Administrator on Windows or sudo/root on Linux. Always keep backups: refresh cannot repair already-corrupt data."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List detected removable flash devices without opening the menu
    List {
        /// Print machine-readable JSON
        #[arg(long)]
        json: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Some(Command::List { json }) => match run_list(json) {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                eprintln!("error: {message}");
                ExitCode::FAILURE
            }
        },
        None => match run_tui() {
            Ok(()) => ExitCode::SUCCESS,
            Err(TuiError::NotInteractive) => {
                eprintln!(
                    "FlashRefresh's interactive menu needs a terminal (stdin and stdout must be a TTY).\n\
                     Run `flashrefresh list` to print detected devices, or launch FlashRefresh from a terminal."
                );
                ExitCode::from(2)
            }
            Err(error) => {
                eprintln!("error: {error}");
                ExitCode::FAILURE
            }
        },
    }
}

fn short_name(name: &str, max_chars: usize) -> String {
    if name.chars().count() <= max_chars {
        return name.to_string();
    }
    let mut out: String = name.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn volume_list(device: &DeviceInfo) -> String {
    if device.volumes.is_empty() {
        return "no volumes (raw)".to_string();
    }
    device
        .volumes
        .iter()
        .map(|volume| {
            let label = volume.label.trim();
            let fs = volume.file_system.trim();
            let kind = match (label.is_empty(), fs.is_empty()) {
                (false, false) => format!("{label} ({fs})"),
                (false, true) => label.to_string(),
                (true, false) => fs.to_string(),
                (true, true) => "volume".to_string(),
            };
            match volume.primary_mount() {
                Some(mount) => format!("{kind} @ {mount}"),
                None => kind,
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn state_label(device: &DeviceInfo) -> &'static str {
    if device.mounted_volume_count() > 0 {
        "mounted"
    } else if device.volumes.is_empty() {
        "raw"
    } else {
        "unmounted"
    }
}

fn run_list(json: bool) -> Result<(), String> {
    let devices = devices::list_devices().map_err(|error| devices::error_chain(&error))?;
    if json {
        let rendered = serde_json::to_string_pretty(&devices)
            .map_err(|error| format!("could not serialize device list: {error}"))?;
        println!("{rendered}");
        return Ok(());
    }

    if devices.is_empty() {
        println!("No removable flash devices detected.");
        return Ok(());
    }

    println!(
        "{:<4} {:<28} {:<6} {:>11}  {:<9}  VOLUMES",
        "ID", "DEVICE", "BUS", "SIZE", "STATE"
    );
    for device in &devices {
        println!(
            "{:<4} {:<28} {:<6} {:>11}  {:<9}  {}",
            device.id,
            short_name(&device.name, 28),
            device.bus,
            flashrefresh::format::human_bytes(device.size_bytes),
            state_label(device),
            volume_list(device)
        );
    }
    Ok(())
}

#[derive(Debug)]
enum TuiError {
    NotInteractive,
    TerminalInit(io::Error),
    Io(io::Error),
}

impl fmt::Display for TuiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInteractive => write!(formatter, "interactive menu requires a terminal"),
            Self::TerminalInit(error) => {
                write!(formatter, "could not initialize terminal: {error}")
            }
            Self::Io(error) => write!(formatter, "terminal I/O failed: {error}"),
        }
    }
}

fn run_tui() -> Result<(), TuiError> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(TuiError::NotInteractive);
    }
    let mut terminal = ratatui::try_init().map_err(TuiError::TerminalInit)?;
    let result = run_event_loop(&mut terminal);
    ratatui::restore();
    result
}

fn run_event_loop(terminal: &mut ratatui::DefaultTerminal) -> Result<(), TuiError> {
    let (tx, rx) = mpsc::channel();
    let mut app = App::new();
    app.request_scan(&tx);

    loop {
        while let Ok(event) = rx.try_recv() {
            app.handle_event(event);
        }
        if app.should_quit {
            break;
        }

        terminal
            .draw(|frame| ui::render(frame, &app))
            .map_err(TuiError::Io)?;

        if event::poll(Duration::from_millis(80)).map_err(TuiError::Io)? {
            match event::read().map_err(TuiError::Io)? {
                Event::Key(key)
                    if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                {
                    app.handle_key(key, &tx);
                }
                Event::Resize(_, _) => {}
                _ => {}
            }
        }
    }
    Ok(())
}
