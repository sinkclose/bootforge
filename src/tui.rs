use crate::device::{BlockDevice, list_block_devices};
use crate::doctor::is_root;
use crate::download::{CATALOG, Download};
use crate::extract;
use crate::flasher::{build_flash_plan, flash_windows_usb};
use crate::iso::{self, inspect_iso};
use crate::locale::{self, Text};
use crate::raw::{self, RawImageInfo, RawKind};
use crate::types::{
    FlashConfig, FlashEvent, FlashPhase, FsMode, IsoInfo, PartitionScheme, ResolvedFsMode,
    Win11Tweaks,
};
use anyhow::Result;
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Gauge, List, ListItem, ListState, Paragraph, Wrap,
};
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
}

fn format_bytes(bytes: u64) -> String {
    crate::types::format_bytes(bytes).to_ascii_lowercase()
}

enum AppScreen {
    Configure,
    Options,
    Download {
        selection: Option<usize>,
        url: String,
        job: Option<Download>,
        error: String,
    },
    Browse(Browser),
    Confirm {
        summary: Vec<String>,
    },
    Flashing,
}

fn is_image_file(path: &std::path::Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "iso" | "img" | "raw" | "dd" | "bin"
        )
    })
}

struct Browser {
    dir: PathBuf,
    entries: Vec<(PathBuf, bool)>,
    state: ListState,
    error: Option<String>,
}

impl Browser {
    fn open(dir: PathBuf) -> std::io::Result<Self> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(&dir)?.flatten() {
            let path = entry.path();
            let folder = path.is_dir();
            if folder || (is_image_file(&path) && path.is_file()) {
                entries.push((path, folder));
            }
        }
        entries.sort_by(|(a, ad), (b, bd)| bd.cmp(ad).then_with(|| a.cmp(b)));
        if let Some(parent) = dir.parent() {
            entries.insert(0, (parent.to_owned(), true));
        }
        let mut state = ListState::default();
        state.select((!entries.is_empty()).then_some(0));
        Ok(Self {
            dir,
            entries,
            state,
            error: None,
        })
    }
}

#[derive(Clone, Copy)]
enum Target {
    Catalog(usize),
    Key(KeyCode),
    Field(FocusField),
    Devices,
    Files,
}

