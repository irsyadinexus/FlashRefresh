use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, Cell, Gauge, Paragraph, Row, Table, TableState, Wrap};

use crate::app::{App, OptionFocus, Screen};
use crate::devices;
use crate::format::{eta, grouped_u64, human_bytes, human_duration, throughput};
use crate::model::{DeviceInfo, RefreshCompletion, RefreshOutcome, RefreshPhase, RefreshProgress};
use crate::refresh::DEFAULT_CHUNK_SIZE;

const MIN_WIDTH: u16 = 80;
const MIN_HEIGHT: u16 = 24;
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const ACCENT: Color = Color::Cyan;
const WARN: Color = Color::Yellow;
const ERROR: Color = Color::Red;
const OK: Color = Color::Green;
const MUTED: Color = Color::DarkGray;

fn bold(style: Style) -> Style {
    style.add_modifier(Modifier::BOLD)
}

fn shorten(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars <= 1 {
        return "…".to_string();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn volume_summary(device: &DeviceInfo) -> String {
    let Some(first) = device.volumes.first() else {
        return "No volumes (raw)".to_string();
    };
    let label = first.label.trim();
    let fs = first.file_system.trim();
    let mut text = match (label.is_empty(), fs.is_empty()) {
        (false, false) => format!("{label} ({fs})"),
        (false, true) => label.to_string(),
        (true, false) => fs.to_string(),
        (true, true) => "Volume".to_string(),
    };
    if device.volumes.len() > 1 {
        text.push_str(&format!(" +{}", device.volumes.len() - 1));
    }
    text
}

fn state_label(device: &DeviceInfo) -> &'static str {
    if device.mounted_volume_count() > 0 {
        "Mounted"
    } else if device.volumes.is_empty() {
        "Raw"
    } else {
        "Unmounted"
    }
}

fn volume_details(device: &DeviceInfo) -> String {
    if device.volumes.is_empty() {
        return "none detected (raw/unformatted device)".to_string();
    }
    device
        .volumes
        .iter()
        .map(|volume| {
            let name = match (
                volume.label.trim().is_empty(),
                volume.file_system.trim().is_empty(),
            ) {
                (false, false) => {
                    format!("{} ({})", volume.label.trim(), volume.file_system.trim())
                }
                (false, true) => volume.label.trim().to_string(),
                (true, false) => volume.file_system.trim().to_string(),
                (true, true) => "raw partition".to_string(),
            };
            match volume.primary_mount() {
                Some(mount) => format!("{name} mounted at {mount}"),
                None => format!("{name} at {}", volume.device),
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn mode_label(verify: bool, occupied_only: bool) -> &'static str {
    match (verify, occupied_only) {
        (true, false) => "Refresh + verify readback (recommended)",
        (false, false) => "Refresh only (no verification)",
        (true, true) => "Occupied blocks + verify readback",
        (false, true) => "Occupied blocks only (no verification)",
    }
}

pub fn render(frame: &mut Frame, app: &App) {
    let area = frame.area();
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        render_too_small(frame, area);
        return;
    }

    let layout = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(10),
        Constraint::Length(2),
    ])
    .split(area);
    render_header(frame, layout[0]);
    render_body(frame, layout[1], app);
    render_footer(frame, layout[2], app);
}

fn render_too_small(frame: &mut Frame, area: Rect) {
    let lines = vec![
        Line::from(Span::styled(
            "Terminal too small",
            bold(Style::default().fg(WARN)),
        )),
        Line::from(""),
        Line::from(format!(
            "FlashRefresh needs at least {MIN_WIDTH} x {MIN_HEIGHT} characters."
        )),
        Line::from("Resize the terminal window to continue."),
    ];
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" FlashRefresh ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true }),
        inner,
    );
}

fn render_header(frame: &mut Frame, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Line::from(vec![Span::styled(
            " FlashRefresh ",
            bold(Style::default().fg(ACCENT)),
        )]));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let subtitle = Line::from(vec![
        Span::styled(
            "NAND retention refresh for USB flash, SD, and microSD media",
            Style::default().fg(Color::Gray),
        ),
        Span::raw("  "),
        Span::styled(format!("v{VERSION}"), Style::default().fg(MUTED)),
    ]);
    frame.render_widget(Paragraph::new(subtitle), inner);
}

fn body_title(app: &App) -> String {
    match &app.screen {
        Screen::Loading => " Detecting removable media ".to_string(),
        Screen::DeviceList => " Removable flash media ".to_string(),
        Screen::Options { device_index, .. } => match app.devices.get(*device_index) {
            Some(device) => format!(" Review: {} ", shorten(&device.name, 44)),
            None => " Review ".to_string(),
        },
        Screen::Confirm { device_index, .. } => match app.devices.get(*device_index) {
            Some(device) => format!(" Confirm: {} ", shorten(&device.name, 44)),
            None => " Confirm refresh ".to_string(),
        },
        Screen::Running { device, .. } => format!(" Refreshing: {} ", shorten(&device.name, 42)),
        Screen::Finished { device, .. } => format!(" Result: {} ", shorten(&device.name, 46)),
    }
}

fn render_body(frame: &mut Frame, area: Rect, app: &App) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Line::from(Span::styled(
            body_title(app),
            Style::default().fg(ACCENT),
        )));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    match &app.screen {
        Screen::Loading => render_loading(frame, inner),
        Screen::DeviceList => render_device_list(frame, inner, app),
        Screen::Options {
            device_index,
            verify,
            occupied_only,
            focus,
        } => render_options(
            frame,
            inner,
            app,
            *device_index,
            *verify,
            *occupied_only,
            *focus,
        ),
        Screen::Confirm {
            device_index,
            verify,
            occupied_only,
            input,
            error,
        } => render_confirm(
            frame,
            inner,
            app,
            *device_index,
            *verify,
            *occupied_only,
            input,
            error.as_deref(),
        ),
        Screen::Running {
            device,
            verify,
            occupied_only,
            phase,
            progress,
            cancel_requested,
            started,
            ..
        } => render_running(
            frame,
            inner,
            device,
            *verify,
            *occupied_only,
            *phase,
            progress.as_ref(),
            *cancel_requested,
            *started,
        ),
        Screen::Finished {
            device,
            verify,
            occupied_only,
            report,
            progress,
        } => render_finished(
            frame,
            inner,
            device,
            *verify,
            *occupied_only,
            &report.result,
            &report.notes,
            report.elapsed,
            progress.as_ref(),
        ),
    }
}

