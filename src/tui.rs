use crate::device::{BlockDevice, list_block_devices};
use crate::doctor::is_root;
use crate::flasher::{build_flash_plan, flash_windows_usb};
use crate::iso::inspect_iso;
use crate::types::{
    FlashConfig, FlashEvent, FlashPhase, FsMode, IsoInfo, PartitionScheme, ResolvedFsMode,
    Win11Tweaks, format_bytes,
};
use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Gauge, List, ListItem, ListState, Paragraph, Wrap};
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusField {
    Device,
    IsoPath,
    Scheme,
    FsMode,
    Label,
    BypassHw,
    BypassNro,
    DisableBitlocker,
    DisableTelemetry,
    LocalUser,
    StartButton,
}

impl FocusField {
    const ALL: &'static [FocusField] = &[
        FocusField::Device,
        FocusField::IsoPath,
        FocusField::Scheme,
        FocusField::FsMode,
        FocusField::Label,
        FocusField::BypassHw,
        FocusField::BypassNro,
        FocusField::DisableBitlocker,
        FocusField::DisableTelemetry,
        FocusField::LocalUser,
        FocusField::StartButton,
    ];

    fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|&f| f == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    fn prev(self) -> Self {
        let idx = Self::ALL.iter().position(|&f| f == self).unwrap_or(0);
        Self::ALL[(idx + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SchemeChoice {
    Auto,
    Gpt,
    Mbr,
}

impl SchemeChoice {
    fn next(self) -> Self {
        match self {
            SchemeChoice::Auto => SchemeChoice::Gpt,
            SchemeChoice::Gpt => SchemeChoice::Mbr,
            SchemeChoice::Mbr => SchemeChoice::Auto,
        }
    }

    fn as_option(self) -> Option<PartitionScheme> {
        match self {
            SchemeChoice::Auto => None,
            SchemeChoice::Gpt => Some(PartitionScheme::Gpt),
            SchemeChoice::Mbr => Some(PartitionScheme::Mbr),
        }
    }

    fn label(self) -> &'static str {
        match self {
            SchemeChoice::Auto => "Auto (GPT for UEFI x64 & ARM64)",
            SchemeChoice::Gpt => "GPT (UEFI — required for ARM64)",
            SchemeChoice::Mbr => "MBR (BIOS / UEFI CSM)",
        }
    }
}

enum AppScreen {
    Configure,
    Confirm { summary: Vec<String> },
    Flashing,
}

struct FlashRuntime {
    rx: Receiver<FlashEvent>,
    phase: FlashPhase,
    bytes_copied: u64,
    total_bytes: u64,
    current_file: String,
    dirty_bytes: u64,
    started_at: Instant,
    logs: Vec<String>,
    finished_msg: Option<String>,
    error_msg: Option<String>,
}

struct App {
    screen: AppScreen,
    focus: FocusField,
    editing_text: bool,

    devices: Vec<BlockDevice>,
    device_state: ListState,
    show_all_devices: bool,

    iso_candidates: Vec<PathBuf>,
    iso_path: String,
    iso_info: Option<IsoInfo>,
    iso_error: Option<String>,

    scheme: SchemeChoice,
    fs_mode: FsMode,
    label: String,
    tweaks: Win11Tweaks,
    local_user_buf: String,

    status_msg: String,
    flash_rt: Option<FlashRuntime>,
}

impl App {
    fn new(initial_iso: Option<PathBuf>) -> Self {
        let mut app = Self {
            screen: AppScreen::Configure,
            focus: FocusField::Device,
            editing_text: false,
            devices: Vec::new(),
            device_state: ListState::default(),
            show_all_devices: false,
            iso_candidates: discover_isos(),
            iso_path: String::new(),
            iso_info: None,
            iso_error: None,
            scheme: SchemeChoice::Auto,
            fs_mode: FsMode::Auto,
            label: "WIN_INSTALL".to_string(),
            tweaks: Win11Tweaks {
                bypass_hw_checks: true,
                bypass_nro: true,
                disable_bitlocker: false,
                disable_telemetry: false,
                local_user: None,
            },
            local_user_buf: String::new(),
            status_msg: "Select a USB drive and a Windows x64/ARM64 ISO image.".to_string(),
            flash_rt: None,
        };

        app.refresh_devices();

        if let Some(p) = initial_iso {
            app.iso_path = p.to_string_lossy().into_owned();
            app.inspect_current_iso();
        } else if let Some(first) = app.iso_candidates.first() {
            app.iso_path = first.to_string_lossy().into_owned();
            app.inspect_current_iso();
        }

        app
    }

    fn refresh_devices(&mut self) {
        match list_block_devices(self.show_all_devices) {
            Ok(list) => {
                self.devices = list;
                if self.devices.is_empty() {
                    self.device_state.select(None);
                } else {
                    let sel = self
                        .device_state
                        .selected()
                        .unwrap_or(0)
                        .min(self.devices.len() - 1);
                    self.device_state.select(Some(sel));
                }
            }
            Err(e) => {
                self.status_msg = format!("Error scanning drives: {e}");
            }
        }
    }

    fn selected_device(&self) -> Option<&BlockDevice> {
        self.device_state
            .selected()
            .and_then(|idx| self.devices.get(idx))
    }

    fn inspect_current_iso(&mut self) {
        let trimmed = self.iso_path.trim();
        if trimmed.is_empty() {
            self.iso_info = None;
            self.iso_error = None;
            return;
        }
        let path = PathBuf::from(trimmed);
        match inspect_iso(&path) {
            Ok(info) => {
                self.iso_info = Some(info);
                self.iso_error = None;
            }
            Err(e) => {
                self.iso_info = None;
                self.iso_error = Some(e.to_string());
            }
        }
    }

    fn build_config(&self) -> Result<FlashConfig, String> {
        let dev = self
            .selected_device()
            .ok_or_else(|| "No USB drive selected. Plug in a USB drive and press 'r'.".to_string())?;
        if dev.is_system_disk {
            return Err(format!(
                "Refusing to select protected system disk {}",
                dev.path.display()
            ));
        }
        let iso = PathBuf::from(self.iso_path.trim());
        if !iso.is_file() {
            return Err(format!("ISO file not found: {}", iso.display()));
        }
        let mut tweaks = self.tweaks.clone();
        let u = self.local_user_buf.trim();
        tweaks.local_user = if u.is_empty() {
            None
        } else {
            Some(u.to_string())
        };

        Ok(FlashConfig {
            iso_path: iso,
            target_device: dev.path.clone(),
            scheme: self.scheme.as_option(),
            fs_mode: self.fs_mode,
            label: self.label.clone(),
            tweaks,
            drivers_dir: None,
            legacy_bios: false,
            allow_non_removable: self.show_all_devices,
            dry_run: false,
        })
    }

    fn prepare_confirm(&mut self) {
        if !is_root() {
            self.status_msg =
                "Root required to flash! Restart with `sudo dildows-deployer`.".to_string();
            return;
        }
        let cfg = match self.build_config() {
            Ok(c) => c,
            Err(e) => {
                self.status_msg = e;
                return;
            }
        };
        match build_flash_plan(&cfg) {
            Ok(plan) => {
                let sb = match plan.resolved_fs {
                    ResolvedFsMode::Fat32 | ResolvedFsMode::Fat32WimSplit => "Secure Boot ON ok",
                    ResolvedFsMode::NtfsUefiNtfs => "Disable Secure Boot (UEFI:NTFS)",
                };
                let summary = vec![
                    format!("ISO:         {}", plan.iso_info.path.display()),
                    format!("Arch:        {}", plan.iso_info.arch),
                    format!(
                        "Target USB:  {} ({})",
                        plan.target_path.display(),
                        format_bytes(plan.target_size_bytes)
                    ),
                    format!("Scheme:      {}", plan.scheme),
                    format!("Filesystem:  {}", plan.resolved_fs),
                    format!("Label:       {}", plan.volume_label),
                    format!("Secure Boot: {sb}"),
                ];
                self.screen = AppScreen::Confirm { summary };
            }
            Err(e) => {
                self.status_msg = format!("Cannot flash: {e}");
            }
        }
    }

    fn start_flash(&mut self) {
        let cfg = match self.build_config() {
            Ok(c) => c,
            Err(e) => {
                self.status_msg = e;
                self.screen = AppScreen::Configure;
                return;
            }
        };
        let total = self
            .iso_info
            .as_ref()
            .map(|i| i.total_content_bytes)
            .unwrap_or(0);
        let (tx, rx) = mpsc::channel();
        let tx_err = tx.clone();
        thread::spawn(move || {
            if let Err(err) = flash_windows_usb(&cfg, Some(tx)) {
                let _ = tx_err.send(FlashEvent::Error(format!("{err:#}")));
            }
        });

        self.flash_rt = Some(FlashRuntime {
            rx,
            phase: FlashPhase::Preflight,
            bytes_copied: 0,
            total_bytes: total,
            current_file: String::new(),
            dirty_bytes: 0,
            started_at: Instant::now(),
            logs: vec!["Starting Windows USB deployment...".to_string()],
            finished_msg: None,
            error_msg: None,
        });
        self.screen = AppScreen::Flashing;
    }

    fn drain_flash_events(&mut self) {
        let Some(rt) = &mut self.flash_rt else {
            return;
        };
        while let Ok(ev) = rt.rx.try_recv() {
            match ev {
                FlashEvent::Phase(p) => {
                    rt.phase = p;
                    rt.logs.push(format!("==> {p}"));
                }
                FlashEvent::Log(line) => {
                    rt.logs.push(line);
                    if rt.logs.len() > 200 {
                        rt.logs.drain(..50);
                    }
                }
                FlashEvent::CopyProgress {
                    bytes_copied,
                    total_bytes,
                    current_file,
                } => {
                    rt.bytes_copied = bytes_copied;
                    rt.total_bytes = total_bytes;
                    rt.current_file = current_file;
                }
                FlashEvent::SyncProgress { dirty_bytes } => {
                    rt.dirty_bytes = dirty_bytes;
                }
                FlashEvent::Finished { summary } => {
                    rt.finished_msg = Some(summary.clone());
                    rt.logs.push(format!("[OK] {summary}"));
                }
                FlashEvent::Error(e) => {
                    rt.error_msg = Some(e.clone());
                    rt.logs.push(format!("[ERROR] {e}"));
                }
            }
        }
    }
}

fn discover_isos() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        dirs.push(cwd);
    }
    if let Ok(home) = std::env::var("HOME") {
        dirs.push(PathBuf::from(&home).join("Downloads"));
        dirs.push(PathBuf::from(home));
    }

    let mut found = Vec::new();
    for dir in dirs {
        if let Ok(rd) = fs::read_dir(&dir) {
            for entry in rd.flatten() {
                let path = entry.path();
                if path.is_file()
                    && let Some(ext) = path.extension()
                    && ext.eq_ignore_ascii_case("iso")
                    && !found.contains(&path)
                {
                    found.push(path);
                }
            }
        }
    }
    found.sort();
    found
}