type Hits = Vec<(Rect, Target)>;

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
    ui: &'static Text,
    check_blocks: bool,
    verify: bool,
    portable: bool,
    index: u32,
    screen: AppScreen,
    focus: FocusField,
    editing_text: bool,
    original_text: String,

    devices: Vec<BlockDevice>,
    device_state: ListState,
    show_all_devices: bool,

    iso_candidates: Vec<PathBuf>,
    iso_path: String,
    iso_info: Option<IsoInfo>,
    extract_info: Option<IsoInfo>,
    raw_info: Option<RawImageInfo>,
    prefer_extract: bool,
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
    fn empty() -> Self {
        let ui = locale::detect();
        Self {
            ui,
            check_blocks: false,
            verify: false,
            portable: false,
            index: 1,
            screen: AppScreen::Configure,
            focus: FocusField::Device,
            editing_text: false,
            original_text: String::new(),
            devices: Vec::new(),
            device_state: ListState::default(),
            show_all_devices: false,
            iso_candidates: Vec::new(),
            iso_path: String::new(),
            iso_info: None,
            extract_info: None,
            raw_info: None,
            prefer_extract: false,
            iso_error: None,
            scheme: SchemeChoice::Auto,
            fs_mode: FsMode::Auto,
            label: "win_install".to_string(),
            tweaks: Win11Tweaks {
                bypass_hw_checks: true,
                bypass_nro: true,
                disable_bitlocker: false,
                disable_telemetry: false,
                local_user: None,
            },
            local_user_buf: String::new(),
            status_msg: ui.select.into(),
            flash_rt: None,
        }
    }

    fn new(initial_iso: Option<PathBuf>) -> Self {
        let mut app = Self::empty();
        app.iso_candidates = discover_isos();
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
                let selected = match self.selected_device() {
                    Some(old) => list
                        .iter()
                        .position(|d| d.path == old.path && d.serial == old.serial),
                    None => list
                        .iter()
                        .position(|d| !d.is_system_disk && !d.read_only && d.is_usb_or_removable()),
                };
                self.devices = list;
                self.device_state.select(selected);
                self.status_msg = self.ui.select.into();
            }
            Err(e) => {
                self.devices.clear();
                self.device_state.select(None);
                self.status_msg = format!("{}: {e}", self.ui.scan_error);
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
        self.prefer_extract = false;
        if trimmed.is_empty() {
            self.iso_info = None;
            self.extract_info = None;
            self.raw_info = None;
            self.iso_error = None;
            return;
        }
        let path = PathBuf::from(trimmed);
        match raw::select_raw_mode(&path, false) {
            Ok(Some(raw)) => {
                self.raw_info = Some(raw);
                self.iso_info = None;
                self.extract_info = None;
                self.iso_error = None;
                match inspect_iso(&path) {
                    Ok(info) if info.is_likely_windows_iso() => {
                        self.iso_info = Some(info);
                        self.raw_info = None;
                    }
                    Ok(info) => {
                        self.extract_info = Some(info);
                    }
                    Err(_) => {}
                }
            }
            Ok(None) => {
                self.raw_info = None;
                match inspect_iso(&path) {
                    Ok(info) if info.is_likely_windows_iso() => {
                        self.iso_info = Some(info);
                        self.extract_info = None;
                        self.iso_error = None;
                    }
                    Ok(info) => {
                        self.iso_info = None;
                        self.extract_info = Some(info);
                        self.iso_error = None;
                    }
                    Err(e) => {
                        self.iso_info = None;
                        self.extract_info = None;
                        self.iso_error = Some(e.to_string());
                    }
                }
            }
            Err(e) => {
                self.raw_info = None;
                self.iso_info = None;
                self.extract_info = None;
                self.iso_error = Some(e.to_string());
            }
        }
    }

    fn is_dual_linux(&self) -> bool {
        self.raw_info.is_some() && self.extract_info.is_some()
    }

    fn use_raw(&self) -> bool {
        self.raw_info.is_some() && (!self.prefer_extract || self.extract_info.is_none())
    }

    fn use_extract(&self) -> bool {
        self.extract_info.is_some() && (self.prefer_extract || self.raw_info.is_none())
    }

    fn build_config(&self) -> Result<FlashConfig, String> {
        let dev = self
            .selected_device()
            .ok_or_else(|| self.ui.no_drive.to_string())?;
        if dev.is_system_disk {
            return Err(format!("{}: {}", self.ui.protected, dev.path.display()));
        }
        let iso = PathBuf::from(self.iso_path.trim());
        if !iso.is_file() {
            return Err(format!("{}: {}", self.ui.missing, iso.display()));
        }
        let mut tweaks = self.tweaks.clone();
        let u = self.local_user_buf.trim();
        tweaks.local_user = if u.is_empty() {
            None
        } else {
            Some(u.to_string())
        };

        let is_raw = self.use_raw();
        let is_extract = self.use_extract();
        Ok(FlashConfig {
            check_blocks: self.check_blocks,
            verify: self.verify,
            windows_to_go: if is_raw || is_extract {
                None
            } else {
                self.portable.then_some(self.index)
            },
            iso_path: iso,
            target_device: dev.path.clone(),
            scheme: if is_raw {
                None
            } else if is_extract {
                self.scheme.as_option()
            } else if self.portable {
                Some(PartitionScheme::Gpt)
            } else {
                self.scheme.as_option()
            },
            fs_mode: if is_raw {
                FsMode::Auto
            } else if is_extract {
                if self.fs_mode == FsMode::Ntfs {
                    FsMode::Auto
                } else {
                    self.fs_mode
                }
            } else if self.portable {
                FsMode::Ntfs
            } else {
                self.fs_mode
            },
            label: self.label.clone(),
            tweaks: if is_raw || is_extract || self.portable {
                Win11Tweaks::default()
            } else {
                tweaks
            },
            drivers_dir: None,
            legacy_bios: false,
            allow_non_removable: self.show_all_devices,
            dry_run: false,
            raw: is_raw,
            extract: is_extract,
        })
    }

    fn prepare_confirm(&mut self) {
        let ui = self.ui;
        if !is_root() {
            self.status_msg = ui.root.into();
            return;
        }
        let cfg = match self.build_config() {
            Ok(c) => c,
            Err(e) => {
                self.status_msg = e;
                return;
            }
        };
        if self.use_raw() {
            match raw::build_raw_plan(&cfg) {
                Ok(plan) => {
                    let summary = vec![
                        format!(
                            "{}: {} ({})",
                            ui.target,
                            plan.target_path.display(),
                            format_bytes(plan.target_size_bytes)
                        ),
                        format!("{}: {}", ui.mode, raw_kind_label(ui, plan.image.kind)),
                        self.checks_label(),
                        format!(
                            "{}: {}",
                            ui.image_title.trim(),
                            format_bytes(plan.image.size_bytes)
                        ),
                        format!("image: {}", plan.image.path.display()),
                    ];
                    self.screen = AppScreen::Confirm { summary };
                }
                Err(e) => {
                    self.status_msg = format!("{}: {e}", ui.cannot_write);
                }
            }
            return;
        }
        if self.use_extract() {
            match extract::build_extract_plan(&cfg) {
                Ok(plan) => {
                    let summary = vec![
                        format!(
                            "{}: {} ({})",
                            ui.target,
                            plan.target_path.display(),
                            format_bytes(plan.target_size_bytes)
                        ),
                        format!("{}: {}", ui.mode, ui.extract_mode),
                        self.checks_label(),
                        format!("{}: {}", ui.table, plan.scheme.to_string().to_lowercase()),
                        format!("{}: {}", ui.fs.trim(), plan.fs),
                        format!("{}: {}", ui.label, plan.label),
                        format!("iso: {}", plan.iso_info.path.display()),
                    ];
                    self.screen = AppScreen::Confirm { summary };
                }
                Err(e) => {
                    self.status_msg = format!("{}: {e}", ui.cannot_write);
                }
            }
            return;
        }
        match build_flash_plan(&cfg) {
            Ok(plan) => {
                let sb = match plan.resolved_fs {
                    ResolvedFsMode::Fat32 | ResolvedFsMode::Fat32WimSplit => ui.supported,
                    ResolvedFsMode::NtfsUefiNtfs => ui.disable,
                    ResolvedFsMode::WindowsToGo => ui.depends,
                };
                let summary = vec![
                    format!(
                        "{}: {} ({})",
                        ui.target,
                        plan.target_path.display(),
                        format_bytes(plan.target_size_bytes)
                    ),
                    format!("{}: {}", ui.mode, self.mode_label()),
                    self.checks_label(),
                    format!(
                        "{}: {}",
                        ui.arch,
                        plan.iso_info.arch.to_string().to_lowercase()
                    ),
                    format!("{}: {}", ui.table, plan.scheme.to_string().to_lowercase()),
                    format!("{}: {}", ui.fs.trim(), ui.filesystem(plan.resolved_fs)),
                    format!("{}: {}", ui.label, plan.volume_label),
                    format!("secure boot: {sb}"),
                    format!("iso: {}", plan.iso_info.path.display()),
                ];
                self.screen = AppScreen::Confirm { summary };
            }
            Err(e) => {
                self.status_msg = format!("{}: {e}", ui.cannot_write);
            }
        }
    }

    fn mode_label(&self) -> String {
        if self.use_raw() {
            "raw (dd)".to_string()
        } else if self.use_extract() {
            self.ui.extract_mode.to_string()
        } else if self.portable {
            format!("windows to go #{} ({})", self.index, self.ui.experimental)
        } else {
            self.ui.installer.into()
        }
    }

    fn checks_label(&self) -> String {
        let ui = self.ui;
        format!(
            "{}: {}    {}: {}",
            ui.scan,
            ui.flag(self.check_blocks),
            ui.verify,
            ui.flag(self.verify)
        )
    }

    fn poll_download(&mut self) {
        if let AppScreen::Download { job, error, .. } = &mut self.screen
            && let Some(active) = job
        {
            match active.poll() {
                Ok(None) => {}
                Ok(Some(path)) => {
                    self.iso_path = path.display().to_string();
                    self.iso_candidates.push(path);
                    self.inspect_current_iso();
                    self.status_msg = format!("{}: {}", self.ui.downloaded, self.iso_path);
                    self.screen = AppScreen::Configure;
                }
                Err(e) => {
                    *job = None;
                    *error = format!("{}: {e:#}", self.ui.failed_download);
                }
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
        let is_raw = self.use_raw();
        let is_extract = self.use_extract();
        let total = self
            .raw_info
            .as_ref()
            .map(|r| r.size_bytes)
            .or_else(|| {
                self.iso_info
                    .as_ref()
                    .or(self.extract_info.as_ref())
                    .map(|i| i.total_content_bytes)
            })
            .unwrap_or(0);
        let (tx, rx) = mpsc::channel();
        let tx_err = tx.clone();
        thread::spawn(move || {
            let result = if is_raw {
                raw::flash_raw_image(&cfg, Some(tx)).map(|_| ())
            } else if is_extract {
                extract::flash_linux_usb(&cfg, Some(tx)).map(|_| ())
            } else {
                flash_windows_usb(&cfg, Some(tx)).map(|_| ())
            };
            if let Err(err) = result {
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
            logs: vec![self.ui.preflight.into()],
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
                    rt.current_file.clear();
                    if matches!(
                        p,
                        FlashPhase::Apply
                            | FlashPhase::CopyFiles
                            | FlashPhase::WriteRaw
                            | FlashPhase::Scan
                            | FlashPhase::Verify
                    ) {
                        rt.started_at = Instant::now();
                        rt.bytes_copied = 0;
                        rt.total_bytes = 0;
                    }
                    rt.logs.push(format!("> {}", self.ui.phase(p)));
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
                    rt.logs.push(format!("[ok] {}", self.ui.done));
                }
                FlashEvent::Error(e) => {
                    rt.error_msg = Some(e.clone());
                    rt.logs.push(format!("[{}] {e}", self.ui.error));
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
                if path.is_file() && is_image_file(&path) && !found.contains(&path) {
                    found.push(path);
                }
            }
        }
    }
    found.sort();
    found
}

pub fn run_tui(initial_iso: Option<PathBuf>) -> Result<()> {
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = execute!(
                std::io::stdout(),
                DisableBracketedPaste,
                DisableMouseCapture
            );
            ratatui::restore();
        }
    }
    let mut terminal = ratatui::init();
    let _restore = Restore;
    execute!(std::io::stdout(), EnableMouseCapture, EnableBracketedPaste)?;
    let mut app = App::new(initial_iso);
    let mut hits = Hits::new();
    loop {
        app.drain_flash_events();
        app.poll_download();
        hits.clear();
        terminal.draw(|f| draw_ui(f, &mut app, &mut hits))?;
        while event::poll(Duration::from_millis(100))? {
            let quit = match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    // Never accept a destructive confirmation when the warning cannot fit.
                    if hits.is_empty()
                        && !matches!(key.code, KeyCode::Esc | KeyCode::Char('q' | 'c'))
                    {
                        break;
                    }
                    handle_key(&mut app, key)
                }
                Event::Mouse(mouse) if mouse.kind == MouseEventKind::Moved => continue,
                Event::Mouse(mouse) => handle_mouse(&mut app, mouse, &hits),
                Event::Paste(text) => {
                    if let AppScreen::Download {
                        url,
                        selection,
                        error,
                        job: None,
                    } = &mut app.screen
                    {
                        *selection = None;
                        error.clear();
                        *url = text.trim().to_owned();
                    } else if app.editing_text {
                        for c in text.chars().filter(|c| !c.is_control()) {
                            press(&mut app, KeyCode::Char(c));
                        }
                    }
                    false
                }
                _ => false,
            };
            if quit {
                return Ok(());
            }
            break;
        }
    }
}

