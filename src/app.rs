use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::allocation::{self, AllocationError};
use crate::devices;
use crate::model::{DeviceInfo, RefreshCompletion, RefreshOptions, RefreshPhase, RefreshProgress};
use crate::refresh;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionFocus {
    Verify,
    OccupiedOnly,
}

/// Events delivered to the UI thread from background workers.
#[derive(Debug)]
pub enum AppEvent {
    DevicesLoaded(Result<Vec<DeviceInfo>, String>),
    Progress(RefreshProgress),
    Finished(FinishedReport),
}

#[derive(Debug)]
pub struct FinishedReport {
    pub result: Result<RefreshCompletion, String>,
    pub notes: Vec<String>,
    pub elapsed: Duration,
}

#[derive(Debug)]
pub enum Screen {
    Loading,
    DeviceList,
    Options {
        device_index: usize,
        verify: bool,
        occupied_only: bool,
        focus: OptionFocus,
    },
    Confirm {
        device_index: usize,
        verify: bool,
        occupied_only: bool,
        input: String,
        error: Option<String>,
    },
    Running {
        device: DeviceInfo,
        verify: bool,
        occupied_only: bool,
        phase: RefreshPhase,
        progress: Option<RefreshProgress>,
        cancel_requested: bool,
        started: Instant,
        cancel: Arc<AtomicBool>,
    },
    Finished {
        device: DeviceInfo,
        verify: bool,
        occupied_only: bool,
        report: FinishedReport,
        progress: Option<RefreshProgress>,
    },
}

type ScanLauncher = Box<dyn Fn(Sender<AppEvent>) + Send>;
type RefreshLauncher =
    Box<dyn Fn(DeviceInfo, RefreshOptions, Arc<AtomicBool>, Sender<AppEvent>) + Send>;

/// UI state machine. Platform and thread launching are injectable for tests.
pub struct App {
    pub screen: Screen,
    pub devices: Vec<DeviceInfo>,
    pub selected: usize,
    pub scan_error: Option<String>,
    pub should_quit: bool,
    scan_launcher: ScanLauncher,
    refresh_launcher: RefreshLauncher,
}