pub fn run_tui(initial_iso: Option<PathBuf>) -> Result<()> {
    let mut terminal = ratatui::init();
    let mut app = App::new(initial_iso);

    let res = loop {
        app.drain_flash_events();
        terminal.draw(|f| draw_ui(f, &mut app))?;

        if event::poll(Duration::from_millis(80))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
            && handle_key(&mut app, key)
        {
            break Ok(());
        }
    };

    ratatui::restore();
    res
}

fn handle_key(app: &mut App, key: KeyEvent) -> bool {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return true;
    }

    match &app.screen {
        AppScreen::Confirm { .. } => match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                app.start_flash();
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                app.screen = AppScreen::Configure;
                app.status_msg = "Flash cancelled.".to_string();
            }
            _ => {}
        },
        AppScreen::Flashing => {
            let done = app
                .flash_rt
                .as_ref()
                .map(|r| r.finished_msg.is_some() || r.error_msg.is_some())
                .unwrap_or(true);
            if done {
                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => return true,
                    KeyCode::Enter => {
                        app.screen = AppScreen::Configure;
                        app.flash_rt = None;
                        app.refresh_devices();
                    }
                    _ => {}
                }
            }
        }
        AppScreen::Configure => {
            if app.editing_text {
                match key.code {
                    KeyCode::Enter | KeyCode::Esc => {
                        app.editing_text = false;
                        if app.focus == FocusField::IsoPath {
                            app.inspect_current_iso();
                        }
                    }
                    KeyCode::Backspace => match app.focus {
                        FocusField::IsoPath => {
                            app.iso_path.pop();
                        }
                        FocusField::Label => {
                            app.label.pop();
                        }
                        FocusField::LocalUser => {
                            app.local_user_buf.pop();
                        }
                        _ => {}
                    },
                    KeyCode::Char(c) => match app.focus {
                        FocusField::IsoPath => app.iso_path.push(c),
                        FocusField::Label if app.label.len() < 32 => app.label.push(c),
                        FocusField::LocalUser if app.local_user_buf.len() < 32 => {
                            app.local_user_buf.push(c);
                        }
                        _ => {}
                    },
                    _ => {}
                }
                return false;
            }

            match key.code {
                KeyCode::Char('q') => return true,
                KeyCode::Tab => app.focus = app.focus.next(),
                KeyCode::BackTab => app.focus = app.focus.prev(),
                KeyCode::Char('r') => {
                    app.refresh_devices();
                    app.status_msg = format!("Refreshed: {} drive(s) found.", app.devices.len());
                }
                KeyCode::Char('a') => {
                    app.show_all_devices = !app.show_all_devices;
                    app.refresh_devices();
                    app.status_msg = if app.show_all_devices {
                        "Showing ALL disks (system disks remain protected).".to_string()
                    } else {
                        "Showing USB / removable drives only.".to_string()
                    };
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    if app.focus == FocusField::Device && !app.devices.is_empty() {
                        let i = app.device_state.selected().unwrap_or(0);
                        let next = if i == 0 { app.devices.len() - 1 } else { i - 1 };
                        app.device_state.select(Some(next));
                    } else if app.focus == FocusField::IsoPath && !app.iso_candidates.is_empty() {
                        cycle_iso_candidate(app, false);
                    } else {
                        app.focus = app.focus.prev();
                    }
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if app.focus == FocusField::Device && !app.devices.is_empty() {
                        let i = app.device_state.selected().unwrap_or(0);
                        app.device_state.select(Some((i + 1) % app.devices.len()));
                    } else if app.focus == FocusField::IsoPath && !app.iso_candidates.is_empty() {
                        cycle_iso_candidate(app, true);
                    } else {
                        app.focus = app.focus.next();
                    }
                }
                KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') | KeyCode::Enter => {
                    match app.focus {
                        FocusField::IsoPath | FocusField::Label | FocusField::LocalUser => {
                            if key.code == KeyCode::Enter || key.code == KeyCode::Char(' ') {
                                app.editing_text = true;
                            }
                        }
                        FocusField::Scheme => {
                            app.scheme = app.scheme.next();
                        }
                        FocusField::FsMode => {
                            app.fs_mode = match app.fs_mode {
                                FsMode::Auto => FsMode::Fat32,
                                FsMode::Fat32 => FsMode::Ntfs,
                                FsMode::Ntfs => FsMode::Auto,
                            };
                        }
                        FocusField::BypassHw => {
                            app.tweaks.bypass_hw_checks = !app.tweaks.bypass_hw_checks;
                        }
                        FocusField::BypassNro => {
                            app.tweaks.bypass_nro = !app.tweaks.bypass_nro;
                        }
                        FocusField::DisableBitlocker => {
                            app.tweaks.disable_bitlocker = !app.tweaks.disable_bitlocker;
                        }
                        FocusField::DisableTelemetry => {
                            app.tweaks.disable_telemetry = !app.tweaks.disable_telemetry;
                        }
                        FocusField::StartButton => {
                            app.prepare_confirm();
                        }
                        FocusField::Device => {}
                    }
                }
                _ => {}
            }
        }
    }

    false
}