fn press(app: &mut App, code: KeyCode) -> bool {
    handle_key(app, KeyEvent::new(code, KeyModifiers::NONE))
}

fn handle_mouse(app: &mut App, mouse: MouseEvent, hits: &Hits) -> bool {
    let pos = Position::new(mouse.column, mouse.row);
    let Some(&(area, target)) = hits.iter().find(|(rect, _)| rect.contains(pos)) else {
        return false;
    };
    let row = usize::from(mouse.row - area.y);
    match mouse.kind {
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            if app.editing_text {
                return false;
            }
            match target {
                Target::Devices if !app.devices.is_empty() => app.focus = FocusField::Device,
                Target::Field(FocusField::IsoPath) if !app.iso_candidates.is_empty() => {
                    app.focus = FocusField::IsoPath
                }
                Target::Files | Target::Catalog(_) => {}
                _ => return false,
            }
            return press(
                app,
                if mouse.kind == MouseEventKind::ScrollUp {
                    KeyCode::Up
                } else {
                    KeyCode::Down
                },
            );
        }
        MouseEventKind::Down(MouseButton::Left) => {}
        _ => return false,
    }
    if app.editing_text && !matches!(target, Target::Key(KeyCode::Esc | KeyCode::Enter)) {
        press(app, KeyCode::Enter);
    }
    match target {
        Target::Catalog(index) => {
            if let AppScreen::Download {
                selection,
                error,
                job: None,
                ..
            } = &mut app.screen
            {
                *selection = Some(index);
                error.clear();
            }
        }
        Target::Key(code) => return press(app, code),
        Target::Field(field) => {
            app.focus = field;
            if matches!(field, FocusField::Scheme | FocusField::FsMode)
                && mouse.column < area.x + area.width / 2
            {
                return press(app, KeyCode::Left);
            }
            return press(app, KeyCode::Enter);
        }
        Target::Devices => {
            let index = app.device_state.offset() + row;
            if index < app.devices.len() {
                app.focus = FocusField::Device;
                app.device_state.select(Some(index));
            }
        }
        Target::Files => {
            if let AppScreen::Browse(browser) = &mut app.screen {
                let index = browser.state.offset() + row;
                if index < browser.entries.len() {
                    browser.state.select(Some(index));
                    return press(app, KeyCode::Enter);
                }
            }
        }
    }
    false
}