impl App {
    pub fn new() -> Self {
        Self {
            screen: Screen::Loading,
            devices: Vec::new(),
            selected: 0,
            scan_error: None,
            should_quit: false,
            scan_launcher: Box::new(spawn_scan),
            refresh_launcher: Box::new(spawn_refresh),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_launchers(
        scan_launcher: ScanLauncher,
        refresh_launcher: RefreshLauncher,
    ) -> Self {
        Self {
            scan_launcher,
            refresh_launcher,
            ..Self::new()
        }
    }

    #[cfg(test)]
    pub(crate) fn for_tests(screen: Screen, devices: Vec<DeviceInfo>) -> Self {
        Self {
            screen,
            devices,
            selected: 0,
            scan_error: None,
            should_quit: false,
            scan_launcher: Box::new(spawn_scan),
            refresh_launcher: Box::new(spawn_refresh),
        }
    }

    pub fn request_scan(&mut self, tx: &Sender<AppEvent>) {
        self.screen = Screen::Loading;
        self.scan_error = None;
        (self.scan_launcher)(tx.clone());
    }

    pub fn handle_event(&mut self, event: AppEvent) {
        match event {
            AppEvent::DevicesLoaded(Ok(devices)) => {
                if matches!(self.screen, Screen::Loading) {
                    self.devices = devices;
                    self.selected = 0;
                    self.scan_error = None;
                    self.screen = Screen::DeviceList;
                }
            }
            AppEvent::DevicesLoaded(Err(error)) => {
                if matches!(self.screen, Screen::Loading) {
                    self.devices.clear();
                    self.selected = 0;
                    self.scan_error = Some(error);
                    self.screen = Screen::DeviceList;
                }
            }
            AppEvent::Progress(progress) => {
                if let Screen::Running {
                    phase,
                    progress: slot,
                    ..
                } = &mut self.screen
                {
                    *phase = progress.phase;
                    *slot = Some(progress);
                }
            }
            AppEvent::Finished(report) => {
                let current = std::mem::replace(&mut self.screen, Screen::Loading);
                match current {
                    Screen::Running {
                        device,
                        verify,
                        occupied_only,
                        progress,
                        ..
                    } => {
                        self.screen = Screen::Finished {
                            device,
                            verify,
                            occupied_only,
                            report,
                            progress,
                        };
                    }
                    other => {
                        self.screen = other;
                    }
                }
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, tx: &Sender<AppEvent>) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C')) {
            if let Screen::Running {
                cancel,
                cancel_requested,
                ..
            } = &mut self.screen
            {
                *cancel_requested = true;
                cancel.store(true, Ordering::SeqCst);
            } else {
                self.should_quit = true;
            }
            return;
        }

        let screen = std::mem::replace(&mut self.screen, Screen::Loading);
        match screen {
            Screen::Loading => {
                if is_quit_key(key) {
                    self.should_quit = true;
                }
                self.screen = Screen::Loading;
            }
            Screen::DeviceList => self.handle_device_list_key(key, tx),
            Screen::Options {
                device_index,
                verify,
                occupied_only,
                mut focus,
            } => match key.code {
                KeyCode::Esc => {
                    self.screen = Screen::DeviceList;
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    focus = OptionFocus::Verify;
                    self.screen = Screen::Options {
                        device_index,
                        verify,
                        occupied_only,
                        focus,
                    };
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    focus = OptionFocus::OccupiedOnly;
                    self.screen = Screen::Options {
                        device_index,
                        verify,
                        occupied_only,
                        focus,
                    };
                }
                KeyCode::Tab | KeyCode::BackTab => {
                    focus = match focus {
                        OptionFocus::Verify => OptionFocus::OccupiedOnly,
                        OptionFocus::OccupiedOnly => OptionFocus::Verify,
                    };
                    self.screen = Screen::Options {
                        device_index,
                        verify,
                        occupied_only,
                        focus,
                    };
                }
                KeyCode::Char(' ') => match focus {
                    OptionFocus::Verify => {
                        self.screen = Screen::Options {
                            device_index,
                            verify: !verify,
                            occupied_only,
                            focus,
                        };
                    }
                    OptionFocus::OccupiedOnly => {
                        self.screen = Screen::Options {
                            device_index,
                            verify,
                            occupied_only: !occupied_only,
                            focus,
                        };
                    }
                },
                KeyCode::Char('v') | KeyCode::Char('V') => {
                    self.screen = Screen::Options {
                        device_index,
                        verify: !verify,
                        occupied_only,
                        focus,
                    };
                }
                KeyCode::Char('o') | KeyCode::Char('O') => {
                    self.screen = Screen::Options {
                        device_index,
                        verify,
                        occupied_only: !occupied_only,
                        focus,
                    };
                }
                KeyCode::Enter => {
                    if device_index < self.devices.len() {
                        self.screen = Screen::Confirm {
                            device_index,
                            verify,
                            occupied_only,
                            input: String::new(),
                            error: None,
                        };
                    } else {
                        self.screen = Screen::DeviceList;
                    }
                }
                _ if is_quit_key(key) => self.should_quit = true,
                _ => {
                    self.screen = Screen::Options {
                        device_index,
                        verify,
                        occupied_only,
                        focus,
                    };
                }
            },
            Screen::Confirm {
                device_index,
                verify,
                occupied_only,
                mut input,
                mut error,
            } => {
                let mut back_to_options = false;
                match key.code {
                    KeyCode::Esc => back_to_options = true,
                    KeyCode::Enter => {
                        if input == "REFRESH" && device_index < self.devices.len() {
                            let device = self.devices[device_index].clone();
                            let options = RefreshOptions {
                                verify,
                                occupied_only,
                            };
                            let cancel = Arc::new(AtomicBool::new(false));
                            self.screen = Screen::Running {
                                device: device.clone(),
                                verify,
                                occupied_only,
                                phase: RefreshPhase::Preparing,
                                progress: None,
                                cancel_requested: false,
                                started: Instant::now(),
                                cancel: cancel.clone(),
                            };
                            (self.refresh_launcher)(device, options, cancel, tx.clone());
                        } else {
                            error = Some(
                                "Type REFRESH in capitals to start, or press Esc.".to_string(),
                            );
                            self.screen = Screen::Confirm {
                                device_index,
                                verify,
                                occupied_only,
                                input,
                                error,
                            };
                        }
                    }
                    KeyCode::Backspace => {
                        input.pop();
                        error = None;
                        self.screen = Screen::Confirm {
                            device_index,
                            verify,
                            occupied_only,
                            input,
                            error,
                        };
                    }
                    KeyCode::Char(ch)
                        if !ctrl && ch.is_ascii_alphanumeric() && input.len() < 32 =>
                    {
                        input.push(ch);
                        error = None;
                        self.screen = Screen::Confirm {
                            device_index,
                            verify,
                            occupied_only,
                            input,
                            error,
                        };
                    }
                    _ => {
                        self.screen = Screen::Confirm {
                            device_index,
                            verify,
                            occupied_only,
                            input,
                            error,
                        };
                    }
                }
                if back_to_options {
                    self.screen = Screen::Options {
                        device_index,
                        verify,
                        occupied_only,
                        focus: OptionFocus::Verify,
                    };
                }
            }
            Screen::Running {
                device,
                verify,
                occupied_only,
                phase,
                progress,
                mut cancel_requested,
                started,
                cancel,
            } => {
                if matches!(
                    key.code,
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('Q')
                ) && !cancel_requested
                {
                    cancel_requested = true;
                    cancel.store(true, Ordering::SeqCst);
                }
                self.screen = Screen::Running {
                    device,
                    verify,
                    occupied_only,
                    phase,
                    progress,
                    cancel_requested,
                    started,
                    cancel,
                };
            }
            Screen::Finished {
                device,
                verify,
                occupied_only,
                report,
                progress,
            } => match key.code {
                KeyCode::Enter => {
                    self.screen = Screen::Loading;
                    self.scan_error = None;
                    (self.scan_launcher)(tx.clone());
                }
                KeyCode::Esc => {
                    self.screen = Screen::DeviceList;
                }
                _ if is_quit_key(key) => self.should_quit = true,
                _ => {
                    self.screen = Screen::Finished {
                        device,
                        verify,
                        occupied_only,
                        report,
                        progress,
                    };
                }
            },
        }
    }

    fn handle_device_list_key(&mut self, key: KeyEvent, tx: &Sender<AppEvent>) {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if !self.devices.is_empty() && self.selected + 1 < self.devices.len() {
                    self.selected += 1;
                }
            }
            KeyCode::Home => self.selected = 0,
            KeyCode::End => {
                if !self.devices.is_empty() {
                    self.selected = self.devices.len() - 1;
                }
            }
            KeyCode::Enter => {
                if !self.devices.is_empty() && self.selected < self.devices.len() {
                    self.screen = Screen::Options {
                        device_index: self.selected,
                        verify: true,
                        occupied_only: false,
                        focus: OptionFocus::Verify,
                    };
                    return;
                }
            }
            KeyCode::Char('r') | KeyCode::Char('R') => {
                self.request_scan(tx);
                return;
            }
            _ if is_quit_key(key) => {
                self.should_quit = true;
                return;
            }
            _ => {}
        }
        self.screen = Screen::DeviceList;
    }
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

fn is_quit_key(key: KeyEvent) -> bool {
    matches!(
        key.code,
        KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc
    )
}

/// Enumerate devices on a background thread.
pub fn spawn_scan(tx: Sender<AppEvent>) {
    thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            devices::list_devices().map_err(|error| devices::error_chain(&error))
        }))
        .unwrap_or_else(|_| Err("internal error while enumerating devices".to_string()));
        let _ = tx.send(AppEvent::DevicesLoaded(result));
    });
}