fn cycle_iso_candidate(app: &mut App, forward: bool) {
    if app.iso_candidates.is_empty() {
        return;
    }
    let cur = PathBuf::from(app.iso_path.trim());
    let pos = app.iso_candidates.iter().position(|p| *p == cur);
    let next_idx = match pos {
        Some(i) if forward => (i + 1) % app.iso_candidates.len(),
        Some(i) => (i + app.iso_candidates.len() - 1) % app.iso_candidates.len(),
        None => 0,
    };
    app.iso_path = app.iso_candidates[next_idx].to_string_lossy().into_owned();
    app.inspect_current_iso();
}

fn focus_border(active: bool) -> Style {
    if active {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

fn draw_ui(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    let root_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(10),
            Constraint::Length(3),
        ])
        .split(area);

    // Header
    let root_badge = if is_root() {
        Span::styled(" [ROOT OK] ", Style::default().fg(Color::Black).bg(Color::Green))
    } else {
        Span::styled(
            " [NON-ROOT: run with sudo to flash] ",
            Style::default().fg(Color::Black).bg(Color::Yellow),
        )
    };
    let header = Paragraph::new(Line::from(vec![
        Span::styled(
            " DILDOWS DEPLOYER ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(
            "— Rufus-style Windows USB Creator (x64 & ARM64) | Host: {} ",
            std::env::consts::ARCH
        )),
        root_badge,
    ]))
    .block(Block::default().borders(Borders::ALL));
    frame.render_widget(header, root_chunks[0]);

    if matches!(app.screen, AppScreen::Flashing) {
        draw_flashing(frame, root_chunks[1], app);
    } else {
        draw_configure(frame, root_chunks[1], app);
    }

    // Footer
    let footer_text = if app.editing_text {
        "EDITING TEXT: Type path/value | Enter/Esc: Done".to_string()
    } else if matches!(app.screen, AppScreen::Flashing) {
        "Flashing in progress... When complete: Enter = Back, q = Quit".to_string()
    } else {
        format!(
            "Tab/Shift+Tab: Move | ↑/↓: Select | Space/Enter: Edit/Toggle | r: Refresh USB | a: All Disks | q: Quit   | {}",
            app.status_msg
        )
    };
    let footer = Paragraph::new(footer_text)
        .style(Style::default().fg(Color::Gray))
        .block(Block::default().borders(Borders::ALL));
    frame.render_widget(footer, root_chunks[2]);

    // Confirm overlay
    if let AppScreen::Confirm { summary } = &app.screen {
        draw_confirm_modal(frame, area, summary);
    }
}