fn handle_key(app: &mut App, mut key: KeyEvent) -> bool {
    // Match physical shortcuts on a Russian keyboard, never in text fields.
    if !app.editing_text
        && matches!(app.screen, AppScreen::Configure | AppScreen::Options)
        && let KeyCode::Char(c) = key.code
        && let Some((_, latin)) = "йцукенгшщзфывапролдячсмить"
            .chars()
            .zip("qwertyuiopasdfghjklzxcvbnm".chars())
            .find(|(ru, _)| *ru == c)
    {
        key.code = KeyCode::Char(latin);
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return true;
    }

    match &mut app.screen {
        AppScreen::Download {
            selection,
            url,
            job,
            error,
        } => match key.code {
            KeyCode::Esc if job.is_some() => {
                *job = None;
                error.clear();
            }
            KeyCode::Esc | KeyCode::Tab if selection.is_none() && job.is_none() => {
                *selection = Some(0);
                error.clear();
            }
            KeyCode::Esc => app.screen = AppScreen::Configure,
            _ if job.is_some() => {}
            KeyCode::Tab => {
                *selection = None;
                error.clear();
            }
            KeyCode::Up | KeyCode::Down if selection.is_some() => {
                let step = if key.code == KeyCode::Up {
                    CATALOG.len() - 1
                } else {
                    1
                };
                *selection = Some((selection.unwrap_or_default() + step) % CATALOG.len());
                error.clear();
            }
            KeyCode::Enter if selection.is_none() && !crate::download::official(url.trim()) => {
                *error = app.ui.bad_link.into()
            }
            KeyCode::Enter if !crate::doctor::command_exists("aria2c") => {
                *error = app.ui.need_aria.into()
            }
            KeyCode::Enter => {
                let image = selection.map(|index| &CATALOG[index]);
                let source = image.map_or(url.trim(), |i| i.url);
                match Download::start(source, image) {
                    Ok(active) => {
                        *job = Some(active);
                        error.clear();
                    }
                    Err(e) => *error = format!("{}: {e:#}", app.ui.failed_download),
                }
            }
            _ if selection.is_some() => {}
            KeyCode::Char(c) => url.push(c),
            KeyCode::Backspace => {
                url.pop();
            }
            KeyCode::Delete => url.clear(),
            _ => {}
        },
        AppScreen::Options => match key.code {
            KeyCode::Char('b') => app.check_blocks = !app.check_blocks,
            KeyCode::Char('v') => app.verify = !app.verify,
            KeyCode::Char('w') => app.portable = !app.portable,
            KeyCode::Left | KeyCode::Char('-') => app.index = app.index.saturating_sub(1).max(1),
            KeyCode::Right | KeyCode::Char('+') => app.index = app.index.saturating_add(1),
            KeyCode::Esc | KeyCode::Enter => {
                app.screen = AppScreen::Configure;
                app.focus = FocusField::Device;
                app.status_msg = format!("{}  /  {}", app.mode_label(), app.checks_label());
            }
            _ => {}
        },
        AppScreen::Browse(browser) => {
            let index = browser.state.selected().unwrap_or(0);
            match key.code {
                KeyCode::Esc => app.screen = AppScreen::Configure,
                KeyCode::Up => browser.state.select(Some(index.saturating_sub(1))),
                KeyCode::Down if index + 1 < browser.entries.len() => {
                    browser.state.select(Some(index + 1))
                }
                KeyCode::Enter | KeyCode::Backspace => {
                    let entry = if key.code == KeyCode::Backspace {
                        browser.dir.parent().map(|p| (p.to_owned(), true))
                    } else {
                        browser.entries.get(index).cloned()
                    };
                    if let Some((path, folder)) = entry {
                        if folder {
                            match Browser::open(path) {
                                Ok(next) => *browser = next,
                                Err(e) => browser.error = Some(e.to_string()),
                            }
                        } else {
                            app.iso_path = path.to_string_lossy().into_owned();
                            app.inspect_current_iso();
                            app.screen = AppScreen::Configure;
                            app.focus = FocusField::IsoPath;
                        }
                    }
                }
                _ => {}
            }
        }
        AppScreen::Confirm { .. } => match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                app.start_flash();
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                app.screen = AppScreen::Configure;
                app.status_msg = app.ui.cancelled.into();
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
                        if key.code == KeyCode::Esc {
                            let old = std::mem::take(&mut app.original_text);
                            match app.focus {
                                FocusField::IsoPath => app.iso_path = old,
                                FocusField::Label => app.label = old,
                                FocusField::LocalUser => app.local_user_buf = old,
                                _ => {}
                            }
                        } else if app.focus == FocusField::IsoPath {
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
                KeyCode::Char('l') => {
                    app.ui = app.ui.toggle();
                    app.status_msg = app.ui.select.into();
                }
                KeyCode::Char('d') => {
                    app.screen = AppScreen::Download {
                        selection: Some(0),
                        url: String::new(),
                        job: None,
                        error: String::new(),
                    }
                }
                KeyCode::Char('p') => app.screen = AppScreen::Options,
                KeyCode::Char('e') if app.is_dual_linux() => {
                    app.prefer_extract = !app.prefer_extract;
                    if app.use_extract() && app.fs_mode == FsMode::Ntfs {
                        app.fs_mode = FsMode::Auto;
                    }
                    app.status_msg = if app.use_extract() {
                        app.ui.extract_mode.into()
                    } else {
                        app.ui.raw_mode.into()
                    };
                }
                KeyCode::Char('o') => {
                    let path = PathBuf::from(app.iso_path.trim());
                    let dir = path
                        .parent()
                        .and_then(|p| p.canonicalize().ok())
                        .filter(|p| p.is_dir())
                        .or_else(|| std::env::current_dir().ok())
                        .unwrap_or_else(|| PathBuf::from("/"));
                    match Browser::open(dir) {
                        Ok(browser) => app.screen = AppScreen::Browse(browser),
                        Err(e) => app.status_msg = e.to_string(),
                    }
                }
                KeyCode::Tab => app.focus = app.focus.next(),
                KeyCode::BackTab => app.focus = app.focus.prev(),
                KeyCode::Char('r') => {
                    app.refresh_devices();
                }
                KeyCode::Char('a') => {
                    app.show_all_devices = !app.show_all_devices;
                    app.refresh_devices();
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
                        let next = app
                            .device_state
                            .selected()
                            .map_or(0, |i| (i + 1) % app.devices.len());
                        app.device_state.select(Some(next));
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
                                app.original_text = match app.focus {
                                    FocusField::IsoPath => app.iso_path.clone(),
                                    FocusField::Label => app.label.clone(),
                                    _ => app.local_user_buf.clone(),
                                };
                                app.editing_text = true;
                            }
                        }
                        FocusField::Scheme => {
                            app.scheme = app.scheme.next();
                            if key.code == KeyCode::Left {
                                app.scheme = app.scheme.next();
                            }
                        }
                        FocusField::FsMode => {
                            let left = key.code == KeyCode::Left;
                            app.fs_mode = if app.use_extract() {
                                match (app.fs_mode, left) {
                                    (FsMode::Auto, false) | (FsMode::Ext4, true) => FsMode::Fat32,
                                    (FsMode::Fat32, false) | (FsMode::Auto, true) => FsMode::Ext4,
                                    (FsMode::Ext4, false) | (FsMode::Fat32, true) => FsMode::Auto,
                                    _ => FsMode::Auto,
                                }
                            } else {
                                match (app.fs_mode, left) {
                                    (FsMode::Auto, false) | (FsMode::Ntfs, true) => FsMode::Fat32,
                                    (FsMode::Fat32, false) | (FsMode::Auto, true) => FsMode::Ntfs,
                                    _ => FsMode::Auto,
                                }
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
                        FocusField::StartButton
                            if key.code == KeyCode::Enter || key.code == KeyCode::Char(' ') =>
                        {
                            app.prepare_confirm();
                        }
                        FocusField::Device | FocusField::StartButton => {}
                    }
                }
                _ => {}
            }
            if app.portable {
                let back = matches!(
                    key.code,
                    KeyCode::BackTab | KeyCode::Up | KeyCode::Char('k')
                );
                app.focus = match app.focus {
                    FocusField::Scheme | FocusField::FsMode => {
                        if back {
                            FocusField::IsoPath
                        } else {
                            FocusField::Label
                        }
                    }
                    FocusField::BypassHw | FocusField::LocalUser => {
                        if back {
                            FocusField::Label
                        } else {
                            FocusField::StartButton
                        }
                    }
                    field => field,
                };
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

fn raw_kind_label(ui: &Text, kind: RawKind) -> &'static str {
    match kind {
        RawKind::HybridIso => ui.raw_hybrid,
        RawKind::DiskImage => ui.raw_disk,
    }
}

const ACCENT: Color = Color::LightCyan;
const BAR: Color = Color::Indexed(24);
const DIM: Color = Color::Indexed(245);

fn panel(title: &str, active: bool) -> Block<'_> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if active { ACCENT } else { DIM }))
        .title(Span::styled(
            title,
            Style::default()
                .fg(if active { ACCENT } else { Color::White })
                .add_modifier(Modifier::BOLD),
        ))
}

fn selected_style() -> Style {
    Style::default()
        .fg(Color::White)
        .bg(BAR)
        .add_modifier(Modifier::BOLD)
}

fn button(frame: &mut Frame, hits: &mut Hits, area: Rect, label: &str, code: KeyCode, bg: Color) {
    frame.render_widget(
        Paragraph::new(label).alignment(Alignment::Center).style(
            Style::default()
                .bg(bg)
                .fg(if bg == BAR {
                    Color::White
                } else {
                    Color::Black
                })
                .add_modifier(Modifier::BOLD),
        ),
        area,
    );
    hits.push((area, Target::Key(code)));
}