fn render_loading(frame: &mut Frame, inner: Rect) {
    let lines = vec![
        Line::from(""),
        Line::from(Span::styled(
            "Scanning for removable flash media...",
            bold(Style::default().fg(ACCENT)),
        )),
        Line::from(""),
        Line::from("Looking for USB flash drives, SD cards, and microSD cards."),
    ];
    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true }),
        inner,
    );
}

fn render_device_list(frame: &mut Frame, inner: Rect, app: &App) {
    if let Some(error) = &app.scan_error {
        let lines = vec![
            Line::from(Span::styled(
                "Device detection failed",
                bold(Style::default().fg(ERROR)),
            )),
            Line::from(""),
            Line::from(error.clone()),
            Line::from(""),
            Line::from("Press R to rescan, or Q to quit."),
        ];
        frame.render_widget(
            Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false }),
            inner,
        );
        return;
    }

    if app.devices.is_empty() {
        let lines = vec![
            Line::from(""),
            Line::from(Span::styled(
                "No removable flash media detected.",
                bold(Style::default().fg(WARN)),
            )),
            Line::from(""),
            Line::from(
                "Insert a USB flash drive, SD card, or microSD card, then press R to rescan.",
            ),
            Line::from("Only removable USB media and SD/microSD cards are listed."),
            Line::from(""),
            Line::from(Span::styled(
                "Refreshing requires Administrator on Windows or sudo/root on Linux.",
                Style::default().fg(MUTED),
            )),
        ];
        frame.render_widget(
            Paragraph::new(Text::from(lines))
                .alignment(Alignment::Center)
                .wrap(Wrap { trim: true }),
            inner,
        );
        return;
    }

    let header = Row::new(vec!["#", "Device", "Bus", "Size", "Volumes", "State"])
        .style(bold(Style::default().fg(ACCENT)));
    let rows: Vec<Row> = app
        .devices
        .iter()
        .enumerate()
        .map(|(index, device)| {
            Row::new(vec![
                Cell::from((index + 1).to_string()),
                Cell::from(shorten(&device.name, 32)),
                Cell::from(device.bus.clone()),
                Cell::from(human_bytes(device.size_bytes)),
                Cell::from(volume_summary(device)),
                Cell::from(state_label(device)),
            ])
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Length(3),
            Constraint::Min(18),
            Constraint::Length(5),
            Constraint::Length(10),
            Constraint::Min(16),
            Constraint::Length(9),
        ],
    )
    .header(header)
    .column_spacing(1)
    .highlight_symbol("> ")
    .row_highlight_style(bold(Style::default().add_modifier(Modifier::REVERSED)));
    let mut state = TableState::default();
    state.select(Some(app.selected.min(app.devices.len().saturating_sub(1))));
    frame.render_stateful_widget(table, inner, &mut state);
}

fn option_marker(focused: bool) -> &'static str {
    if focused { "> " } else { "  " }
}