fn draw_configure(frame: &mut Frame, area: Rect, app: &mut App) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(area);

    // Left Column: Devices + ISO selector + ISO analysis
    let left = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage(40),
            Constraint::Length(5),
            Constraint::Min(8),
        ])
        .split(cols[0]);

    // 1. USB Drive List
    let items: Vec<ListItem> = if app.devices.is_empty() {
        vec![ListItem::new(
            "No USB/removable drives detected. Press 'r' to refresh or 'a' to show all.",
        )]
    } else {
        app.devices
            .iter()
            .map(|d| {
                let mut label = d.display_label();
                if d.is_system_disk {
                    label.push_str(" [SYSTEM PROTECTED]");
                }
                let style = if d.is_system_disk {
                    Style::default().fg(Color::Red)
                } else {
                    Style::default()
                };
                ListItem::new(label).style(style)
            })
            .collect()
    };
    let dev_list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" 1. Target USB Drive ")
                .border_style(focus_border(app.focus == FocusField::Device)),
        )
        .highlight_style(
            Style::default()
                .bg(Color::Blue)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol(">> ");
    frame.render_stateful_widget(dev_list, left[0], &mut app.device_state);

    // 2. ISO Path
    let iso_title = if app.focus == FocusField::IsoPath && app.editing_text {
        " 2. Windows ISO Path [TYPING...] "
    } else if !app.iso_candidates.is_empty() {
        " 2. Windows ISO Path (Enter to type, ↑/↓ cycle detected ISOs) "
    } else {
        " 2. Windows ISO Path (Enter to type path) "
    };
    let iso_display = if app.iso_path.is_empty() {
        "(press Enter and enter path to Windows .iso)".to_string()
    } else if app.focus == FocusField::IsoPath && app.editing_text {
        format!("{}_", app.iso_path)
    } else {
        app.iso_path.clone()
    };
    let iso_widget = Paragraph::new(iso_display)
        .wrap(Wrap { trim: false })
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(iso_title)
                .border_style(focus_border(app.focus == FocusField::IsoPath)),
        );
    frame.render_widget(iso_widget, left[1]);

    // ISO Inspection Summary
    let iso_lines: Vec<Line> = if let Some(info) = &app.iso_info {
        let mut lines = vec![
            Line::from(vec![
                Span::styled("Architecture: ", Style::default().fg(Color::Gray)),
                Span::styled(
                    info.arch.to_string(),
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(format!(
                "Content Size: {} ({} files)",
                format_bytes(info.total_content_bytes),
                info.file_count
            )),
            Line::from(format!(
                "EFI Boot:     x64={} | ARM64={} | IA32={}",
                if info.has_bootx64 { "YES" } else { "no" },
                if info.has_bootaa64 { "YES" } else { "no" },
                if info.has_bootia32 { "YES" } else { "no" },
            )),
            Line::from(format!("Recommended:  {} / {}", info.recommended_scheme, info.recommended_fs)),
        ];
        if let Some(sz) = info.install_wim_size {
            lines.push(Line::from(format!("install.wim:  {}", format_bytes(sz))));
        } else if let Some(sz) = info.install_esd_size {
            lines.push(Line::from(format!("install.esd:  {}", format_bytes(sz))));
        }
        for w in info.warnings.iter().take(2) {
            lines.push(Line::from(Span::styled(
                format!("! {w}"),
                Style::default().fg(Color::Yellow),
            )));
        }
        lines
    } else if let Some(err) = &app.iso_error {
        vec![Line::from(Span::styled(
            format!("ISO Error: {err}"),
            Style::default().fg(Color::Red),
        ))]
    } else {
        vec![Line::from(Span::styled(
            "Enter or select a Windows 10/11 x64 or ARM64 ISO to inspect.",
            Style::default().fg(Color::DarkGray),
        ))]
    };
    let iso_panel = Paragraph::new(iso_lines)
        .wrap(Wrap { trim: true })
        .block(Block::default().borders(Borders::ALL).title(" ISO Inspection "));
    frame.render_widget(iso_panel, left[2]);

    // Right Column: Partition/FS + Win11 Tweaks + Start button
    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Min(9),
            Constraint::Length(3),
        ])
        .split(cols[1]);

    frame.render_widget(
        Paragraph::new(format!(" < {} > ", app.scheme.label())).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" 3. Partition Scheme ")
                .border_style(focus_border(app.focus == FocusField::Scheme)),
        ),
        right[0],
    );

    frame.render_widget(
        Paragraph::new(format!(" < {} > ", app.fs_mode)).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" 4. Filesystem Mode ")
                .border_style(focus_border(app.focus == FocusField::FsMode)),
        ),
        right[1],
    );

    let label_text = if app.focus == FocusField::Label && app.editing_text {
        format!("{}_", app.label)
    } else {
        app.label.clone()
    };
    frame.render_widget(
        Paragraph::new(label_text).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" 5. Volume Label ")
                .border_style(focus_border(app.focus == FocusField::Label)),
        ),
        right[2],
    );

    // Windows 11 Rufus-style tweaks
    let mk_chk = |checked: bool, text: &str, focused: bool| -> Line {
        let box_str = if checked { "[x]" } else { "[ ]" };
        let style = if focused {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        Line::from(Span::styled(format!(" {box_str} {text}"), style))
    };

    let user_val = if app.focus == FocusField::LocalUser && app.editing_text {
        format!("{}_", app.local_user_buf)
    } else if app.local_user_buf.is_empty() {
        "(none — Enter to set)".to_string()
    } else {
        app.local_user_buf.clone()
    };
    let user_style = if app.focus == FocusField::LocalUser {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };

    let tweaks_focused = matches!(
        app.focus,
        FocusField::BypassHw
            | FocusField::BypassNro
            | FocusField::DisableBitlocker
            | FocusField::DisableTelemetry
            | FocusField::LocalUser
    );
    let tweaks_lines = vec![
        mk_chk(
            app.tweaks.bypass_hw_checks,
            "Bypass TPM 2.0, Secure Boot, 4GB RAM & CPU",
            app.focus == FocusField::BypassHw,
        ),
        mk_chk(
            app.tweaks.bypass_nro,
            "Bypass Microsoft Account requirement (BypassNRO)",
            app.focus == FocusField::BypassNro,
        ),
        mk_chk(
            app.tweaks.disable_bitlocker,
            "Disable automatic BitLocker device encryption",
            app.focus == FocusField::DisableBitlocker,
        ),
        mk_chk(
            app.tweaks.disable_telemetry,
            "Skip Privacy / Telemetry OOBE questions",
            app.focus == FocusField::DisableTelemetry,
        ),
        Line::from(Span::styled(
            format!(" Local Admin User: {user_val}"),
            user_style,
        )),
    ];
    frame.render_widget(
        Paragraph::new(tweaks_lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" 6. Windows 11 Customizations (autounattend.xml) ")
                .border_style(focus_border(tweaks_focused)),
        ),
        right[3],
    );

    // Start button
    let start_style = if app.focus == FocusField::StartButton {
        Style::default()
            .bg(Color::Green)
            .fg(Color::Black)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD)
    };
    let start_btn = Paragraph::new(" >>> START FLASHING WINDOWS USB <<< ")
        .alignment(Alignment::Center)
        .style(start_style)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(focus_border(app.focus == FocusField::StartButton)),
        );
    frame.render_widget(start_btn, right[4]);
}