fn draw_ui(frame: &mut Frame, app: &mut App, hits: &mut Hits) {
    use Constraint::{Length, Min};
    let ui = app.ui;
    let area = frame.area();
    if area.width < 72 || area.height < 20 {
        frame.render_widget(Paragraph::new(ui.resize).wrap(Wrap { trim: true }), area);
        return;
    }
    let [head, body, status, actions] =
        Layout::vertical([Length(1), Min(16), Length(2), Length(1)]).areas(area);
    let [brand, mode, language, quit] =
        Layout::horizontal([Min(30), Length(12), Length(8), Length(10)]).areas(head);
    frame.render_widget(
        Paragraph::new(" bootforge  /  usb writer   x64 + arm64").style(selected_style()),
        brand,
    );
    let (badge, color) = if is_root() {
        ("root", Color::LightGreen)
    } else {
        (ui.preview, Color::Yellow)
    };
    frame.render_widget(
        Paragraph::new(badge)
            .alignment(Alignment::Center)
            .style(Style::default().fg(color).bg(BAR)),
        mode,
    );
    match &mut app.screen {
        AppScreen::Download {
            selection,
            url,
            job,
            error,
        } => {
            let [list, progress] = Layout::vertical([Length(11), Min(5)]).areas(body);
            let [start, custom, back] =
                Layout::horizontal([Min(18), Length(29), Length(18)]).areas(actions);
            if let Some(selected) = selection {
                let block = panel(ui.catalog, true);
                let inner = block.inner(list);
                frame.render_widget(block, list);
                frame.render_widget(
                    Paragraph::new(ui.catalog_help).style(Style::default().fg(ACCENT)),
                    inner,
                );
                for (index, image) in CATALOG.iter().enumerate() {
                    let area = Rect::new(inner.x, inner.y + 1 + index as u16, inner.width, 1);
                    let active = *selected == index;
                    let line = format!(
                        " {}  {:<34}  {}   {:>10}",
                        if active { ">" } else { " " },
                        image.title,
                        image.language,
                        format_bytes(image.size)
                    );
                    frame.render_widget(
                        Paragraph::new(line).style(if active {
                            selected_style()
                        } else {
                            Style::default()
                        }),
                        area,
                    );
                    if job.is_none() {
                        hits.push((area, Target::Catalog(index)));
                    }
                }
            } else {
                let [intro, link] = Layout::vertical([Length(5), Min(3)]).areas(list);
                frame.render_widget(Paragraph::new(ui.download_help), intro);
                let display = url.split('?').next().unwrap_or_default();
                frame.render_widget(
                    Paragraph::new(format!(
                        "{display}{}",
                        if url.contains('?') { "?..." } else { "_" }
                    ))
                    .wrap(Wrap { trim: false })
                    .block(panel(ui.url, true)),
                    link,
                );
            }
            if let Some(active) = job {
                let bytes = active.bytes();
                let elapsed = active.started.elapsed().as_secs_f64().max(0.1);
                let speed = format_bytes((bytes as f64 / elapsed) as u64);
                let [stats, bar] = Layout::vertical([Length(1), Length(3)]).areas(progress);
                frame.render_widget(
                    Paragraph::new(format!(
                        " {}: {}  /  {speed}/s  /  {elapsed:.0}s",
                        ui.downloading,
                        format_bytes(bytes)
                    )),
                    stats,
                );
                if let Some(total) = active.total {
                    let ratio = (bytes as f64 / total as f64).min(1.);
                    frame.render_widget(
                        Gauge::default()
                            .block(panel(" aria2 ", true))
                            .ratio(ratio)
                            .gauge_style(Style::default().fg(ACCENT))
                            .label(format!("~{:.1}%", ratio * 100.)),
                        bar,
                    );
                }
            } else {
                let folder = std::env::current_dir().unwrap_or_default();
                frame.render_widget(
                    Paragraph::new(format!(" {}: {}", ui.save_here, folder.display()))
                        .wrap(Wrap { trim: true }),
                    progress,
                );
                frame.render_widget(
                    Paragraph::new(error.as_str())
                        .wrap(Wrap { trim: true })
                        .style(Style::default().fg(Color::LightRed)),
                    status,
                );
                button(
                    frame,
                    hits,
                    custom,
                    &format!(
                        "tab  {}",
                        if selection.is_some() {
                            ui.custom
                        } else {
                            ui.catalog.trim()
                        }
                    ),
                    KeyCode::Tab,
                    BAR,
                );
                button(
                    frame,
                    hits,
                    start,
                    ui.start_download,
                    KeyCode::Enter,
                    ACCENT,
                );
            }
            button(frame, hits, back, ui.cancel, KeyCode::Esc, BAR);
        }
        AppScreen::Options => {
            let [scan, verify, mode, index, info] =
                Layout::vertical([Length(2), Length(2), Length(2), Length(2), Min(6)]).areas(body);
            for (rect, key, active, name) in [
                (scan, 'b', app.check_blocks, ui.scan_toggle),
                (verify, 'v', app.verify, ui.verify_toggle),
                (mode, 'w', app.portable, ui.portable_toggle),
            ] {
                button(
                    frame,
                    hits,
                    Rect { height: 1, ..rect },
                    &format!("[{}]  {name}", if active { "x" } else { " " }),
                    KeyCode::Char(key),
                    if active { ACCENT } else { BAR },
                );
            }
            if app.portable {
                let [prev, number, next] = Layout::horizontal([Length(18), Min(10), Length(18)])
                    .areas(Rect { height: 1, ..index });
                button(frame, hits, prev, ui.previous, KeyCode::Left, BAR);
                button(frame, hits, next, ui.next, KeyCode::Right, BAR);
                frame.render_widget(
                    Paragraph::new(format!("{}: {}", ui.index, app.index))
                        .alignment(Alignment::Center),
                    number,
                );
            }
            frame.render_widget(
                Paragraph::new(ui.options_help).block(panel(ui.write_options, false)),
                info,
            );
            button(frame, hits, actions, ui.back, KeyCode::Enter, ACCENT);
        }
        AppScreen::Browse(browser) => {
            let [path, list, hint] = Layout::vertical([Length(1), Min(3), Length(1)]).areas(body);
            frame.render_widget(
                Paragraph::new(browser.dir.display().to_string())
                    .style(Style::default().fg(ACCENT)),
                path,
            );
            let items = browser.entries.iter().map(|(p, folder)| {
                let name = p.file_name().unwrap_or_default().to_string_lossy();
                if browser.dir.parent() == Some(p) {
                    ListItem::new("  ../")
                } else if *folder {
                    ListItem::new(format!("  {name}/")).style(Style::default().fg(ACCENT))
                } else {
                    ListItem::new(format!("  {name}"))
                }
            });
            let block = panel(ui.choose, true);
            hits.push((block.inner(list), Target::Files));
            frame.render_stateful_widget(
                List::new(items)
                    .block(block)
                    .highlight_symbol("> ")
                    .highlight_style(selected_style()),
                list,
                &mut browser.state,
            );
            frame.render_widget(
                Paragraph::new(browser.error.as_deref().unwrap_or(ui.picker_help)),
                hint,
            );
            let [up, cancel] = Layout::horizontal([Min(12), Length(18)]).areas(actions);
            button(frame, hits, up, ui.parent, KeyCode::Backspace, BAR);
            button(frame, hits, cancel, ui.cancel, KeyCode::Esc, ACCENT);
        }
        AppScreen::Confirm { summary } => {
            let width = body.width.saturating_sub(4).min(92);
            let height = body.height.min(18);
            let popup = Rect::new(
                body.x + (body.width - width) / 2,
                body.y + (body.height - height) / 2,
                width,
                height,
            );
            let block = panel(ui.confirm, true).border_style(Style::default().fg(Color::LightRed));
            let [warning, details, buttons] =
                Layout::vertical([Length(2), Min(7), Length(1)]).areas(block.inner(popup));
            frame.render_widget(block, popup);
            frame.render_widget(
                Paragraph::new(ui.warning).style(
                    Style::default()
                        .fg(Color::LightRed)
                        .add_modifier(Modifier::BOLD),
                ),
                warning,
            );
            frame.render_widget(
                Paragraph::new(
                    summary
                        .iter()
                        .map(|s| Line::from(s.as_str()))
                        .collect::<Vec<_>>(),
                )
                .wrap(Wrap { trim: false }),
                details,
            );
            let [erase, _, cancel] =
                Layout::horizontal([Length(23), Min(1), Length(18)]).areas(buttons);
            button(
                frame,
                hits,
                erase,
                ui.erase,
                KeyCode::Char('y'),
                Color::LightRed,
            );
            button(frame, hits, cancel, ui.cancel, KeyCode::Esc, ACCENT);
        }
        AppScreen::Flashing => {
            draw_flashing(frame, body, app);
            if app
                .flash_rt
                .as_ref()
                .is_some_and(|r| r.finished_msg.is_some() || r.error_msg.is_some())
            {
                button(frame, hits, actions, ui.back, KeyCode::Enter, ACCENT);
                button(frame, hits, quit, ui.quit, KeyCode::Char('q'), BAR);
            } else {
                frame.render_widget(
                    Paragraph::new(ui.keep).style(Style::default().fg(Color::Yellow)),
                    status,
                );
            }
        }
        AppScreen::Configure => {
            draw_configure(frame, body, app, hits);
            frame.render_widget(
                Paragraph::new(app.status_msg.as_str())
                    .wrap(Wrap { trim: true })
                    .style(Style::default().fg(Color::Yellow)),
                status,
            );
            if app.editing_text {
                let [save, cancel] = Layout::horizontal([Min(10), Length(20)]).areas(actions);
                button(frame, hits, save, ui.apply, KeyCode::Enter, ACCENT);
                button(frame, hits, cancel, ui.cancel, KeyCode::Esc, BAR);
            } else {
                button(
                    frame,
                    hits,
                    language,
                    ui.language,
                    KeyCode::Char('l'),
                    ACCENT,
                );
                button(frame, hits, quit, ui.quit, KeyCode::Char('q'), BAR);
                let [refresh, filter, options, download, start] =
                    Layout::horizontal([Length(12), Length(14), Min(12), Length(13), Length(20)])
                        .areas(actions);
                button(frame, hits, refresh, ui.refresh, KeyCode::Char('r'), BAR);
                button(
                    frame,
                    hits,
                    filter,
                    if app.show_all_devices {
                        ui.usb_only
                    } else {
                        ui.all_disks
                    },
                    KeyCode::Char('a'),
                    ACCENT,
                );
                button(frame, hits, options, ui.options, KeyCode::Char('p'), BAR);
                button(
                    frame,
                    hits,
                    download,
                    ui.download,
                    KeyCode::Char('d'),
                    ACCENT,
                );
                let focused = app.focus == FocusField::StartButton;
                frame.render_widget(
                    Paragraph::new(if focused {
                        format!("> {} <", ui.review)
                    } else {
                        ui.review.to_owned()
                    })
                    .alignment(Alignment::Center)
                    .style(
                        Style::default()
                            .fg(Color::Black)
                            .bg(if focused {
                                Color::White
                            } else {
                                Color::LightGreen
                            })
                            .add_modifier(Modifier::BOLD),
                    ),
                    start,
                );
                hits.push((start, Target::Field(FocusField::StartButton)));
            }
        }
    }
}