fn render_options(
    frame: &mut Frame,
    inner: Rect,
    app: &App,
    device_index: usize,
    verify: bool,
    occupied_only: bool,
    focus: OptionFocus,
) {
    let Some(device) = app.devices.get(device_index) else {
        frame.render_widget(
            Paragraph::new("Selected device is no longer available."),
            inner,
        );
        return;
    };

    let mut lines = vec![
        Line::from(vec![
            Span::styled("Device: ", bold(Style::default().fg(ACCENT))),
            Span::styled(shorten(&device.name, 52), bold(Style::default())),
            Span::raw(format!("  [{}]", device.bus)),
        ]),
        Line::from(format!(
            "Path: {}   {} ({} B)   sector {} B",
            device.raw_path,
            human_bytes(device.size_bytes),
            grouped_u64(device.size_bytes),
            device.sector_size
        )),
        Line::from(format!("Volumes: {}", volume_details(device))),
        Line::from(""),
        Line::from(if occupied_only {
            "Only allocated filesystem blocks and metadata are rewritten unchanged."
        } else {
            "Every byte is read, written back unchanged in place, and flushed."
        }),
        Line::from("Mounted volumes are unmounted first; never unplug the device during refresh."),
        Line::from(Span::styled(
            "Back up important data first. Refresh cannot repair already-corrupt data.",
            Style::default().fg(WARN),
        )),
        Line::from(""),
    ];

    let verify_style = if verify {
        bold(Style::default().fg(OK))
    } else {
        bold(Style::default().fg(WARN))
    };
    let verify_style = if focus == OptionFocus::Verify {
        verify_style.add_modifier(Modifier::UNDERLINED)
    } else {
        verify_style
    };
    lines.push(Line::from(vec![
        Span::styled(
            format!(
                "{}[{}] Verify readback (recommended)  ",
                option_marker(focus == OptionFocus::Verify),
                if verify { "x" } else { " " }
            ),
            verify_style,
        ),
        Span::styled("Space toggles", Style::default().fg(MUTED)),
    ]));

    let occupied_style = if occupied_only {
        bold(Style::default().fg(OK))
    } else {
        bold(Style::default().fg(WARN))
    };
    let occupied_style = if focus == OptionFocus::OccupiedOnly {
        occupied_style.add_modifier(Modifier::UNDERLINED)
    } else {
        occupied_style
    };
    lines.push(Line::from(vec![
        Span::styled(
            format!(
                "{}[{}] Only occupied blocks (skip free space)",
                option_marker(focus == OptionFocus::OccupiedOnly),
                if occupied_only { "x" } else { " " }
            ),
            occupied_style,
        ),
        Span::raw("  "),
        Span::styled("V/O toggle", Style::default().fg(MUTED)),
    ]));
    lines.push(Line::from(
        "    Allocated blocks and metadata only; free space is skipped.",
    ));
    lines.push(Line::from(
        "    Supported: FAT12/16/32, exFAT, NTFS, ext2/3/4 (no meta_bg/bigalloc)",
    ));
    lines.push(Line::from(if occupied_only {
        if verify {
            "Occupied + verify: read/rewrite/hash, flush, re-read occupied chunks."
        } else {
            "Occupied only: read + rewrite + flush; free space and readback skipped."
        }
    } else if verify {
        "Full device: read + rewrite + hash, flush, re-read all chunks (~3x I/O)."
    } else {
        "Full device: read + rewrite + flush (~2x I/O); no readback."
    }));
    lines.push(Line::from(""));
    lines.push(Line::from(format!(
        "Chunk size: {}   Mode: {}",
        human_bytes(DEFAULT_CHUNK_SIZE),
        mode_label(verify, occupied_only)
    )));

    frame.render_widget(
        Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false }),
        inner,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_confirm(
    frame: &mut Frame,
    inner: Rect,
    app: &App,
    device_index: usize,
    verify: bool,
    occupied_only: bool,
    input: &str,
    error: Option<&str>,
) {
    let Some(device) = app.devices.get(device_index) else {
        frame.render_widget(
            Paragraph::new("Selected device is no longer available."),
            inner,
        );
        return;
    };

    let armed = input == "REFRESH";
    let mut lines = vec![
        Line::from(Span::styled(
            if occupied_only {
                "IN-PLACE REWRITE: allocated blocks are read and written back unchanged; no data is erased or replaced."
            } else {
                "IN-PLACE REWRITE: every byte is read and written back unchanged; no data is erased or replaced."
            },
            bold(Style::default().fg(WARN)),
        )),
        Line::from(""),
        Line::from(vec![
            Span::styled("Device: ", bold(Style::default().fg(ACCENT))),
            Span::styled(shorten(&device.name, 52), bold(Style::default())),
        ]),
        Line::from(format!(
            "Path: {}   Capacity: {} ({} bytes)",
            device.raw_path,
            human_bytes(device.size_bytes),
            grouped_u64(device.size_bytes)
        )),
        Line::from(format!("Volumes: {}", volume_details(device))),
        Line::from(format!("Mode: {}", mode_label(verify, occupied_only))),
        Line::from(if occupied_only {
            "Only filesystem-allocated blocks and metadata will be rewritten; free space is skipped."
        } else {
            "Every byte on the device will be rewritten in place."
        }),
        Line::from(""),
        Line::from(Span::styled(
            "Mounted volumes will be unmounted first. An error, power loss, or unplug during the rewrite can corrupt files; keep backups.",
            Style::default().fg(WARN),
        )),
        Line::from(""),
        Line::from("Type REFRESH in capitals to arm the refresh:"),
        Line::from(vec![
            Span::styled("> ", bold(Style::default().fg(ACCENT))),
            Span::styled(
                input.to_string(),
                bold(Style::default().fg(if armed { OK } else { Color::Reset })),
            ),
            Span::styled("█", Style::default().fg(ACCENT)),
        ]),
    ];
    if let Some(error) = error {
        lines.push(Line::from(Span::styled(
            error.to_string(),
            Style::default().fg(ERROR),
        )));
    } else if armed {
        lines.push(Line::from(Span::styled(
            "READY — press Enter to start.",
            bold(Style::default().fg(OK)),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            "Not armed yet.",
            Style::default().fg(MUTED),
        )));
    }

    frame.render_widget(
        Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false }),
        inner,
    );
}

fn phase_description(phase: RefreshPhase, verify: bool, occupied_only: bool) -> String {
    match phase {
        RefreshPhase::Preparing => {
            "Preparing device: unmounting volumes, locking, and opening raw device...".to_string()
        }
        RefreshPhase::Scanning => {
            "Scanning filesystem allocation tables (read-only; no bytes written)...".to_string()
        }
        RefreshPhase::Refreshing if occupied_only && verify => {
            "Refreshing occupied blocks: reading, hashing, writing identical bytes back (pass 1 of 2)"
                .to_string()
        }
        RefreshPhase::Refreshing if occupied_only => {
            "Refreshing occupied blocks: reading and writing identical bytes back (single pass)"
                .to_string()
        }
        RefreshPhase::Refreshing if verify => {
            "Refreshing: reading, hashing, writing identical bytes back (pass 1 of 2)".to_string()
        }
        RefreshPhase::Refreshing => {
            "Refreshing: reading and writing identical bytes back (single pass)".to_string()
        }
        RefreshPhase::Verifying if occupied_only => {
            "Verifying occupied blocks: re-reading every planned chunk and comparing hashes (pass 2 of 2)"
                .to_string()
        }
        RefreshPhase::Verifying => {
            "Verifying: re-reading every chunk and comparing hashes (pass 2 of 2)".to_string()
        }
        RefreshPhase::Finishing => {
            "Finishing: flushing writes and releasing the device...".to_string()
        }
    }
}

fn phase_progress(progress: Option<&RefreshProgress>, size_bytes: u64) -> (u64, u64, f64) {
    let total = progress
        .map(|progress| progress.bytes_total)
        .filter(|total| *total > 0)
        .unwrap_or(size_bytes);
    let done = progress
        .map(|progress| progress.bytes_done.min(total))
        .unwrap_or(0);
    let fraction = if total == 0 {
        0.0
    } else {
        (done as f64 / total as f64).clamp(0.0, 1.0)
    };
    (done, total, fraction)
}