fn draw_flashing(frame: &mut Frame, area: Rect, app: &App) {
    let Some(rt) = &app.flash_rt else {
        return;
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4),
            Constraint::Length(4),
            Constraint::Min(8),
        ])
        .split(area);

    let elapsed = rt.started_at.elapsed().as_secs_f64().max(0.1);
    let speed_bps = (rt.bytes_copied as f64 / elapsed) as u64;
    let ratio = if rt.total_bytes > 0 {
        (rt.bytes_copied as f64 / rt.total_bytes as f64).clamp(0.0, 1.0)
    } else if rt.finished_msg.is_some() {
        1.0
    } else {
        0.0
    };

    let status_line = if let Some(ref ok) = rt.finished_msg {
        Line::from(Span::styled(
            format!("DONE: {ok}  (Safe to unplug USB!)"),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ))
    } else if let Some(ref err) = rt.error_msg {
        Line::from(Span::styled(
            format!("FAILED: {err}"),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ))
    } else if rt.phase == FlashPhase::SyncBuffers {
        Line::from(Span::styled(
            format!(
                "Phase: {} | Kernel dirty/writeback cache: {}",
                rt.phase,
                format_bytes(rt.dirty_bytes)
            ),
            Style::default().fg(Color::Yellow),
        ))
    } else {
        Line::from(format!(
            "Phase: {} | Current: {}",
            rt.phase,
            if rt.current_file.is_empty() {
                "..."
            } else {
                &rt.current_file
            }
        ))
    };

    frame.render_widget(
        Paragraph::new(status_line)
            .wrap(Wrap { trim: true })
            .block(Block::default().borders(Borders::ALL).title(" Status ")),
        chunks[0],
    );

    let gauge_label = format!(
        "{:.1}%  ({} / {}  @ {}/s)",
        ratio * 100.0,
        format_bytes(rt.bytes_copied),
        format_bytes(rt.total_bytes),
        format_bytes(speed_bps)
    );
    let gauge = Gauge::default()
        .block(Block::default().borders(Borders::ALL).title(" Progress "))
        .gauge_style(
            Style::default()
                .fg(if rt.error_msg.is_some() {
                    Color::Red
                } else if rt.finished_msg.is_some() {
                    Color::Green
                } else {
                    Color::Cyan
                })
                .bg(Color::DarkGray),
        )
        .ratio(ratio)
        .label(gauge_label);
    frame.render_widget(gauge, chunks[1]);

    let visible_lines = chunks[2].height.saturating_sub(2) as usize;
    let start = rt.logs.len().saturating_sub(visible_lines);
    let log_lines: Vec<Line> = rt.logs[start..]
        .iter()
        .map(|s| Line::from(s.as_str()))
        .collect();
    frame.render_widget(
        Paragraph::new(log_lines)
            .wrap(Wrap { trim: false })
            .block(Block::default().borders(Borders::ALL).title(" Live Log ")),
        chunks[2],
    );
}

fn draw_confirm_modal(frame: &mut Frame, area: Rect, summary: &[String]) {
    let popup = centered_rect(72, 60, area);
    frame.render_widget(Clear, popup);

    let mut lines = vec![
        Line::from(Span::styled(
            "WARNING: ALL DATA ON THE TARGET USB DRIVE WILL BE ERASED!",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];
    for s in summary {
        lines.push(Line::from(s.as_str()));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Press [y] to START FLASHING or [n] / [Esc] to cancel.",
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    )));

    let modal = Paragraph::new(lines).wrap(Wrap { trim: true }).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Confirm Erase & Flash ")
            .border_style(Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)),
    );
    frame.render_widget(modal, popup);
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}