fn draw_configure(frame: &mut Frame, area: Rect, app: &mut App, hits: &mut Hits) {
    use Constraint::{Length, Min, Percentage};
    use FocusField::*;
    let ui = app.ui;
    let [left, right] = Layout::horizontal([Percentage(50), Percentage(50)]).areas(area);
    let [drives, source, info] = Layout::vertical([Percentage(36), Length(3), Min(7)]).areas(left);
    let [scheme, fs, label, options] =
        Layout::vertical([Length(3), Length(3), Length(3), Min(7)]).areas(right);
    let drive_box = panel(
        if app.show_all_devices {
            ui.disks
        } else {
            ui.drives
        },
        app.focus == Device,
    );
    let inner = drive_box.inner(drives);
    frame.render_widget(drive_box, drives);
    hits.push((inner, Target::Devices));
    if app.devices.is_empty() {
        frame.render_widget(
            Paragraph::new(ui.empty).style(Style::default().fg(DIM)),
            inner,
        );
    } else {
        let items = app.devices.iter().map(|d| {
            if d.is_system_disk || d.read_only {
                let reason = if d.is_system_disk {
                    ui.system
                } else {
                    ui.readonly
                };
                ListItem::new(format!("[{reason}] {}", d.display_label()))
                    .style(Style::default().fg(Color::LightRed))
            } else {
                ListItem::new(d.display_label())
            }
        });
        frame.render_stateful_widget(
            List::new(items)
                .highlight_symbol("> ")
                .highlight_style(selected_style()),
            inner,
            &mut app.device_state,
        );
    }
    let [path, browse] = Layout::horizontal([Min(10), Length(12)]).areas(source);
    let input = |value: &str, field, empty: &str, width: u16| {
        let text = if app.editing_text && app.focus == field {
            format!("{value}_")
        } else if value.is_empty() {
            empty.to_string()
        } else {
            value.to_string()
        };
        let offset = Line::from(text.as_str())
            .width()
            .saturating_sub(width as usize);
        Paragraph::new(text).scroll((0, offset as u16))
    };
    frame.render_widget(
        input(&app.iso_path, IsoPath, ui.path, path.width - 2)
            .block(panel(ui.image_title, app.focus == IsoPath)),
        path,
    );
    hits.push((path, Target::Field(IsoPath)));
    button(
        frame,
        hits,
        Rect::new(browse.x, browse.y + 1, browse.width, 1),
        ui.browse,
        KeyCode::Char('o'),
        BAR,
    );
    let lines = if app.use_raw() {
        if let Some(r) = &app.raw_info {
            vec![
                Line::styled(
                    format!(
                        " {} / {}",
                        raw_kind_label(ui, r.kind),
                        format_bytes(r.size_bytes)
                    ),
                    Style::default().fg(Color::LightGreen),
                ),
                Line::from(format!(
                    " iso9660: {}   el torito: {}",
                    ui.flag(r.has_iso9660),
                    ui.flag(r.has_eltorito)
                )),
                Line::from(format!(
                    " mbr: {}   bootable: {}   gpt: {}",
                    ui.flag(r.has_mbr_sig && r.has_mbr_table),
                    ui.flag(r.bootable_mbr),
                    ui.flag(r.has_gpt)
                )),
                Line::styled(
                    format!(" {}", ui.raw_mode),
                    Style::default().fg(Color::Yellow),
                ),
            ]
        } else {
            Vec::new()
        }
    } else if app.use_extract() {
        if let Some(i) = &app.extract_info {
            vec![
                Line::styled(
                    format!(
                        " linux iso / {} / {}: {}",
                        format_bytes(i.total_content_bytes),
                        ui.files,
                        i.file_count
                    ),
                    Style::default().fg(Color::LightGreen),
                ),
                Line::from(format!(
                    " efi: {}{}{}",
                    if i.has_bootx64 { "x64 " } else { "" },
                    if i.has_bootaa64 { "arm64 " } else { "" },
                    if i.has_bootia32 { "ia32" } else { "" }
                )),
                Line::from(format!(
                    " syslinux: {}   grub: {}",
                    ui.flag(i.has_isolinux_cfg || i.has_syslinux_cfg),
                    ui.flag(i.has_boot_grub_cfg)
                )),
                Line::styled(
                    format!(" {}", ui.extract_mode),
                    Style::default().fg(Color::Yellow),
                ),
            ]
        } else {
            Vec::new()
        }
    } else if let Some(i) = &app.iso_info {
        let mut lines = vec![
            Line::styled(
                format!(
                    " {} / {} / {}: {}",
                    match i.arch {
                        crate::types::TargetArch::X64 => "x64".into(),
                        crate::types::TargetArch::Unknown => "?".into(),
                        _ => i.arch.to_string().to_lowercase(),
                    },
                    format_bytes(i.total_content_bytes),
                    ui.files,
                    i.file_count
                ),
                Style::default().fg(Color::LightGreen),
            ),
            Line::from(format!(
                " {}: {} / {}",
                ui.suggested,
                if i.recommended_scheme == PartitionScheme::Gpt {
                    "gpt"
                } else {
                    "mbr"
                },
                ui.filesystem(i.recommended_fs)
            )),
            Line::from(format!(
                " efi: {}{}{}",
                if i.has_bootx64 { "x64 " } else { "" },
                if i.has_bootaa64 { "arm64 " } else { "" },
                if i.has_bootia32 { "ia32" } else { "" }
            )),
        ];
        if let Some(size) = i.install_wim_size {
            lines.push(Line::from(format!(" install.wim: {}", format_bytes(size))));
        } else if let Some(size) = i.install_esd_size {
            lines.push(Line::from(format!(" install.esd: {}", format_bytes(size))));
        }
        lines.extend(i.warnings.iter().map(|s| {
            let message = match s.as_str() {
                iso::NO_SPLIT => ui.no_split,
                iso::NO_EFI => ui.no_efi,
                iso::ARM_GPT => ui.arm,
                other => other,
            };
            Line::styled(format!(" ! {message}"), Style::default().fg(Color::Yellow))
        }));
        lines
    } else if let Some(error) = &app.iso_error {
        vec![Line::styled(
            error.as_str(),
            Style::default().fg(Color::LightRed),
        )]
    } else {
        vec![Line::from(ui.no_iso)]
    };
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(panel(ui.details, false)),
        info,
    );
    let is_raw = app.use_raw();
    for (rect, title, value, field) in [
        (
            scheme,
            ui.scheme,
            if is_raw {
                ui.raw_mode
            } else if app.portable {
                "gpt"
            } else {
                match app.scheme {
                    SchemeChoice::Auto => ui.auto,
                    SchemeChoice::Gpt => "gpt",
                    SchemeChoice::Mbr => "mbr",
                }
            },
            Scheme,
        ),
        (
            fs,
            ui.fs,
            if is_raw {
                ui.raw_mode
            } else if app.portable {
                "ntfs + efi"
            } else {
                match app.fs_mode {
                    crate::types::FsMode::Auto => ui.auto,
                    crate::types::FsMode::Fat32 => ui.split,
                    crate::types::FsMode::Ntfs => "ntfs + uefi:ntfs",
                    crate::types::FsMode::Ext4 => "ext4",
                }
            },
            FsMode,
        ),
    ] {
        frame.render_widget(
            Paragraph::new(if app.portable || is_raw {
                value.to_owned()
            } else {
                format!("<  {value}  >")
            })
            .alignment(Alignment::Center)
            .block(panel(title, !is_raw && app.focus == field)),
            rect,
        );
        if !app.portable && !is_raw {
            hits.push((rect, Target::Field(field)));
        }
    }
    let label_title = format!(" {} ", ui.label);
    frame.render_widget(
        input(&app.label, Label, ui.label, label.width - 2)
            .block(panel(&label_title, app.focus == Label)),
        label,
    );
    if !is_raw {
        hits.push((label, Target::Field(Label)));
    }
    if app.portable {
        frame.render_widget(
            Paragraph::new(format!(
                " windows to go #{}\n x64 uefi  /  {}\n\n {}",
                app.index, ui.experimental, ui.options
            ))
            .block(panel(ui.portable, true)),
            options,
        );
        hits.push((options, Target::Key(KeyCode::Char('p'))));
        return;
    }
    if is_raw || app.use_extract() {
        let note = if is_raw { ui.raw_note } else { ui.extract_note };
        let switch = if app.is_dual_linux() {
            Some(if is_raw {
                ui.extract_switch
            } else {
                ui.raw_switch
            })
        } else {
            None
        };
        let text = switch
            .map(|hint| format!("{hint}\n{note}"))
            .unwrap_or_else(|| note.to_string());
        let title = if is_raw {
            ui.raw_image
        } else {
            " 04  linux extract "
        };
        frame.render_widget(
            Paragraph::new(text)
                .wrap(Wrap { trim: true })
                .block(panel(title, false)),
            options,
        );
        if app.is_dual_linux() {
            hits.push((options, Target::Key(KeyCode::Char('e'))));
        }
        return;
    }
    let tweaks = [
        (BypassHw, app.tweaks.bypass_hw_checks, ui.hardware),
        (BypassNro, app.tweaks.bypass_nro, ui.offline),
        (DisableBitlocker, app.tweaks.disable_bitlocker, ui.bitlocker),
        (DisableTelemetry, app.tweaks.disable_telemetry, ui.privacy),
    ];
    let block = panel(
        ui.setup,
        app.focus == LocalUser || tweaks.iter().any(|t| t.0 == app.focus),
    );
    let rows = block.inner(options);
    frame.render_widget(block, options);
    for (idx, (field, checked, text)) in tweaks.into_iter().enumerate() {
        let row = Rect::new(rows.x, rows.y + idx as u16, rows.width, 1);
        let style = if app.focus == field {
            selected_style()
        } else {
            Style::default()
        };
        let mark = if checked {
            Span::styled(" [x] ", Style::default().fg(Color::LightGreen))
        } else {
            Span::raw(" [ ] ")
        };
        frame.render_widget(
            Paragraph::new(Line::from(vec![mark, Span::raw(text)])).style(style),
            row,
        );
        hits.push((row, Target::Field(field)));
    }
    let user = Rect::new(rows.x, rows.y + 4, rows.width, 1);
    let [caption, value] = Layout::horizontal([Length(14), Min(1)]).areas(user);
    let style = if app.focus == LocalUser {
        selected_style()
    } else {
        Style::default()
    };
    frame.render_widget(Paragraph::new(ui.admin).style(style), caption);
    frame.render_widget(
        input(&app.local_user_buf, LocalUser, ui.unset, value.width).style(style),
        value,
    );
    hits.push((user, Target::Field(LocalUser)));
}