#[allow(clippy::too_many_arguments)]
fn render_running(
    frame: &mut Frame,
    inner: Rect,
    device: &DeviceInfo,
    verify: bool,
    occupied_only: bool,
    phase: RefreshPhase,
    progress: Option<&RefreshProgress>,
    cancel_requested: bool,
    started: std::time::Instant,
) {
    let sections = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(3),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .split(inner);

    let scanning = phase == RefreshPhase::Scanning;
    let (done, total, fraction) = if scanning {
        (0, 0, 0.0)
    } else {
        phase_progress(progress, device.size_bytes)
    };
    let phase_style = bold(Style::default().fg(if cancel_requested { WARN } else { ACCENT }));
    let summary = vec![
        Line::from(vec![
            Span::styled("Device: ", bold(Style::default().fg(ACCENT))),
            Span::raw(shorten(&device.name, 44)),
            Span::raw(format!(
                "  ({}, {})",
                device.bus,
                human_bytes(device.size_bytes)
            )),
        ]),
        Line::from(format!("Mode: {}", mode_label(verify, occupied_only))),
        Line::from(vec![
            Span::styled(format!("Phase: {}  ", phase.label()), phase_style),
            Span::raw(phase_description(phase, verify, occupied_only)),
        ]),
    ];
    frame.render_widget(
        Paragraph::new(Text::from(summary)).wrap(Wrap { trim: true }),
        sections[0],
    );

    let gauge_label = if scanning {
        "Scanning filesystem allocation tables...".to_string()
    } else if progress.is_some() {
        if occupied_only {
            format!(
                "{}: {:.1}%  {} of {} occupied",
                phase.label(),
                fraction * 100.0,
                human_bytes(done),
                human_bytes(total)
            )
        } else {
            format!(
                "{}: {:.1}%  {} of {}",
                phase.label(),
                fraction * 100.0,
                human_bytes(done),
                human_bytes(total)
            )
        }
    } else {
        "Preparing...".to_string()
    };
    let gauge_style = if cancel_requested {
        Style::default().fg(WARN)
    } else {
        Style::default().fg(ACCENT)
    };
    let gauge = Gauge::default()
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Phase progress "),
        )
        .gauge_style(gauge_style)
        .ratio(fraction)
        .label(gauge_label);
    frame.render_widget(gauge, sections[1]);

    let elapsed = progress
        .map(|p| p.elapsed)
        .unwrap_or_else(|| started.elapsed());
    let phase_elapsed = progress.map(|p| p.phase_elapsed).unwrap_or_default();
    let speed = progress
        .map(|_| throughput(done, phase_elapsed))
        .unwrap_or_else(|| "--".to_string());
    let remaining = total.saturating_sub(done);
    let eta_text = if scanning {
        "--".to_string()
    } else {
        match progress {
            Some(_) => eta(remaining, done, phase_elapsed)
                .map(human_duration)
                .unwrap_or_else(|| "--".to_string()),
            None => "--".to_string(),
        }
    };
    let chunk_text = match progress {
        Some(progress) => format!("{}/{}", progress.chunks_done, progress.chunks_total),
        None if occupied_only => "0/?".to_string(),
        None => format!("0/{}", device.size_bytes.div_ceil(DEFAULT_CHUNK_SIZE)),
    };
    let refreshed = progress.map(|p| p.bytes_refreshed).unwrap_or(0);
    let verified = progress.map(|p| p.bytes_verified).unwrap_or(0);
    let offset = progress.map(|p| p.current_offset).unwrap_or(0);
    let stats = vec![
        Line::from(format!(
            "Elapsed: {}   Speed: {}   ETA: {}   Phase chunks: {}",
            human_duration(elapsed),
            speed,
            eta_text,
            chunk_text
        )),
        Line::from(format!(
            "Refreshed: {}   Verified: {}",
            human_bytes(refreshed),
            human_bytes(verified)
        )),
        Line::from(format!(
            "Current offset: {} bytes   Chunk size: {}",
            grouped_u64(offset),
            human_bytes(DEFAULT_CHUNK_SIZE)
        )),
        Line::from(""),
    ];
    let mut notes = stats;
    if cancel_requested {
        notes.push(Line::from(Span::styled(
            "Cancellation requested: the current chunk will finish, writes will be flushed, and the device will be released safely.",
            bold(Style::default().fg(WARN)),
        )));
    } else if scanning {
        notes.push(Line::from(Span::styled(
            "Reading filesystem allocation metadata; no bytes are written during this scan. Esc requests cancellation.",
            Style::default().fg(MUTED),
        )));
    } else if phase == RefreshPhase::Preparing {
        notes.push(Line::from(Span::styled(
            "Unmounting and locking can take several seconds. Esc requests cancellation.",
            Style::default().fg(MUTED),
        )));
    } else {
        notes.push(Line::from(Span::styled(
            "Cancellation is honored between chunks; the current chunk always finishes and is flushed.",
            Style::default().fg(MUTED),
        )));
    }
    frame.render_widget(
        Paragraph::new(Text::from(notes)).wrap(Wrap { trim: false }),
        sections[3],
    );
}