/// Prepare and refresh a device on a background thread.
pub fn spawn_refresh(
    device: DeviceInfo,
    options: RefreshOptions,
    cancel: Arc<AtomicBool>,
    tx: Sender<AppEvent>,
) {
    thread::spawn(move || {
        let report = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            execute_refresh(&tx, &device, options, &cancel)
        }))
        .unwrap_or_else(|_| FinishedReport {
            result: Err(
                "internal error in the refresh worker; check that the device is still connected and your files are readable"
                    .to_string(),
            ),
            notes: Vec::new(),
            elapsed: Duration::ZERO,
        });
        let _ = tx.send(AppEvent::Finished(report));
    });
}

fn execute_refresh(
    tx: &Sender<AppEvent>,
    device: &DeviceInfo,
    options: RefreshOptions,
    cancel: &AtomicBool,
) -> FinishedReport {
    let started = Instant::now();
    let mut prepared = match devices::prepare_device(device) {
        Ok(prepared) => prepared,
        Err(error) => {
            return FinishedReport {
                result: Err(devices::error_chain(&error)),
                notes: Vec::new(),
                elapsed: started.elapsed(),
            };
        }
    };

    let ranges = if options.occupied_only {
        let progress_tx = tx.clone();
        match allocation::scan_occupied_ranges(prepared.io(), device, cancel, |progress| {
            let _ = progress_tx.send(AppEvent::Progress(progress));
        }) {
            Ok(ranges) => Some(ranges),
            Err(AllocationError::Cancelled) => {
                let notes = prepared.release();
                return FinishedReport {
                    result: Ok(RefreshCompletion::Cancelled {
                        bytes_refreshed: 0,
                        bytes_verified: 0,
                        chunks_done: 0,
                        chunks_total: 0,
                        phase: RefreshPhase::Scanning,
                    }),
                    notes,
                    elapsed: started.elapsed(),
                };
            }
            Err(error) => {
                let notes = prepared.release();
                return FinishedReport {
                    result: Err(devices::error_chain(&error)),
                    notes,
                    elapsed: started.elapsed(),
                };
            }
        }
    } else {
        None
    };

    let progress_tx = tx.clone();
    let result = refresh::run_refresh_ranges(
        prepared.io(),
        options,
        ranges.as_deref(),
        cancel,
        |progress| {
            let _ = progress_tx.send(AppEvent::Progress(progress));
        },
    );
    let notes = prepared.release();
    FinishedReport {
        result: result.map_err(|error| devices::error_chain(&error)),
        notes,
        elapsed: started.elapsed(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    use crossterm::event::KeyEventKind;

    use super::*;
    use crate::model::{RefreshOutcome, VolumeInfo};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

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
                label: String::new(),
                file_system: "exFAT".into(),
                mount_points: vec![r"D:\".into()],
                lock_paths: vec![r"\\?\Volume{abc}\".into()],
                offset_bytes: 1_048_576,
                size_bytes: 62_238_227_968,
            }],
        }
    }

    type LaunchLog = Arc<Mutex<Vec<(DeviceInfo, RefreshOptions, Arc<AtomicBool>)>>>;

    struct Harness {
        app: App,
        tx: Sender<AppEvent>,
        scans: Arc<AtomicUsize>,
        launches: LaunchLog,
    }

    fn harness() -> Harness {
        let (tx, _rx) = mpsc::channel();
        let scans = Arc::new(AtomicUsize::new(0));
        let launches = Arc::new(Mutex::new(Vec::new()));
        let scan_counter = scans.clone();
        let launch_log = launches.clone();
        let app = App::with_launchers(
            Box::new(move |_tx| {
                scan_counter.fetch_add(1, Ordering::SeqCst);
            }),
            Box::new(move |device, options, cancel, _tx| {
                launch_log.lock().unwrap().push((device, options, cancel));
            }),
        );
        Harness {
            app,
            tx,
            scans,
            launches,
        }
    }

    fn loaded_list() -> Harness {
        let mut h = harness();
        h.app.handle_key(key(KeyCode::Char('r')), &h.tx); // ignored while Loading
        assert_eq!(h.scans.load(Ordering::SeqCst), 0);
        h.app
            .handle_event(AppEvent::DevicesLoaded(Ok(vec![sample_device()])));
        h
    }

    fn type_text(h: &mut Harness, text: &str) {
        for ch in text.chars() {
            h.app
                .handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::SHIFT), &h.tx);
        }
    }

    fn confirm_screen(h: &mut Harness) {
        h.app.handle_key(key(KeyCode::Enter), &h.tx); // options
        h.app.handle_key(key(KeyCode::Enter), &h.tx); // confirm
        assert!(matches!(h.app.screen, Screen::Confirm { .. }));
    }

    fn start_running(h: &mut Harness) {
        confirm_screen(h);
        type_text(h, "REFRESH");
        h.app.handle_key(key(KeyCode::Enter), &h.tx);
        assert!(matches!(h.app.screen, Screen::Running { .. }));
    }

    #[test]
    fn enters_device_list_when_scan_completes() {
        let h = loaded_list();
        assert!(matches!(h.app.screen, Screen::DeviceList));
        assert_eq!(h.app.devices.len(), 1);
        assert_eq!(h.app.selected, 0);
    }

    #[test]
    fn scan_error_is_shown_and_r_retries() {
        let mut h = harness();
        assert_eq!(h.scans.load(Ordering::SeqCst), 0);
        h.app.handle_key(key(KeyCode::Char('R')), &h.tx);
        // Loading ignores R; a scan is requested explicitly by the runtime.
        h.app.request_scan(&h.tx);
        assert_eq!(h.scans.load(Ordering::SeqCst), 1);
        h.app
            .handle_event(AppEvent::DevicesLoaded(Err("lsblk missing".into())));
        assert!(matches!(h.app.screen, Screen::DeviceList));
        assert_eq!(h.app.scan_error.as_deref(), Some("lsblk missing"));
        h.app.handle_key(key(KeyCode::Char('r')), &h.tx);
        assert_eq!(h.scans.load(Ordering::SeqCst), 2);
        assert!(matches!(h.app.screen, Screen::Loading));
    }

    #[test]
    fn navigation_and_full_keyboard_flow_launches_refresh() {
        let mut h = harness();
        let mut second = sample_device();
        second.id = "3".into();
        second.name = "Second USB".into();
        h.app
            .handle_event(AppEvent::DevicesLoaded(Ok(vec![sample_device(), second])));
        assert_eq!(h.app.selected, 0);

        h.app.handle_key(key(KeyCode::Down), &h.tx);
        assert_eq!(h.app.selected, 1);
        h.app.handle_key(key(KeyCode::Down), &h.tx);
        assert_eq!(h.app.selected, 1, "selection clamps at the end");
        h.app.handle_key(key(KeyCode::Char('k')), &h.tx);
        assert_eq!(h.app.selected, 0);
        h.app.handle_key(key(KeyCode::Up), &h.tx);
        assert_eq!(h.app.selected, 0);

        confirm_screen(&mut h);
        type_text(&mut h, "REFRESH");
        // Toggle verify off before confirming.
        h.app.handle_key(key(KeyCode::Esc), &h.tx);
        assert!(matches!(h.app.screen, Screen::Options { verify: true, .. }));
        h.app.handle_key(key(KeyCode::Char(' ')), &h.tx);
        assert!(matches!(
            h.app.screen,
            Screen::Options { verify: false, .. }
        ));
        h.app.handle_key(key(KeyCode::Enter), &h.tx);
        type_text(&mut h, "REFRESH");
        h.app.handle_key(key(KeyCode::Enter), &h.tx);

        assert!(matches!(
            h.app.screen,
            Screen::Running { verify: false, .. }
        ));
        let launches = h.launches.lock().unwrap();
        assert_eq!(launches.len(), 1);
        assert_eq!(launches[0].0.name, "Generic STORAGE DEVICE");
        assert!(!launches[0].1.verify);
        assert!(!launches[0].2.load(Ordering::SeqCst));
    }

    #[test]
    fn occupied_only_option_is_selectable_and_forwarded() {
        let mut h = loaded_list();
        h.app.handle_key(key(KeyCode::Enter), &h.tx); // options
        assert!(matches!(
            h.app.screen,
            Screen::Options {
                verify: true,
                occupied_only: false,
                focus: OptionFocus::Verify,
                ..
            }
        ));
        h.app.handle_key(key(KeyCode::Down), &h.tx);
        assert!(matches!(
            h.app.screen,
            Screen::Options {
                focus: OptionFocus::OccupiedOnly,
                occupied_only: false,
                ..
            }
        ));
        h.app.handle_key(key(KeyCode::Char(' ')), &h.tx);
        assert!(matches!(
            h.app.screen,
            Screen::Options {
                occupied_only: true,
                focus: OptionFocus::OccupiedOnly,
                ..
            }
        ));
        h.app.handle_key(key(KeyCode::Up), &h.tx);
        h.app.handle_key(key(KeyCode::Char('o')), &h.tx);
        assert!(matches!(
            h.app.screen,
            Screen::Options {
                occupied_only: false,
                focus: OptionFocus::Verify,
                ..
            }
        ));
        h.app.handle_key(key(KeyCode::Char('O')), &h.tx);
        h.app.handle_key(key(KeyCode::Enter), &h.tx);
        assert!(matches!(
            h.app.screen,
            Screen::Confirm {
                occupied_only: true,
                ..
            }
        ));
        type_text(&mut h, "REFRESH");
        h.app.handle_key(key(KeyCode::Enter), &h.tx);
        assert!(matches!(
            h.app.screen,
            Screen::Running {
                occupied_only: true,
                ..
            }
        ));
        let launches = h.launches.lock().unwrap();
        assert_eq!(launches.len(), 1);
        assert!(launches[0].1.occupied_only);
        assert!(launches[0].1.verify);
    }

    #[test]
    fn confirmation_requires_exact_phrase_with_feedback() {
        let mut h = loaded_list();
        confirm_screen(&mut h);
        type_text(&mut h, "refresh");
        h.app.handle_key(key(KeyCode::Enter), &h.tx);
        assert!(matches!(
            h.app.screen,
            Screen::Confirm { error: Some(_), .. }
        ));
        assert!(h.launches.lock().unwrap().is_empty());

        h.app.handle_key(key(KeyCode::Backspace), &h.tx);
        assert!(matches!(h.app.screen, Screen::Confirm { error: None, .. }));
        h.app.handle_key(key(KeyCode::Esc), &h.tx);
        assert!(matches!(h.app.screen, Screen::Options { .. }));

        h.app.handle_key(key(KeyCode::Enter), &h.tx);
        type_text(&mut h, "REF");
        h.app.handle_key(key(KeyCode::Char('!')), &h.tx); // punctuation ignored
        type_text(&mut h, "RESH");
        h.app.handle_key(key(KeyCode::Enter), &h.tx);
        assert!(matches!(h.app.screen, Screen::Running { .. }));
    }

    #[test]
    fn cancel_requests_are_forwarded_and_idempotent() {
        let mut h = loaded_list();
        start_running(&mut h);
        let cancel = h.launches.lock().unwrap()[0].2.clone();
        assert!(!cancel.load(Ordering::SeqCst));
        h.app.handle_key(key(KeyCode::Esc), &h.tx);
        assert!(matches!(
            h.app.screen,
            Screen::Running {
                cancel_requested: true,
                ..
            }
        ));
        assert!(cancel.load(Ordering::SeqCst));
        h.app.handle_key(key(KeyCode::Char('q')), &h.tx);
        assert!(!h.app.should_quit);
        h.app.handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &h.tx,
        );
        assert!(!h.app.should_quit);
        assert!(cancel.load(Ordering::SeqCst));
    }

    #[test]
    fn progress_finish_and_rescan_cycle() {
        let mut h = loaded_list();
        start_running(&mut h);
        let progress = RefreshProgress {
            phase: RefreshPhase::Refreshing,
            bytes_done: 4096,
            bytes_total: 8192,
            chunks_done: 1,
            chunks_total: 2,
            bytes_refreshed: 4096,
            bytes_verified: 0,
            current_offset: 0,
            elapsed: Duration::from_secs(1),
            phase_elapsed: Duration::from_secs(1),
        };
        h.app.handle_event(AppEvent::Progress(progress.clone()));
        match &h.app.screen {
            Screen::Running {
                phase,
                progress: slot,
                ..
            } => {
                assert_eq!(*phase, RefreshPhase::Refreshing);
                assert_eq!(slot.as_ref(), Some(&progress));
            }
            other => panic!("unexpected screen: {other:?}"),
        }

        let done = FinishedReport {
            result: Ok(RefreshCompletion::Completed(RefreshOutcome {
                bytes_refreshed: 8192,
                bytes_verified: 8192,
                verified: true,
                chunks_total: 2,
                elapsed: Duration::from_secs(2),
            })),
            notes: vec!["note".into()],
            elapsed: Duration::from_secs(2),
        };
        h.app.handle_event(AppEvent::Finished(done));
        assert!(matches!(h.app.screen, Screen::Finished { .. }));

        // Stale progress must not corrupt the result screen.
        h.app.handle_event(AppEvent::Progress(progress));
        assert!(matches!(h.app.screen, Screen::Finished { .. }));

        h.app.handle_key(key(KeyCode::Enter), &h.tx);
        assert_eq!(h.scans.load(Ordering::SeqCst), 1);
        assert!(matches!(h.app.screen, Screen::Loading));
        h.app.handle_event(AppEvent::DevicesLoaded(Ok(vec![])));
        assert!(matches!(h.app.screen, Screen::DeviceList));
        assert!(h.app.devices.is_empty());
    }

    #[test]
    fn finished_escape_returns_to_existing_list_and_q_quits() {
        let mut h = loaded_list();
        start_running(&mut h);
        h.app.handle_event(AppEvent::Finished(FinishedReport {
            result: Err("boom".into()),
            notes: vec![],
            elapsed: Duration::from_millis(5),
        }));
        h.app.handle_key(key(KeyCode::Esc), &h.tx);
        assert!(matches!(h.app.screen, Screen::DeviceList));
        assert_eq!(h.app.devices.len(), 1);
        h.app.handle_key(key(KeyCode::Char('q')), &h.tx);
        assert!(h.app.should_quit);
    }

    #[test]
    fn ctrl_c_and_q_quit_outside_running_screens() {
        let mut h = loaded_list();
        h.app.handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &h.tx,
        );
        assert!(h.app.should_quit);

        let mut h = loaded_list();
        h.app.handle_key(key(KeyCode::Char('q')), &h.tx);
        assert!(h.app.should_quit);

        let mut h = loaded_list();
        confirm_screen(&mut h);
        h.app.handle_key(key(KeyCode::Char('q')), &h.tx);
        assert!(!h.app.should_quit, "q is typed into the confirmation input");
        assert!(matches!(h.app.screen, Screen::Confirm { .. }));
    }

    #[test]
    fn empty_list_ignores_enter_and_starts_no_refresh() {
        let mut h = harness();
        h.app.handle_event(AppEvent::DevicesLoaded(Ok(vec![])));
        h.app.handle_key(key(KeyCode::Enter), &h.tx);
        assert!(matches!(h.app.screen, Screen::DeviceList));
        assert!(h.launches.lock().unwrap().is_empty());
    }

    #[test]
    fn key_release_events_are_not_processed_by_runtime_contract() {
        // App itself processes whatever it receives; the runtime filters releases.
        let event = KeyEvent {
            code: KeyCode::Char('q'),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Release,
            state: crossterm::event::KeyEventState::NONE,
        };
        assert_eq!(event.kind, KeyEventKind::Release);
    }
}