fn draw_flashing(frame: &mut Frame, area: Rect, app: &App) {
    let ui = app.ui;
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

    let phase = ui.phase(rt.phase);
    let status_line = if rt.finished_msg.is_some() {
        Line::from(Span::styled(
            ui.done,
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ))
    } else if let Some(ref err) = rt.error_msg {
        Line::from(Span::styled(
            format!("{}: {err}", ui.error),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ))
    } else if rt.phase == FlashPhase::SyncBuffers {
        Line::from(Span::styled(
            format!("{phase} | {}: {}", ui.pending, format_bytes(rt.dirty_bytes)),
            Style::default().fg(Color::Yellow),
        ))
    } else {
        Line::from(format!(
            "{phase} | {}",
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
            .block(Block::default().borders(Borders::ALL).title(ui.status)),
        chunks[0],
    );

    let gauge_label = if rt.total_bytes == 0 {
        format!("{phase}   /   {elapsed:.0}s")
    } else {
        format!(
            "{:.1}%  ({} / {}  @ {}/s)",
            ratio * 100.0,
            format_bytes(rt.bytes_copied),
            format_bytes(rt.total_bytes),
            format_bytes(speed_bps)
        )
    };
    let gauge = Gauge::default()
        .block(Block::default().borders(Borders::ALL).title(ui.progress))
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
            .block(Block::default().borders(Borders::ALL).title(ui.log)),
        chunks[2],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn render(app: &mut App, width: u16, height: u16) -> Hits {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut hits = Hits::new();
        terminal
            .draw(|frame| draw_ui(frame, app, &mut hits))
            .unwrap();
        hits
    }

    fn click(app: &mut App, hits: &Hits, column: u16, row: u16) {
        let mouse = MouseEvent {
            column,
            row,
            modifiers: KeyModifiers::NONE,
            kind: MouseEventKind::Down(MouseButton::Left),
        };
        assert!(!handle_mouse(app, mouse, hits));
        assert!(!handle_mouse(
            app,
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                ..mouse
            },
            hits
        ));
    }

    #[test]
    fn catalog_selection_and_manual_link_do_not_start_a_download() {
        let mut app = App::empty();
        press(&mut app, KeyCode::Char('d'));
        let hits = render(&mut app, 72, 20);
        click(&mut app, &hits, 16, 9);
        assert!(matches!(
            app.screen,
            AppScreen::Download {
                selection: Some(6),
                job: None,
                ..
            }
        ));
        press(&mut app, KeyCode::Down);
        assert!(matches!(
            app.screen,
            AppScreen::Download {
                selection: Some(7),
                ..
            }
        ));
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('x'));
        press(&mut app, KeyCode::Enter);
        assert!(
            matches!(&app.screen, AppScreen::Download { selection: None, job: None, error, .. } if error == app.ui.bad_link)
        );
        press(&mut app, KeyCode::Esc);
        assert!(matches!(
            app.screen,
            AppScreen::Download {
                selection: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn language_switch_keeps_paths_and_text_input_intact() {
        let mut app = App::empty();
        app.ui = &locale::EN;
        app.iso_path = "/Data/Win11.ISO".into();
        let hits = render(&mut app, 72, 20);
        click(&mut app, &hits, 57, 0);
        assert_eq!(app.ui.quit, "q  выход");
        assert_eq!(app.iso_path, "/Data/Win11.ISO");
        app.focus = FocusField::LocalUser;
        press(&mut app, KeyCode::Enter);
        for c in "ДимаL".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('д'));
        assert_eq!(app.ui.quit, "q  quit");
        assert_eq!(app.local_user_buf, "ДимаL");
    }

    #[test]
    fn portable_options_do_not_mutate_installer_settings() {
        let mut app = App::empty();
        press(&mut app, KeyCode::Char('p'));
        let hits = render(&mut app, 72, 20);
        for row in [1, 3, 5] {
            click(&mut app, &hits, 25, row);
        }
        let hits = render(&mut app, 72, 20);
        click(&mut app, &hits, 66, 7);
        click(&mut app, &hits, 36, 19);
        assert!(app.portable && app.check_blocks && app.verify);
        assert_eq!(app.index, 2);
        assert!(matches!(app.screen, AppScreen::Configure));
        let hits = render(&mut app, 72, 20);
        assert!(
            !hits.iter().any(|(_, t)| matches!(
                t,
                Target::Field(FocusField::Scheme | FocusField::BypassHw)
            ))
        );
        assert!(app.tweaks.bypass_hw_checks);
    }

    #[test]
    fn click_toggles_once_and_cancel_restores_label() {
        let mut app = App::empty();
        let hits = render(&mut app, 80, 24);
        click(&mut app, &hits, 48, 11);
        assert!(!app.tweaks.bypass_hw_checks);
        click(&mut app, &hits, 50, 8);
        press(&mut app, KeyCode::Char('!'));
        assert_eq!(app.label, "win_install!");
        let editing = render(&mut app, 80, 24);
        click(&mut app, &editing, 75, 23);
        assert_eq!(app.label, "win_install");
        assert!(!app.editing_text);
    }

    #[test]
    fn confirmation_is_modal_and_does_not_reuse_start_position() {
        for (width, height) in [(72, 20), (80, 24), (132, 40)] {
            let mut app = App::empty();
            app.screen = AppScreen::Confirm {
                summary: vec!["Target USB: /dev/test".into()],
            };
            let hits = render(&mut app, width, height);
            click(&mut app, &hits, width - 8, height - 1);
            assert!(matches!(app.screen, AppScreen::Confirm { .. }));
            assert_eq!(hits.len(), 2);
            let cancel = hits
                .iter()
                .find(|(_, t)| matches!(t, Target::Key(KeyCode::Esc)))
                .unwrap()
                .0;
            click(&mut app, &hits, cancel.x, cancel.y);
            assert!(matches!(app.screen, AppScreen::Configure));
        }
    }

    #[test]
    fn hybrid_iso_selects_raw_mode_in_tui() {
        let dir = tempfile::tempdir().unwrap();
        let mut image = vec![0u8; 64 * 1024];
        image[510] = 0x55;
        image[511] = 0xAA;
        image[446] = 0x80;
        image[446 + 4] = 0x17;
        image[32768] = 1;
        image[32769..32774].copy_from_slice(b"CD001");
        let path = dir.path().join("linux.iso");
        fs::write(&path, image).unwrap();

        let mut app = App::empty();
        app.ui = &locale::EN;
        app.iso_path = path.to_string_lossy().into_owned();
        app.inspect_current_iso();
        assert!(app.raw_info.is_some());
        assert!(app.iso_info.is_none());
        assert_eq!(app.mode_label(), "raw (dd)");
        let hits = render(&mut app, 80, 24);
        assert!(
            !hits
                .iter()
                .any(|(_, t)| matches!(t, Target::Field(FocusField::Scheme | FocusField::FsMode)))
        );
    }

    #[test]
    fn extract_mode_toggle_switches_linux_modes() {
        let path = PathBuf::from("/tmp/linux-test.iso");
        let mut app = App::empty();
        app.ui = &locale::EN;
        app.iso_path = path.to_string_lossy().into_owned();
        app.raw_info = Some(RawImageInfo {
            path: path.clone(),
            size_bytes: 4096,
            kind: RawKind::HybridIso,
            has_iso9660: true,
            has_gpt: false,
            has_mbr_sig: true,
            has_mbr_table: true,
            bootable_mbr: true,
            has_eltorito: true,
        });
        app.extract_info = Some(IsoInfo {
            path: path.clone(),
            iso_size_bytes: 4096,
            volume_label: Some("LINUX".into()),
            total_content_bytes: 2048,
            file_count: 3,
            arch: crate::types::TargetArch::X64,
            has_bootx64: true,
            has_bootaa64: false,
            has_bootia32: false,
            has_bootmgr: false,
            has_setup_exe: false,
            has_isolinux_cfg: true,
            has_syslinux_cfg: false,
            has_boot_grub_cfg: false,
            install_wim_path: None,
            install_wim_size: None,
            install_esd_path: None,
            install_esd_size: None,
            boot_wim_path: None,
            oversized_files: Vec::new(),
            recommended_scheme: PartitionScheme::Gpt,
            recommended_fs: ResolvedFsMode::Fat32,
            warnings: Vec::new(),
        });
        assert!(app.is_dual_linux());
        assert_eq!(app.mode_label(), "raw (dd)");
        let hits = render(&mut app, 80, 24);
        assert!(
            hits.iter()
                .any(|(_, t)| matches!(t, Target::Key(KeyCode::Char('e'))))
        );
        assert!(
            !hits
                .iter()
                .any(|(_, t)| matches!(t, Target::Field(FocusField::Scheme | FocusField::FsMode)))
        );

        press(&mut app, KeyCode::Char('e'));
        assert!(app.use_extract());
        assert_eq!(app.mode_label(), app.ui.extract_mode);
        let hits = render(&mut app, 80, 24);
        assert!(
            hits.iter()
                .any(|(_, t)| matches!(t, Target::Field(FocusField::Scheme | FocusField::FsMode)))
        );
        let note = hits
            .iter()
            .find(|(_, t)| matches!(t, Target::Key(KeyCode::Char('e'))))
            .unwrap()
            .0;
        click(&mut app, &hits, note.x + 2, note.y + 1);
        assert!(app.use_raw());
        assert_eq!(app.mode_label(), "raw (dd)");
    }

    #[test]
    fn picker_click_respects_scroll_offset_and_iso_filter() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..24 {
            fs::create_dir(dir.path().join(format!("folder-{i:02}"))).unwrap();
        }
        fs::write(dir.path().join("skip.txt"), []).unwrap();
        fs::write(dir.path().join("win.ISO"), []).unwrap();
        fs::write(dir.path().join("linux.img"), []).unwrap();
        let mut browser = Browser::open(dir.path().to_owned()).unwrap();
        assert_eq!(browser.entries.len(), 27);
        browser.state.select(Some(24));
        let mut app = App::empty();
        app.screen = AppScreen::Browse(browser);
        let hits = render(&mut app, 80, 24);
        let list = hits
            .iter()
            .find(|(_, t)| matches!(t, Target::Files))
            .unwrap()
            .0;
        click(&mut app, &hits, list.x, list.bottom() - 1);
        let AppScreen::Browse(browser) = app.screen else {
            panic!("expected folder")
        };
        assert_eq!(browser.dir, dir.path().join("folder-23"));
    }
}