#[allow(clippy::too_many_arguments)]
fn render_finished(
    frame: &mut Frame,
    inner: Rect,
    device: &DeviceInfo,
    verify: bool,
    occupied_only: bool,
    result: &Result<RefreshCompletion, String>,
    notes: &[String],
    elapsed: std::time::Duration,
    progress: Option<&RefreshProgress>,
) {
    let mut lines = vec![
        Line::from(vec![
            Span::styled("Device: ", bold(Style::default().fg(ACCENT))),
            Span::raw(shorten(&device.name, 50)),
            Span::raw(format!(
                "  ({}, {})",
                device.bus,
                human_bytes(device.size_bytes)
            )),
        ]),
        Line::from(""),
    ];

    match result {
        Ok(RefreshCompletion::Completed(outcome)) => {
            lines.push(Line::from(Span::styled(
                "REFRESH COMPLETE",
                bold(Style::default().fg(OK)),
            )));
            lines.push(Line::from(match (occupied_only, outcome.verified) {
                (true, true) => {
                    "All occupied filesystem blocks were rewritten in place and verified by readback."
                }
                (true, false) => {
                    "All occupied filesystem blocks were rewritten in place. Verification was not requested."
                }
                (false, true) => "All bytes were rewritten in place and verified by readback.",
                (false, false) => {
                    "All bytes were rewritten in place. Verification was not requested."
                }
            }));
            lines.push(Line::from(""));
            lines.extend(outcome_lines(outcome, elapsed, verify));
        }
        Ok(RefreshCompletion::Cancelled {
            bytes_refreshed,
            bytes_verified,
            chunks_done,
            chunks_total,
            phase,
        }) => {
            lines.push(Line::from(Span::styled(
                "CANCELLED SAFELY",
                bold(Style::default().fg(WARN)),
            )));
            let description = match phase {
                RefreshPhase::Refreshing => {
                    "Stopped between chunks and flushed the bytes written so far. The device was NOT fully refreshed."
                }
                RefreshPhase::Verifying => {
                    "The rewrite pass finished, but verification stopped early. Run the refresh again to verify every planned chunk."
                }
                RefreshPhase::Scanning => {
                    "Stopped during the allocation scan before any bytes were written."
                }
                _ => "Stopped before completion. The device was released safely.",
            };
            lines.push(Line::from(description));
            lines.push(Line::from(""));
            lines.push(Line::from(format!(
                "Phase reached: {}   Chunks processed: {}/{}",
                phase.label(),
                chunks_done,
                chunks_total
            )));
            lines.push(Line::from(format!(
                "Bytes refreshed: {}   Bytes verified: {}",
                human_bytes(*bytes_refreshed),
                human_bytes(*bytes_verified)
            )));
            lines.push(Line::from(format!("Elapsed: {}", human_duration(elapsed))));
        }
        Err(message) => {
            lines.push(Line::from(Span::styled(
                "REFRESH FAILED",
                bold(Style::default().fg(ERROR)),
            )));
            lines.push(Line::from(message.clone()));
            lines.push(Line::from(""));
            if let Some(progress) = progress {
                lines.push(Line::from(format!(
                    "Last progress: {} — {} refreshed, {} verified, {:.1}% of phase",
                    progress.phase.label(),
                    human_bytes(progress.bytes_refreshed),
                    human_bytes(progress.bytes_verified),
                    progress.fraction() * 100.0
                )));
            }
            lines.push(Line::from(format!(
                "Elapsed before failure: {}",
                human_duration(elapsed)
            )));
            lines.push(Line::from(
                "No further writes were attempted after the error was detected.",
            ));
        }
    }

    if !notes.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Device notes:",
            bold(Style::default().fg(ACCENT)),
        )));
        for note in notes {
            lines.push(Line::from(format!("- {note}")));
        }
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        match result {
            Ok(RefreshCompletion::Completed(_)) => "The raw device is closed and released. You can remove it when ready.",
            Ok(RefreshCompletion::Cancelled { .. }) => "The raw device is closed and released. Check the drive is present before reusing it.",
            Err(_) => "The device was released. Check that the drive still appears and that your files are readable.",
        },
        Style::default().fg(MUTED),
    )));

    frame.render_widget(
        Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false }),
        inner,
    );
}

fn outcome_lines(
    outcome: &RefreshOutcome,
    elapsed: std::time::Duration,
    verify: bool,
) -> Vec<Line<'static>> {
    vec![
        Line::from(format!(
            "Bytes refreshed: {} ({} bytes)",
            human_bytes(outcome.bytes_refreshed),
            grouped_u64(outcome.bytes_refreshed)
        )),
        Line::from(if outcome.verified {
            format!(
                "Bytes verified: {} ({} bytes)",
                human_bytes(outcome.bytes_verified),
                grouped_u64(outcome.bytes_verified)
            )
        } else {
            "Bytes verified: not requested".to_string()
        }),
        Line::from(format!(
            "Chunks processed: {} x {}",
            outcome.chunks_total,
            human_bytes(DEFAULT_CHUNK_SIZE)
        )),
        Line::from(format!(
            "Elapsed: {}   Average speed: {}",
            human_duration(elapsed),
            throughput(outcome.bytes_refreshed, elapsed)
        )),
        Line::from(if verify {
            "Readback verification matched pass-1 hashes for every planned chunk."
        } else {
            "Verification was disabled; data was rewritten but not read back."
        }),
    ]
}

fn footer_hints(app: &App) -> &'static str {
    match &app.screen {
        Screen::Loading => "Please wait   Q Quit",
        Screen::DeviceList => "Up/Down or J/K Select   Enter Review   R Rescan   Q Quit",
        Screen::Options { .. } => {
            "Up/Down Select   Space Toggle   Enter Continue   Esc Back   Q Quit"
        }
        Screen::Confirm { .. } => {
            "Type REFRESH   Backspace Delete   Enter Start   Esc Back   Ctrl+C Quit"
        }
        Screen::Running {
            cancel_requested: true,
            ..
        } => "Cancelling safely after the current chunk... please wait",
        Screen::Running { .. } => "Esc / Q / Ctrl+C Request safe cancel after current chunk",
        Screen::Finished { .. } => "Enter Rescan   Q Quit",
    }
}

fn render_footer(frame: &mut Frame, area: Rect, app: &App) {
    let notice = devices::privilege_notice();
    let first = match notice {
        Some(notice) if !matches!(app.screen, Screen::Running { .. } | Screen::Finished { .. }) => {
            Line::from(Span::styled(
                format!("! {notice}"),
                bold(Style::default().fg(WARN)),
            ))
        }
        _ => Line::from(""),
    };
    let hints = Line::from(Span::styled(footer_hints(app), Style::default().fg(MUTED)));
    frame.render_widget(Paragraph::new(Text::from(vec![first, hints])), area);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::app::FinishedReport;
    use crate::format::percent;
    use crate::model::VolumeInfo;

    fn sample_device() -> DeviceInfo {
        DeviceInfo {
            id: "2".into(),
            name: "Generic STORAGE DEVICE".into(),
            bus: "USB".into(),
            size_bytes: 62_239_276_544,
            sector_size: 512,
            raw_path: r"\\.\PhysicalDrive2".into(),
            volumes: vec![VolumeInfo {
                device: "D:".into(),
                label: "CAMERA".into(),
                file_system: "exFAT".into(),
                mount_points: vec![r"D:\".into()],
                lock_paths: vec![r"\\?\Volume{abc}\".into()],
                offset_bytes: 1_048_576,
                size_bytes: 62_238_227_968,
            }],
        }
    }

    fn progress(phase: RefreshPhase) -> RefreshProgress {
        let verifying = phase == RefreshPhase::Verifying;
        RefreshProgress {
            phase,
            bytes_done: 8192,
            bytes_total: 16_384,
            chunks_done: 2,
            chunks_total: 4,
            bytes_refreshed: if verifying { 16_384 } else { 8_192 },
            bytes_verified: if verifying { 8_192 } else { 0 },
            current_offset: 8192,
            elapsed: Duration::from_secs(2),
            phase_elapsed: Duration::from_secs(1),
        }
    }

    fn draw(app: &App, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| render(frame, app)).unwrap();
        let buffer = terminal.backend().buffer();
        let mut lines = Vec::new();
        for y in 0..buffer.area.height {
            let mut line = String::new();
            for x in 0..buffer.area.width {
                line.push_str(buffer[(x, y)].symbol());
            }
            lines.push(line.trim_end().to_string());
        }
        lines.join("\n")
    }

    #[test]
    fn renders_device_list_with_selection_and_hints() {
        let device = sample_device();
        let mut app = App::for_tests(Screen::DeviceList, vec![device]);
        let text = draw(&app, 100, 28);
        assert!(text.contains("FlashRefresh"));
        assert!(text.contains("Generic STORAGE DEVICE"));
        assert!(text.contains("58.0 GiB"));
        assert!(text.contains("CAMERA (exFAT)"));
        assert!(text.contains("Mounted"));
        assert!(text.contains("Enter Review"));
        assert!(text.contains("R Rescan"));

        app.selected = 0;
        assert_eq!(state_label(&app.devices[0]), "Mounted");
        assert_eq!(volume_summary(&app.devices[0]), "CAMERA (exFAT)");
    }

    #[test]
    fn renders_empty_and_scan_error_states() {
        let app = App::for_tests(Screen::DeviceList, vec![]);
        let text = draw(&app, 100, 28);
        assert!(text.contains("No removable flash media detected"));
        assert!(text.contains("press R to rescan"));

        let mut app = App::for_tests(Screen::DeviceList, vec![]);
        app.scan_error = Some("PowerShell disk query failed: access denied".into());
        let text = draw(&app, 100, 28);
        assert!(text.contains("Device detection failed"));
        assert!(text.contains("PowerShell disk query failed"));
        assert!(text.contains("Press R to rescan"));
    }

    #[test]
    fn renders_options_with_verify_toggle_and_volume_details() {
        let app = App::for_tests(
            Screen::Options {
                device_index: 0,
                verify: true,
                occupied_only: false,
                focus: OptionFocus::Verify,
            },
            vec![sample_device()],
        );
        let text = draw(&app, 110, 30);
        assert!(text.contains("Generic STORAGE DEVICE"));
        assert!(text.contains("[x] Verify readback"));
        assert!(text.contains("Full device"));
        assert!(text.contains("Only occupied blocks"));
        assert!(text.contains("CAMERA (exFAT) mounted at D:\\"));
        assert!(text.contains("Back up important data first"));
        assert!(text.contains("Up/Down Select"));

        let app = App::for_tests(
            Screen::Options {
                device_index: 0,
                verify: false,
                occupied_only: false,
                focus: OptionFocus::Verify,
            },
            vec![sample_device()],
        );
        let text = draw(&app, 110, 30);
        assert!(text.contains("[ ] Verify readback"));
        assert!(text.contains("Full device"));
        assert!(text.contains("no verification"));

        let app = App::for_tests(
            Screen::Options {
                device_index: 0,
                verify: true,
                occupied_only: true,
                focus: OptionFocus::OccupiedOnly,
            },
            vec![sample_device()],
        );
        let text = draw(&app, 110, 32);
        assert!(text.contains("> [x] Only occupied blocks"));
        assert!(text.contains("Occupied blocks + verify readback"));
        assert!(text.contains("Only allocated filesystem blocks"));
        assert!(text.contains("Supported: FAT12/16/32, exFAT, NTFS, ext2/3/4"));
        assert!(text.contains("Occupied + verify"));
    }

    #[test]
    fn renders_confirmation_states() {
        let app = App::for_tests(
            Screen::Confirm {
                device_index: 0,
                verify: true,
                occupied_only: false,
                input: "REF".into(),
                error: None,
            },
            vec![sample_device()],
        );
        let text = draw(&app, 110, 30);
        assert!(text.contains("IN-PLACE REWRITE"));
        assert!(text.contains("no data is erased or replaced"));
        assert!(!text.contains("DESTRUCTIVE"));
        assert!(text.contains("> REF"));
        assert!(text.contains("Not armed yet"));
        assert!(text.contains("Type REFRESH"));
        assert!(text.contains("62,239,276,544 bytes"));

        let app = App::for_tests(
            Screen::Confirm {
                device_index: 0,
                verify: true,
                occupied_only: false,
                input: "REFRESH".into(),
                error: None,
            },
            vec![sample_device()],
        );
        let text = draw(&app, 110, 30);
        assert!(text.contains("READY"));
        assert!(text.contains("press Enter to start"));

        let app = App::for_tests(
            Screen::Confirm {
                device_index: 0,
                verify: true,
                occupied_only: false,
                input: "refresh".into(),
                error: Some("Type REFRESH in capitals to start, or press Esc.".into()),
            },
            vec![sample_device()],
        );
        let text = draw(&app, 110, 30);
        assert!(text.contains("Type REFRESH in capitals"));
        assert!(!text.contains("READY"));

        let app = App::for_tests(
            Screen::Confirm {
                device_index: 0,
                verify: false,
                occupied_only: true,
                input: "REFRESH".into(),
                error: None,
            },
            vec![sample_device()],
        );
        let text = draw(&app, 110, 32);
        assert!(text.contains("Occupied blocks only (no verification)"));
        assert!(text.contains("Only filesystem-allocated blocks"));
        assert!(text.contains("free space is skipped"));
    }

    #[test]
    fn renders_running_prepare_and_progress_states() {
        let cancel = Arc::new(AtomicBool::new(false));
        let app = App::for_tests(
            Screen::Running {
                device: sample_device(),
                verify: true,
                occupied_only: false,
                phase: RefreshPhase::Preparing,
                progress: None,
                cancel_requested: false,
                started: Instant::now(),
                cancel: cancel.clone(),
            },
            vec![sample_device()],
        );
        let text = draw(&app, 110, 30);
        assert!(text.contains("Preparing"));
        assert!(text.contains("Preparing..."));
        assert!(text.contains("unmounting volumes"));
        assert!(text.contains("Request safe cancel"));

        let app = App::for_tests(
            Screen::Running {
                device: sample_device(),
                verify: true,
                occupied_only: false,
                phase: RefreshPhase::Verifying,
                progress: Some(progress(RefreshPhase::Verifying)),
                cancel_requested: false,
                started: Instant::now(),
                cancel,
            },
            vec![sample_device()],
        );
        let text = draw(&app, 110, 30);
        assert!(text.contains("Verifying"));
        assert!(text.contains("pass 2 of 2"));
        assert!(
            text.contains("Verifying: 50.0%  8.0 KiB of 16.0 KiB"),
            "phase progress should use the device capacity: {text}"
        );
        assert!(text.contains("Refreshed: 16.0 KiB"));
        assert!(text.contains("Verified: 8.0 KiB"));
        assert!(!text.contains("32.0 KiB"));
        assert!(!text.contains("total work"));
        assert!(text.contains("Chunks processed") || text.contains("Phase chunks: 2/4"));

        let app = App::for_tests(
            Screen::Running {
                device: sample_device(),
                verify: true,
                occupied_only: false,
                phase: RefreshPhase::Refreshing,
                progress: Some(progress(RefreshPhase::Refreshing)),
                cancel_requested: true,
                started: Instant::now(),
                cancel: Arc::new(AtomicBool::new(true)),
            },
            vec![sample_device()],
        );
        let text = draw(&app, 110, 30);
        assert!(text.contains("Cancellation requested"));
        assert!(text.contains("Cancelling safely"));
        assert!(text.contains("will be flushed"));

        let app = App::for_tests(
            Screen::Running {
                device: sample_device(),
                verify: true,
                occupied_only: true,
                phase: RefreshPhase::Scanning,
                progress: None,
                cancel_requested: false,
                started: Instant::now(),
                cancel: Arc::new(AtomicBool::new(false)),
            },
            vec![sample_device()],
        );
        let text = draw(&app, 120, 30);
        assert!(text.contains("Scanning"));
        assert!(text.contains("allocation tables"));
        assert!(text.contains("no bytes are written"));
        assert!(text.contains("Occupied blocks + verify readback"));
        assert!(text.contains("Scanning filesystem allocation tables..."));

        let app = App::for_tests(
            Screen::Running {
                device: sample_device(),
                verify: true,
                occupied_only: true,
                phase: RefreshPhase::Refreshing,
                progress: Some(progress(RefreshPhase::Refreshing)),
                cancel_requested: false,
                started: Instant::now(),
                cancel: Arc::new(AtomicBool::new(false)),
            },
            vec![sample_device()],
        );
        let text = draw(&app, 120, 30);
        assert!(text.contains("Refreshing occupied blocks"));
        assert!(text.contains("Refreshing: 50.0%  8.0 KiB of 16.0 KiB"));
        assert!(text.contains("Occupied blocks + verify readback"));
    }

    #[test]
    fn progress_bar_is_bounded_by_device_capacity() {
        let device = sample_device();
        let half = device.size_bytes / 2;
        let progress = RefreshProgress {
            phase: RefreshPhase::Verifying,
            bytes_done: half,
            bytes_total: device.size_bytes,
            chunks_done: 2,
            chunks_total: 4,
            bytes_refreshed: device.size_bytes,
            bytes_verified: half,
            current_offset: half,
            elapsed: Duration::from_secs(10),
            phase_elapsed: Duration::from_secs(5),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let app = App::for_tests(
            Screen::Running {
                device: device.clone(),
                verify: true,
                occupied_only: false,
                phase: RefreshPhase::Verifying,
                progress: Some(progress),
                cancel_requested: false,
                started: Instant::now(),
                cancel,
            },
            vec![device],
        );
        let text = draw(&app, 120, 30);
        assert!(text.contains("Phase progress"), "{text}");
        assert!(
            text.contains("Verifying: 50.0%  29.0 GiB of 58.0 GiB"),
            "{text}"
        );
        assert!(text.contains("Refreshed: 58.0 GiB"), "{text}");
        assert!(text.contains("Verified: 29.0 GiB"), "{text}");
        assert!(!text.contains("116.0 GiB"), "{text}");
        assert!(!text.contains("total work"), "{text}");
    }

    #[test]
    fn renders_finished_success_cancel_and_error() {
        let outcome = RefreshOutcome {
            bytes_refreshed: 16_384,
            bytes_verified: 16_384,
            verified: true,
            chunks_total: 4,
            elapsed: Duration::from_secs(3),
        };
        let report = FinishedReport {
            result: Ok(RefreshCompletion::Completed(outcome)),
            notes: vec!["Remounted /dev/disk4 and its volumes.".into()],
            elapsed: Duration::from_secs(3),
        };
        let app = App::for_tests(
            Screen::Finished {
                device: sample_device(),
                verify: true,
                occupied_only: false,
                report,
                progress: None,
            },
            vec![sample_device()],
        );
        let text = draw(&app, 110, 32);
        assert!(text.contains("REFRESH COMPLETE"));
        assert!(text.contains("verified by readback"));
        assert!(text.contains("16.0 KiB"));
        assert!(text.contains("Remounted /dev/disk4"));
        assert!(text.contains("Enter Rescan"));

        let report = FinishedReport {
            result: Ok(RefreshCompletion::Cancelled {
                bytes_refreshed: 8192,
                bytes_verified: 0,
                chunks_done: 2,
                chunks_total: 4,
                phase: RefreshPhase::Refreshing,
            }),
            notes: vec![],
            elapsed: Duration::from_millis(500),
        };
        let app = App::for_tests(
            Screen::Finished {
                device: sample_device(),
                verify: true,
                occupied_only: false,
                report,
                progress: None,
            },
            vec![sample_device()],
        );
        let text = draw(&app, 110, 32);
        assert!(text.contains("CANCELLED SAFELY"));
        assert!(text.contains("NOT fully refreshed"));
        assert!(text.contains("Chunks processed: 2/4"));

        let report = FinishedReport {
            result: Err("write failed at byte offset 4096: device disconnected".into()),
            notes: vec!["Device notes".into()],
            elapsed: Duration::from_secs(1),
        };
        let app = App::for_tests(
            Screen::Finished {
                device: sample_device(),
                verify: true,
                occupied_only: false,
                report,
                progress: Some(progress(RefreshPhase::Refreshing)),
            },
            vec![sample_device()],
        );
        let text = draw(&app, 110, 32);
        assert!(text.contains("REFRESH FAILED"));
        assert!(text.contains("write failed at byte offset 4096"));
        assert!(text.contains("Last progress: Refreshing"));
        assert!(text.contains("No further writes were attempted"));
        assert!(text.contains("Device notes"));

        let report = FinishedReport {
            result: Ok(RefreshCompletion::Completed(RefreshOutcome {
                bytes_refreshed: 16_384,
                bytes_verified: 0,
                verified: false,
                chunks_total: 4,
                elapsed: Duration::from_secs(2),
            })),
            notes: vec![],
            elapsed: Duration::from_secs(2),
        };
        let app = App::for_tests(
            Screen::Finished {
                device: sample_device(),
                verify: false,
                occupied_only: true,
                report,
                progress: None,
            },
            vec![sample_device()],
        );
        let text = draw(&app, 120, 32);
        assert!(text.contains("All occupied filesystem blocks were rewritten"));
        assert!(text.contains("Verification was not requested"));

        let report = FinishedReport {
            result: Ok(RefreshCompletion::Cancelled {
                bytes_refreshed: 0,
                bytes_verified: 0,
                chunks_done: 0,
                chunks_total: 0,
                phase: RefreshPhase::Scanning,
            }),
            notes: vec![],
            elapsed: Duration::from_millis(100),
        };
        let app = App::for_tests(
            Screen::Finished {
                device: sample_device(),
                verify: true,
                occupied_only: true,
                report,
                progress: None,
            },
            vec![sample_device()],
        );
        let text = draw(&app, 120, 32);
        assert!(text.contains("CANCELLED SAFELY"));
        assert!(text.contains("allocation scan before any bytes were written"));
    }

    #[test]
    fn occupied_options_and_confirm_fit_minimum_terminal() {
        let app = App::for_tests(
            Screen::Options {
                device_index: 0,
                verify: true,
                occupied_only: true,
                focus: OptionFocus::OccupiedOnly,
            },
            vec![sample_device()],
        );
        let text = draw(&app, 80, 24);
        assert!(text.contains("Only occupied blocks"), "{text}");
        assert!(text.contains("Supported: FAT12/16/32"), "{text}");
        assert!(text.contains("Occupied blocks + verify readback"), "{text}");
        assert!(text.contains("Chunk size"), "{text}");

        let app = App::for_tests(
            Screen::Confirm {
                device_index: 0,
                verify: true,
                occupied_only: true,
                input: "REFRESH".into(),
                error: None,
            },
            vec![sample_device()],
        );
        let text = draw(&app, 80, 24);
        assert!(text.contains("Occupied blocks + verify readback"), "{text}");
        assert!(text.contains("Type REFRESH"), "{text}");
        assert!(text.contains("READY"), "{text}");
    }

    #[test]
    fn renders_too_small_notice() {
        let app = App::for_tests(Screen::DeviceList, vec![sample_device()]);
        let text = draw(&app, 60, 15);
        assert!(text.contains("Terminal too small"));
        assert!(text.contains("80 x 24"));
        assert!(!text.contains("Generic STORAGE DEVICE"));
    }

    #[test]
    fn formats_helpers() {
        let mut device = sample_device();
        device.volumes.clear();
        assert_eq!(volume_summary(&device), "No volumes (raw)");
        assert_eq!(state_label(&device), "Raw");
        device.volumes = vec![
            VolumeInfo {
                device: "/dev/sdb1".into(),
                label: String::new(),
                file_system: String::new(),
                mount_points: vec![],
                lock_paths: vec![],
                offset_bytes: 0,
                size_bytes: 0,
            },
            VolumeInfo {
                device: "/dev/sdb2".into(),
                label: "DATA".into(),
                file_system: "vfat".into(),
                mount_points: vec!["/media/data".into()],
                lock_paths: vec![],
                offset_bytes: 0,
                size_bytes: 0,
            },
        ];
        assert_eq!(volume_summary(&device), "Volume +1");
        assert_eq!(state_label(&device), "Mounted");
        assert_eq!(percent(1, 2), 50.0);
    }
}
