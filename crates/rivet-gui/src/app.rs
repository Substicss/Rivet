//! The main window. One small Rufus-style window: source, destination,
//! options, the file process bar, a status line and a big Start button, with
//! expandable Details (file list, component picker, routes/layout) and Limits
//! panels.
//!
//! State lives in `App`, reached from the window procedure through a leaked
//! `&'static`. Everything mutable is in `Cell`/`RefCell` with short borrows,
//! because Win32 calls re-enter the window procedure.

use crate::job::{self, Event, Kind, PlanInfo, Request, Tone, TorrentOpts, Worker};
use crate::model::{self, Check, Col, Rows, Scale, Tree};
use crate::procbar;
use crate::theme::{self, Palette, cref};
use crate::ui::{self, child, rect, scale, send, set_font, wide};
use rivet_core::Control;
use rivet_core::download::{DownloadSpec, Overwrite, human};
use rivet_core::items::{ItemStage, Items};
use rivet_core::limits::{LimitSettings, Limits, Monitor, Profile, Usage};
use rivet_core::progress::{Progress, Stage};
use rivet_core::route::{Router, Rule};
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Instant;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetFocus, SetFocus, VK_RETURN,
};
use windows_sys::Win32::UI::Shell::{DragFinish, DragQueryFileW, DragQueryPoint, HDROP};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

// ---- control IDs -------------------------------------------------------------

const ID_SOURCE: u16 = 100;
const ID_SRC_BROWSE: u16 = 101;
const ID_DEST: u16 = 102;
const ID_DEST_BROWSE: u16 = 103;
const ID_PROFILE: u16 = 110;
const ID_EXTRACT: u16 = 111;
const ID_KEEP: u16 = 112;
const ID_LINK: u16 = 113;
const ID_OVERWRITE: u16 = 114;
const ID_DHT: u16 = 115;
const ID_SEED: u16 = 116;
const ID_START: u16 = 120;
const ID_CANCEL: u16 = 121;
const ID_DETAILS: u16 = 122;
const ID_LIMITS: u16 = 123;
const ID_PRESET: u16 = 124;
const ID_QUEUE: u16 = 125;
const ID_WHEN: u16 = 126;
const ID_QUEUE_VIEW: u16 = 147;
const ID_QUEUE_CLEAR: u16 = 148;
const ID_POST_EDIT0: u16 = 150; // 150..154: name, target, path, run
const ID_POST_TOGGLE0: u16 = 160; // 160..164: start menu, desktop, entry, portable
const POST_EDITS: usize = 4;
const POST_TOGGLES: usize = 4;
const POST_TOGGLE_NAMES: [&str; POST_TOGGLES] = [
    "Start &Menu shortcut",
    "Desktop shortcut",
    "Apps && Features entry",
    "Portable",
];
const POST_CUES: [&str; POST_EDITS] = [
    "Name (default: from the download)",
    "Program for shortcuts, e.g. bin\\game.exe (default: the only .exe)",
    "Folder to add to your PATH, e.g. bin (empty: none)",
    "Command to run after installing, in the install folder (empty: none)",
];
const ID_TAB0: u16 = 130; // 130..=132
const ID_FILTER: u16 = 140;
const ID_LIST: u16 = 141;
const ID_TREE: u16 = 142;
const ID_ROUTES: u16 = 143;
const ID_LAYOUT: u16 = 144;
const ID_EXPORT: u16 = 145;
const ID_OPEN: u16 = 146;
const ID_SLIDER0: u16 = 200; // 200..207
const ID_NUM0: u16 = 220; // 220..227
const ID_AUTO0: u16 = 230; // 230..234: game, battery, metered, busy
const ID_AUTO_CPU: u16 = 236;
const ID_AUTO_APPS: u16 = 237;
const ID_AUTO_SCHED: u16 = 238;
const AUTO_NAMES: [&str; 4] = ["Game", "Battery", "Metered", "PC busy"];
const AUTO_CHOICES: [&str; 4] = ["Off", "Pause", "Quiet", "Background"];
/// Rows of automatic rules under the limits.
const AUTO_ROWS: i32 = 3;

const TIMER_TICK: usize = 1;
const TIMER_PLAN: usize = 2;
const TIMER_ROUTES: usize = 3;
const TIMER_PROBE: usize = 4;
const TIMER_SNAPSHOT: usize = 5;
const WM_JOB: u32 = WM_APP + 1;
const WM_TREE_SYNC: u32 = WM_APP + 2;
const TBM_GETPOS: u32 = WM_USER;

const LIMIT_ROWS: usize = 7;
const LIMIT_NAMES: [&str; LIMIT_ROWS] = [
    "Download",
    "Upload",
    "Disk writes",
    "CPU",
    "RAM (buffers)",
    "Threads",
    "Connections",
];

// ---- state -------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum St {
    Empty,
    Planning,
    Planned,
    PlanFailed,
    Running,
    Stopping,
    Paused,
    Done,
    Failed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Files,
    Pick,
    Layout,
    Queue,
    After,
}

#[derive(Clone, Debug, PartialEq)]
enum QStatus {
    Waiting,
    Running,
    Done(String),
    Failed(String),
}

/// A job waiting in the queue: the source plus the options, routes, limits
/// and picks it was added with.
struct QJob {
    source: String,
    preset: rivet_core::preset::Preset,
    skip: std::collections::HashSet<String>,
    status: QStatus,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum When {
    Planned,
    Running,
    Done,
}

#[derive(Default)]
pub struct Args {
    pub source: Option<String>,
    pub dest: Option<PathBuf>,
    pub start: bool,
    pub exit_when_done: bool,
    pub theme: Option<bool>,
    pub details: bool,
    pub limits: bool,
    pub snapshot: Option<PathBuf>,
    pub snapshot_when: Option<When>,
    pub probe: Option<PathBuf>,
    /// Details tab to open: 0 files, 1 pick, 2 routes.
    pub tab: usize,
    pub preset: Option<PathBuf>,
    /// `--verify` / `--repair` (scripted checks).
    pub check: rivet_core::extract::Check,
    /// After install options from the command line.
    pub post: rivet_core::install::PostInstall,
    /// After everything succeeded.
    pub then: rivet_platform::power::AfterJob,
    /// Sources to queue (with the options given on the command line).
    pub queue: Vec<String>,
    /// Automatic rules from the command line.
    pub auto: rivet_core::auto::AutoRules,
    /// `--defender-exclusion`.
    pub defender: bool,
}

#[derive(Clone, Copy)]
struct Fonts {
    normal: HFONT,
    bold: HFONT,
    big: HFONT,
    small: HFONT,
}

#[derive(Clone, Copy, Default)]
struct Areas {
    src_label: RECT,
    dest_label: RECT,
    info: RECT,
    bar: RECT,
    status: RECT,
    limits_hdr: RECT,
    limit_label: [RECT; LIMIT_ROWS],
    limit_unit: [RECT; LIMIT_ROWS],
    meter: [RECT; LIMIT_ROWS],
    auto_label: [RECT; 4],
    cpu_label: RECT,
    cpu_unit: RECT,
    apps_label: RECT,
    sched_label: RECT,
    counts: RECT,
    panel_top: i32,
}

struct Hw {
    main: HWND,
    source: HWND,
    src_browse: HWND,
    dest: HWND,
    dest_browse: HWND,
    profile: HWND,
    extract: HWND,
    keep: HWND,
    link: HWND,
    overwrite: HWND,
    dht: HWND,
    seed: HWND,
    start: HWND,
    cancel: HWND,
    details: HWND,
    limits: HWND,
    preset: HWND,
    queue: HWND,
    when: HWND,
    // Panels: created the first time they open (keeps start-up fast).
    tabs: Cell<[HWND; 5]>,
    post_edits: Cell<[HWND; POST_EDITS]>,
    post_toggles: Cell<[HWND; POST_TOGGLES]>,
    queue_view: Cell<HWND>,
    queue_clear: Cell<HWND>,
    filter: Cell<HWND>,
    list: Cell<HWND>,
    tree: Cell<HWND>,
    routes: Cell<HWND>,
    layout: Cell<HWND>,
    export: Cell<HWND>,
    open: Cell<HWND>,
    sliders: Cell<[HWND; LIMIT_ROWS]>,
    nums: Cell<[HWND; LIMIT_ROWS]>,
    auto_combos: Cell<[HWND; 4]>,
    /// CPU target, game programs, schedule.
    auto_edits: Cell<[HWND; 3]>,
}

struct ListState {
    items: Arc<Items>,
    rows: Rows,
    router: Router,
    /// One raw file: its full path (all rows show it).
    single: Option<PathBuf>,
}

impl ListState {
    fn dest(&self, name: &str) -> String {
        if let Some(p) = &self.single {
            return p.display().to_string();
        }
        match self.router.place(name).full() {
            Some(p) => p.display().to_string(),
            None => "(not installed)".into(),
        }
    }
}

struct Bar {
    px: Vec<u32>,
    cum: Vec<u64>,
    version: u64,
    items_ptr: usize,
}

pub struct App {
    hw: Hw,
    args: Args,
    dpi: Cell<u32>,
    pal: Cell<Palette>,
    fonts: Cell<Fonts>,
    areas: Cell<Areas>,
    st: Cell<St>,
    tab: Cell<Tab>,
    details_open: Cell<bool>,
    limits_open: Cell<bool>,
    toggles: Cell<[bool; 5]>, // extract, keep, link, dht, seed
    generation: Cell<u64>,
    plan: RefCell<Option<PlanInfo>>,
    message: RefCell<(String, Tone)>,
    note: RefCell<Option<String>>,
    worker: Worker,
    plan_control: RefCell<Arc<Control>>,
    run_control: RefCell<Option<Arc<Control>>>,
    progress: RefCell<Option<Arc<Progress>>>,
    limits: Arc<Limits>,
    profile: Cell<Option<Profile>>,
    monitor: RefCell<Option<Monitor>>,
    usage: RefCell<Usage>,
    list: RefCell<ListState>,
    tree: RefCell<Option<Tree>>,
    tree_items: RefCell<Vec<isize>>,
    tree_for: Cell<u64>,
    bar: RefCell<Bar>,
    dest_user_set: Cell<bool>,
    suppress: Cell<bool>,
    started: Cell<Option<Instant>>,
    outcome: RefCell<Option<job::Outcome>>,
    exit_code: Cell<i32>,
    close_pending: Cell<bool>,
    probe_t0: Cell<Option<f64>>,
    /// Start-up milestones (ms since process creation) for the probe.
    marks: RefCell<Vec<(&'static str, f64)>>,
    snapped: Cell<bool>,
    routes_error: RefCell<Option<String>>,
    /// Routes typed or loaded before the Details panel exists.
    routes_text: RefCell<String>,
    /// Include/exclude patterns from a loaded preset.
    preset_select: RefCell<rivet_core::route::Selection>,
    queue: RefCell<Vec<QJob>>,
    /// The queued job running now.
    queue_pos: Cell<Option<usize>>,
    /// Start as soon as the plan is in (queued jobs).
    autostart: Cell<bool>,
    /// The running job verifies or repairs instead of installing.
    check_mode: Cell<rivet_core::extract::Check>,
    /// After install: toggles and texts (kept while the panel doesn't exist).
    post_on: Cell<[bool; POST_TOGGLES]>,
    post_text: RefCell<[String; POST_EDITS]>,
    /// Picks to restore once a queued job's file list is in.
    pending_skip: RefCell<Option<std::collections::HashSet<String>>>,
    peak_rate: Cell<[f64; 3]>,
    /// Automatic rules, and the watcher applying them while a job runs.
    auto: RefCell<rivet_core::auto::AutoRules>,
    governor: RefCell<Option<rivet_core::auto::Governor>>,
    /// Opt-in: exclude the destination from Defender scanning during the
    /// install (asks for administrator rights; removed afterwards).
    defender: Cell<bool>,
}

thread_local! {
    static APP: Cell<Option<&'static App>> = const { Cell::new(None) };
}

fn app() -> Option<&'static App> {
    APP.with(|a| a.get())
}

fn lo(v: usize) -> u16 {
    (v & 0xffff) as u16
}
fn hi(v: usize) -> u16 {
    ((v >> 16) & 0xffff) as u16
}

fn show(h: HWND, on: bool) {
    if h.is_null() {
        return;
    }
    // SAFETY: plain window call.
    // The control's own flag: IsWindowVisible is false for every child
    // while the main window itself is still hidden (during start-up).
    let visible = unsafe { GetWindowLongPtrW(h, GWL_STYLE) } as u32 & WS_VISIBLE != 0;
    if visible == on {
        return;
    }
    let queued = MOVES.with(|m| match m.borrow_mut().as_mut() {
        Some(v) => {
            v.push((h, rect(0, 0, 0, 0), Some(on)));
            true
        }
        None => false,
    });
    if !queued {
        // SAFETY: plain window call.
        unsafe { ShowWindow(h, if on { SW_SHOW } else { SW_HIDE }) };
    }
}

fn enable(h: HWND, on: bool) {
    // SAFETY: plain window call.
    unsafe { EnableWindow(h, on as i32) };
}

/// A control move, or (with `Some`) a show/hide, queued by a layout pass.
type Move = (HWND, RECT, Option<bool>);

thread_local! {
    /// Control moves collected during a layout pass, applied in one batch.
    static MOVES: std::cell::RefCell<Option<Vec<Move>>> = const { std::cell::RefCell::new(None) };
}

fn place(h: HWND, r: RECT) {
    if h.is_null() {
        return;
    }
    let queued = MOVES.with(|m| match m.borrow_mut().as_mut() {
        Some(v) => {
            v.push((h, r, None));
            true
        }
        None => false,
    });
    if !queued {
        // SAFETY: plain window call.
        unsafe { MoveWindow(h, r.left, r.top, r.right - r.left, r.bottom - r.top, 1) };
    }
}

/// Run `f` (a layout pass) and apply all its moves and show/hide changes
/// with one DeferWindowPos batch: one repaint instead of one per control.
fn batched(f: impl FnOnce()) {
    MOVES.with(|m| *m.borrow_mut() = Some(Vec::new()));
    f();
    let moves = MOVES.with(|m| m.borrow_mut().take()).unwrap_or_default();
    // SAFETY: standard DeferWindowPos sequence over live child windows.
    unsafe {
        let mut hdwp = BeginDeferWindowPos(moves.len() as i32);
        for (h, r, vis) in moves {
            if hdwp.is_null() {
                break;
            }
            let mut flags = SWP_NOZORDER | SWP_NOACTIVATE;
            match vis {
                Some(true) => flags |= SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOSIZE,
                Some(false) => flags |= SWP_HIDEWINDOW | SWP_NOMOVE | SWP_NOSIZE,
                None => {}
            }
            hdwp = DeferWindowPos(
                hdwp,
                h,
                std::ptr::null_mut(),
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                flags,
            );
        }
        if !hdwp.is_null() {
            EndDeferWindowPos(hdwp);
        }
    }
}

fn invalidate(h: HWND, r: Option<&RECT>) {
    // SAFETY: plain window call.
    unsafe {
        InvalidateRect(h, r.map_or(std::ptr::null(), |r| r as *const RECT), 0);
    }
}

/// Client-area height for the open panels, in pixels at `dpi`.
fn client_height(limits: bool, details: bool, dpi: u32) -> i32 {
    let mut h = 330;
    if limits {
        h += 34 + LIMIT_ROWS as i32 * 30 + 6 + AUTO_ROWS * 30;
    }
    if details {
        h += 330;
    }
    scale(h, dpi)
}

/// Height of the work area (screen minus taskbar) of the primary monitor,
/// so the window never opens taller than the screen.
fn work_area_height() -> i32 {
    let mut r = rect(0, 0, 0, 0);
    // SAFETY: SPI_GETWORKAREA fills a RECT.
    unsafe {
        SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut r as *mut RECT).cast(), 0);
    }
    if r.bottom > r.top {
        r.bottom - r.top
    } else {
        i32::MAX
    }
}

fn downloads_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(|p| PathBuf::from(p).join("Downloads"))
        .unwrap_or_else(|| PathBuf::from("."))
}

const ARCHIVE_EXT: [&str; 15] = [
    ".zip",
    ".iso",
    ".tar",
    ".tgz",
    ".tar.gz",
    ".txz",
    ".tar.xz",
    ".tzst",
    ".tar.zst",
    ".7z",
    ".tar.zstd",
    ".gz",
    ".xz",
    ".zst",
    ".zstd",
];

fn looks_like_archive(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    ARCHIVE_EXT.iter().any(|e| n.ends_with(e))
}

fn stem(name: &str) -> String {
    let l = name.to_ascii_lowercase();
    for e in [".tar.gz", ".tar.xz", ".tar.zst", ".tar.zstd"] {
        if l.ends_with(e) {
            return name[..name.len() - e.len()].to_string();
        }
    }
    match name.rfind('.') {
        Some(i) if i > 0 => name[..i].to_string(),
        _ => name.to_string(),
    }
}

fn name_hint(source: &str) -> String {
    source
        .trim()
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .to_string()
}

pub fn exit_code(kind: rivet_core::ErrorKind) -> i32 {
    use rivet_core::ErrorKind::*;
    match kind {
        Usage => 2,
        Network | Http | Tls | Changed => 3,
        Disk | DiskFull => 4,
        Integrity => 5,
        Exists => 6,
        Interrupted | Cancelled => 130,
        Other => 1,
    }
}

// ---- creation ----------------------------------------------------------------

pub fn run(args: Args) -> i32 {
    let t_main = process_age_ms();
    // SAFETY: standard Win32 window class registration and creation.
    unsafe {
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES
                | ICC_TREEVIEW_CLASSES
                | ICC_BAR_CLASSES
                | ICC_STANDARD_CLASSES,
        };
        InitCommonControlsEx(&icc);
        let dark = args.theme.unwrap_or_else(theme::system_dark);
        ui::allow_dark_app(dark);
        let hinst = windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null());
        let class = wide("RivetMain");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            hIcon: LoadIconW(hinst, 1 as _),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassExW(&wc);
        let title = wide(&format!("Rivet {}", env!("CARGO_PKG_VERSION")));
        // Created at its final size: no resize and second layout pass later.
        let (style, ex) = (
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            WS_EX_CONTROLPARENT | WS_EX_ACCEPTFILES,
        );
        let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForSystem().max(96);
        let mut r = rect(
            0,
            0,
            scale(760, dpi),
            client_height(args.limits, args.details, dpi),
        );
        windows_sys::Win32::UI::HiDpi::AdjustWindowRectExForDpi(&mut r, style, 0, ex, dpi);
        let main = CreateWindowExW(
            ex,
            class.as_ptr(),
            title.as_ptr(),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            r.right - r.left,
            (r.bottom - r.top).min(work_area_height()),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        if main.is_null() {
            return 1;
        }
        let t_window = process_age_ms();
        let a: &'static App = Box::leak(Box::new(App::create(main, args, dark)));
        APP.with(|c| c.set(Some(a)));
        let t_controls = process_age_ms();
        a.init();
        let mut m = vec![
            ("main_ms", t_main),
            ("window_ms", t_window),
            ("controls_ms", t_controls),
        ];
        m.append(&mut a.marks.borrow_mut());
        m.push(("init_ms", process_age_ms()));
        *a.marks.borrow_mut() = m;
        // Scripted runs (tests, installers) never steal the keyboard focus.
        ShowWindow(
            main,
            if a.args.exit_when_done {
                SW_SHOWNOACTIVATE
            } else {
                SW_SHOW
            },
        );
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            if msg.message == WM_KEYDOWN && msg.wParam == VK_RETURN as usize && a.on_enter(msg.hwnd)
            {
                continue;
            }
            if IsDialogMessageW(main, &msg) != 0 {
                continue;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        a.exit_code.get()
    }
}

impl App {
    fn create(main: HWND, args: Args, dark: bool) -> App {
        let tab = WS_CHILD | WS_VISIBLE | WS_TABSTOP;
        let edit = |id, text: &str| {
            child(
                "Edit",
                text,
                tab | ES_AUTOHSCROLL as u32,
                WS_EX_CLIENTEDGE,
                main,
                id,
            )
        };
        let btn = |id, text: &str| child("Button", text, tab | BS_OWNERDRAW as u32, 0, main, id);
        let combo = |id| {
            child(
                "ComboBox",
                "",
                tab | CBS_DROPDOWNLIST as u32 | WS_VSCROLL,
                0,
                main,
                id,
            )
        };
        let hw = Hw {
            main,
            source: edit(ID_SOURCE, ""),
            src_browse: btn(ID_SRC_BROWSE, "&Browse..."),
            dest: edit(ID_DEST, ""),
            dest_browse: btn(ID_DEST_BROWSE, "Bro&wse..."),
            profile: combo(ID_PROFILE),
            extract: btn(ID_EXTRACT, "E&xtract"),
            keep: btn(ID_KEEP, "&Keep archive"),
            link: btn(ID_LINK, "&Link folders"),
            overwrite: combo(ID_OVERWRITE),
            dht: btn(ID_DHT, "&DHT"),
            seed: btn(ID_SEED, "S&eed after"),
            start: btn(ID_START, "&Start"),
            cancel: btn(ID_CANCEL, "&Cancel"),
            details: btn(ID_DETAILS, "Detai&ls"),
            limits: btn(ID_LIMITS, "Li&mits"),
            preset: btn(ID_PRESET, "&More"),
            queue: btn(ID_QUEUE, "Add to &queue"),
            when: combo(ID_WHEN),
            tabs: Cell::new([std::ptr::null_mut(); 5]),
            post_edits: Cell::new([std::ptr::null_mut(); POST_EDITS]),
            post_toggles: Cell::new([std::ptr::null_mut(); POST_TOGGLES]),
            queue_view: Cell::new(std::ptr::null_mut()),
            queue_clear: Cell::new(std::ptr::null_mut()),
            filter: Cell::new(std::ptr::null_mut()),
            list: Cell::new(std::ptr::null_mut()),
            tree: Cell::new(std::ptr::null_mut()),
            routes: Cell::new(std::ptr::null_mut()),
            layout: Cell::new(std::ptr::null_mut()),
            export: Cell::new(std::ptr::null_mut()),
            open: Cell::new(std::ptr::null_mut()),
            sliders: Cell::new([std::ptr::null_mut(); LIMIT_ROWS]),
            nums: Cell::new([std::ptr::null_mut(); LIMIT_ROWS]),
            auto_combos: Cell::new([std::ptr::null_mut(); 4]),
            auto_edits: Cell::new([std::ptr::null_mut(); 3]),
        };
        let settings = Profile::Balanced.settings();
        let limits = Arc::new(Limits::new(&settings));
        App {
            hw,
            dpi: Cell::new(96),
            pal: Cell::new(theme::palette(dark)),
            fonts: Cell::new(Fonts {
                normal: std::ptr::null_mut(),
                bold: std::ptr::null_mut(),
                big: std::ptr::null_mut(),
                small: std::ptr::null_mut(),
            }),
            areas: Cell::new(Areas::default()),
            st: Cell::new(St::Empty),
            tab: Cell::new(match args.tab {
                1 => Tab::Pick,
                2 => Tab::Layout,
                3 => Tab::Queue,
                4 => Tab::After,
                _ => Tab::Files,
            }),
            details_open: Cell::new(args.details),
            limits_open: Cell::new(args.limits),
            toggles: Cell::new([true, false, false, true, false]),
            generation: Cell::new(0),
            plan: RefCell::new(None),
            message: RefCell::new((String::new(), Tone::Normal)),
            note: RefCell::new(None),
            worker: Worker::start({
                let h = main as usize;
                // SAFETY: posting to a window from another thread is allowed.
                move || unsafe {
                    PostMessageW(h as HWND, WM_JOB, 0, 0);
                }
            }),
            plan_control: RefCell::new(Arc::new(Control::new())),
            run_control: RefCell::new(None),
            progress: RefCell::new(None),
            limits,
            profile: Cell::new(Some(Profile::Balanced)),
            monitor: RefCell::new(None),
            usage: RefCell::new(Usage::default()),
            list: RefCell::new(ListState {
                items: Arc::new(Items::new()),
                rows: Rows::default(),
                router: Router::new(&downloads_dir()),
                single: None,
            }),
            tree: RefCell::new(None),
            tree_items: RefCell::new(Vec::new()),
            tree_for: Cell::new(u64::MAX),
            bar: RefCell::new(Bar {
                px: Vec::new(),
                cum: Vec::new(),
                version: u64::MAX,
                items_ptr: 0,
            }),
            dest_user_set: Cell::new(args.dest.is_some()),
            suppress: Cell::new(false),
            started: Cell::new(None),
            outcome: RefCell::new(None),
            exit_code: Cell::new(0),
            close_pending: Cell::new(false),
            probe_t0: Cell::new(None),
            marks: RefCell::new(Vec::new()),
            snapped: Cell::new(false),
            routes_error: RefCell::new(None),
            routes_text: RefCell::new(String::new()),
            preset_select: RefCell::new(Default::default()),
            queue: RefCell::new(Vec::new()),
            queue_pos: Cell::new(None),
            autostart: Cell::new(false),
            check_mode: Cell::new(args.check),
            post_on: Cell::new([
                args.post.start_menu,
                args.post.desktop,
                args.post.uninstall_entry,
                args.post.portable,
            ]),
            post_text: RefCell::new([
                args.post.name.clone().unwrap_or_default(),
                args.post.shortcut_target.clone().unwrap_or_default(),
                args.post.path_dirs.first().cloned().unwrap_or_default(),
                args.post.run.clone().unwrap_or_default(),
            ]),
            pending_skip: RefCell::new(None),
            peak_rate: Cell::new([0.0; 3]),
            auto: RefCell::new(args.auto.clone()),
            governor: RefCell::new(None),
            defender: Cell::new(args.defender),
            args,
        }
    }

    fn init(&'static self) {
        let h = &self.hw;
        // SAFETY: plain calls on windows created above.
        unsafe {
            self.dpi.set(GetDpiForWindow(h.main).max(96));
            // WS_EX_ACCEPTFILES (set at creation) is what DragAcceptFiles
            // does; not calling it keeps shell32 unloaded until a drop.
        }
        for p in ["Max speed", "Balanced", "Quiet", "Background", "Custom"] {
            let w = wide(p);
            send(h.profile, CB_ADDSTRING, 0, w.as_ptr() as isize);
        }
        send(h.profile, CB_SETCURSEL, 1, 0);
        self.mark("profile_ms");
        for p in [
            "If it exists: stop",
            "If it exists: skip",
            "If it exists: replace",
            "If it exists: replace if newer",
        ] {
            let w = wide(p);
            send(h.overwrite, CB_ADDSTRING, 0, w.as_ptr() as isize);
        }
        send(h.overwrite, CB_SETCURSEL, 0, 0);
        for p in [
            "When done: stay on",
            "When done: sleep",
            "When done: shut down",
        ] {
            let w = wide(p);
            send(h.when, CB_ADDSTRING, 0, w.as_ptr() as isize);
        }
        send(
            h.when,
            CB_SETCURSEL,
            match self.args.then {
                rivet_platform::power::AfterJob::Sleep => 1,
                rivet_platform::power::AfterJob::Shutdown => 2,
                rivet_platform::power::AfterJob::Nothing => 0,
            },
            0,
        );
        self.mark("overwrite_ms");
        let cue = wide("https://..., magnet:?..., or a file path");
        send(h.source, EM_SETCUEBANNER, 1, cue.as_ptr() as isize);
        self.mark("combos_ms");
        self.fonts_for_dpi();
        self.mark("fonts_ms");
        self.apply_theme();
        self.mark("theme_ms");
        if self.details_open.get() {
            self.create_details();
        }
        if self.limits_open.get() {
            self.create_limits();
        }

        self.suppress.set(true);
        let dest = self.args.dest.clone().unwrap_or_else(downloads_dir);
        ui::set_text(h.dest, &dest.display().to_string());
        let src = self.args.source.clone();
        if let Some(s) = &src {
            ui::set_text(h.source, s);
        }
        self.suppress.set(false);
        if let Some(p) = self.args.preset.clone() {
            match rivet_core::preset::load(&p) {
                Ok(pr) => self.apply_preset(&pr),
                Err(e) => *self.message.borrow_mut() = (e.to_string(), Tone::Warn),
            }
        }
        if !self.args.queue.is_empty() {
            let preset = self.current_preset();
            for src in &self.args.queue {
                self.queue.borrow_mut().push(QJob {
                    source: src.clone(),
                    preset: preset.clone(),
                    skip: Default::default(),
                    status: QStatus::Waiting,
                });
            }
            self.refresh_queue_view();
            if self.args.start && src.is_none() {
                self.next_job();
            }
        }
        if src.is_some() {
            self.request_plan();
        } else if let Some(c) = clipboard_link(h.main) {
            self.suppress.set(true);
            ui::set_text(h.source, &c);
            self.suppress.set(false);
            *self.note.borrow_mut() =
                Some("Link from the clipboard. Press Enter to look it up (nothing is contacted until then).".into());
        }
        self.mark("clipboard_ms");
        let left = rivet_core::helper::pending_exclusions();
        if let Some(d) = left.first() {
            *self.message.borrow_mut() = (
                format!(
                    "A Defender exclusion from an interrupted install may still be on for {}. More can remove it.",
                    d.display()
                ),
                Tone::Warn,
            );
        }
        self.update_controls();
        self.mark("controls_state_ms");
        self.resize_window();
        self.mark("resize_ms");
        // SAFETY: plain timer and focus calls.
        unsafe {
            SetTimer(h.main, TIMER_TICK, 100, None);
            if !self.args.exit_when_done {
                SetFocus(h.source);
            }
        }
        if self.args.probe.is_some() {
            // Idle memory is read after start-up has settled.
            unsafe { SetTimer(h.main, TIMER_PROBE, 1500, None) };
        }
        if self.args.snapshot.is_some() && self.args.snapshot_when.is_none() {
            unsafe { SetTimer(h.main, TIMER_SNAPSHOT, 400, None) };
        }
    }

    /// The Details panel's controls, created the first time it opens.
    fn create_details(&self) {
        let h = &self.hw;
        if !h.list.get().is_null() {
            return;
        }
        let main = h.main;
        let tab = WS_CHILD | WS_TABSTOP;
        let btn = |id, text: &str| child("Button", text, tab | BS_OWNERDRAW as u32, 0, main, id);
        h.tabs.set([
            btn(ID_TAB0, "Files"),
            btn(ID_TAB0 + 1, "Pick files"),
            btn(ID_TAB0 + 2, "Routes && layout"),
            btn(ID_TAB0 + 3, "Queue"),
            btn(ID_TAB0 + 4, "After install"),
        ]);
        h.post_edits.set(std::array::from_fn(|i| {
            child(
                "Edit",
                "",
                tab | ES_AUTOHSCROLL as u32,
                WS_EX_CLIENTEDGE,
                main,
                ID_POST_EDIT0 + i as u16,
            )
        }));
        h.post_toggles.set(std::array::from_fn(|i| {
            btn(ID_POST_TOGGLE0 + i as u16, POST_TOGGLE_NAMES[i])
        }));
        {
            let texts = self.post_text.borrow().clone();
            self.suppress.set(true);
            for (i, e) in h.post_edits.get().iter().enumerate() {
                let cue = wide(POST_CUES[i]);
                send(*e, EM_SETCUEBANNER, 1, cue.as_ptr() as isize);
                ui::set_text(*e, &texts[i]);
            }
            self.suppress.set(false);
        }
        h.queue_view.set(child(
            "Edit",
            "",
            tab | ES_MULTILINE as u32 | ES_READONLY as u32 | WS_VSCROLL | ES_AUTOVSCROLL as u32,
            WS_EX_CLIENTEDGE,
            main,
            ID_QUEUE_VIEW,
        ));
        h.queue_clear.set(btn(ID_QUEUE_CLEAR, "C&lear queue"));
        h.filter.set(child(
            "Edit",
            "",
            tab | ES_AUTOHSCROLL as u32,
            WS_EX_CLIENTEDGE,
            main,
            ID_FILTER,
        ));
        h.list.set(child(
            "SysListView32",
            "",
            tab | LVS_REPORT | LVS_OWNERDATA | LVS_SHOWSELALWAYS,
            0,
            main,
            ID_LIST,
        ));
        h.tree.set(child(
            "SysTreeView32",
            "",
            tab | TVS_HASBUTTONS | TVS_LINESATROOT | TVS_SHOWSELALWAYS,
            0,
            main,
            ID_TREE,
        ));
        h.routes.set(child(
            "Edit",
            "",
            tab | ES_MULTILINE as u32 | ES_WANTRETURN as u32 | ES_AUTOVSCROLL as u32 | WS_VSCROLL,
            WS_EX_CLIENTEDGE,
            main,
            ID_ROUTES,
        ));
        h.layout.set(child(
            "Edit",
            "",
            tab | ES_MULTILINE as u32 | ES_READONLY as u32 | WS_VSCROLL | ES_AUTOVSCROLL as u32,
            WS_EX_CLIENTEDGE,
            main,
            ID_LAYOUT,
        ));
        h.export.set(btn(ID_EXPORT, "Export &CSV..."));
        h.open.set(btn(ID_OPEN, "&Open folder"));
        // SAFETY: plain style calls on the new tree view.
        unsafe {
            // Checkboxes must be added after creation (documented quirk).
            let style = GetWindowLongPtrW(h.tree.get(), GWL_STYLE);
            SetWindowLongPtrW(h.tree.get(), GWL_STYLE, style | TVS_CHECKBOXES as isize);
        }
        send(
            h.tree.get(),
            TVM_SETEXTENDEDSTYLE,
            TVS_EX_PARTIALCHECKBOXES as usize,
            TVS_EX_PARTIALCHECKBOXES as isize,
        );
        send(
            h.list.get(),
            LVM_SETEXTENDEDLISTVIEWSTYLE,
            0,
            (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER) as isize,
        );
        for (i, name) in ["Name", "Size", "Destination", "Stage", "Speed"]
            .iter()
            .enumerate()
        {
            let mut t = wide(name);
            let col = LVCOLUMNW {
                mask: LVCF_TEXT | LVCF_WIDTH | LVCF_FMT,
                fmt: if i == 1 || i == 4 {
                    LVCFMT_RIGHT
                } else {
                    LVCFMT_LEFT
                },
                cx: scale(100, self.dpi.get()),
                pszText: t.as_mut_ptr(),
                ..Default::default()
            };
            send(
                h.list.get(),
                LVM_INSERTCOLUMNW,
                i,
                &col as *const _ as isize,
            );
        }
        send(h.routes.get(), EM_SETLIMITTEXT, 64 * 1024, 0);
        self.suppress.set(true);
        ui::set_text(h.routes.get(), &self.routes_text.borrow().clone());
        self.suppress.set(false);
        let cue = wide("Filter files");
        send(h.filter.get(), EM_SETCUEBANNER, 1, cue.as_ptr() as isize);
        self.fonts_for_dpi();
        self.apply_theme();
        self.refresh_list(true);
        self.rebuild_tree();
        if self.plan.borrow().is_some() {
            self.update_preview();
        }
        self.update_controls();
    }

    /// The Limits panel's controls, created the first time it opens.
    fn create_limits(&self) {
        let h = &self.hw;
        if !h.sliders.get()[0].is_null() {
            return;
        }
        let main = h.main;
        let tab = WS_CHILD | WS_TABSTOP;
        h.sliders.set(std::array::from_fn(|i| {
            child(
                "msctls_trackbar32",
                "",
                tab | TBS_NOTICKS | TBS_HORZ,
                0,
                main,
                ID_SLIDER0 + i as u16,
            )
        }));
        h.nums.set(std::array::from_fn(|i| {
            child(
                "Edit",
                "",
                tab | ES_AUTOHSCROLL as u32,
                WS_EX_CLIENTEDGE,
                main,
                ID_NUM0 + i as u16,
            )
        }));
        for (i, s) in self.scales().iter().enumerate() {
            send(h.sliders.get()[i], TBM_SETRANGEMAX, 0, s.max_pos() as isize);
        }
        h.auto_combos.set(std::array::from_fn(|i| {
            let c = child(
                "ComboBox",
                "",
                tab | CBS_DROPDOWNLIST as u32 | WS_VSCROLL,
                0,
                main,
                ID_AUTO0 + i as u16,
            );
            for t in AUTO_CHOICES {
                let w = wide(t);
                send(c, CB_ADDSTRING, 0, w.as_ptr() as isize);
            }
            c
        }));
        let cues = [
            "off",
            "Also count as games: a.exe, b.exe",
            "Schedule, e.g.  mon-fri 09:00-17:00 download=5M; 22:00-07:00 max",
        ];
        h.auto_edits.set(std::array::from_fn(|i| {
            let e = child(
                "Edit",
                "",
                tab | ES_AUTOHSCROLL as u32,
                WS_EX_CLIENTEDGE,
                main,
                [ID_AUTO_CPU, ID_AUTO_APPS, ID_AUTO_SCHED][i],
            );
            let cue = wide(cues[i]);
            send(e, EM_SETCUEBANNER, 1, cue.as_ptr() as isize);
            e
        }));
        self.fonts_for_dpi();
        self.apply_theme();
        self.sync_limits_ui();
        self.sync_auto_ui();
    }

    /// Show the automatic rules in the Limits panel's controls.
    fn sync_auto_ui(&self) {
        let h = &self.hw;
        if h.auto_combos.get()[0].is_null() {
            return;
        }
        use rivet_core::auto::{Reaction, Trigger};
        let r = self.auto.borrow().clone();
        self.suppress.set(true);
        for (i, t) in Trigger::ALL.into_iter().enumerate() {
            let sel = match r.reaction(t) {
                Reaction::Off => 0,
                Reaction::Pause => 1,
                Reaction::Slow(Profile::Background) => 3,
                Reaction::Slow(_) => 2,
            };
            send(h.auto_combos.get()[i], CB_SETCURSEL, sel, 0);
        }
        let e = h.auto_edits.get();
        ui::set_text(
            e[0],
            &if r.cpu_target > 0 {
                r.cpu_target.to_string()
            } else {
                String::new()
            },
        );
        ui::set_text(e[1], &r.game_apps.join(", "));
        ui::set_text(
            e[2],
            &r.schedule
                .iter()
                .map(|s| s.to_text())
                .collect::<Vec<_>>()
                .join("; "),
        );
        self.suppress.set(false);
    }

    /// Read the automatic rules from the Limits panel. A typo is reported
    /// and the rules stay as they were.
    fn commit_auto(&self) {
        let h = &self.hw;
        if h.auto_combos.get()[0].is_null() || self.suppress.get() {
            return;
        }
        use rivet_core::auto::{Reaction, ScheduleEntry, Trigger};
        let mut r = self.auto.borrow().clone();
        for (i, t) in Trigger::ALL.into_iter().enumerate() {
            r.set(
                t,
                match send(h.auto_combos.get()[i], CB_GETCURSEL, 0, 0) {
                    1 => Reaction::Pause,
                    2 => Reaction::Slow(Profile::Quiet),
                    3 => Reaction::Slow(Profile::Background),
                    _ => Reaction::Off,
                },
            );
        }
        let e = h.auto_edits.get();
        let cpu = ui::get_text(e[0]);
        let cpu = cpu.trim().trim_end_matches('%').trim();
        let mut problem = None;
        match cpu {
            "" | "off" | "0" => r.cpu_target = 0,
            v => match v.parse::<u32>() {
                Ok(n) if (1..=100).contains(&n) => r.cpu_target = n,
                _ => problem = Some("The CPU target is a percentage, 1-100.".to_string()),
            },
        }
        r.game_apps = ui::get_text(e[1])
            .split([',', ';'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        match ui::get_text(e[2])
            .split([';', '\n'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ScheduleEntry::parse)
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(s) => r.schedule = s,
            Err(m) => problem = Some(format!("{}{}", m[..1].to_uppercase(), &m[1..])),
        }
        if let Some(m) = problem {
            *self.message.borrow_mut() = (m, Tone::Warn);
            invalidate(h.main, None);
            return;
        }
        *self.auto.borrow_mut() = r;
        self.sync_governor();
        invalidate(h.main, None);
    }

    /// Run the automatic rules' watcher while a job runs (and only if a
    /// rule is on); stopping it hands the user's own limits back.
    fn sync_governor(&self) {
        let running = matches!(self.st.get(), St::Running | St::Stopping);
        let rules = self.auto.borrow().clone();
        let mut g = self.governor.borrow_mut();
        if !running || rules.is_off() {
            *g = None;
            return;
        }
        match &*g {
            Some(gov) => gov.set_rules(rules),
            None => {
                let d = ui::get_text(self.hw.dest);
                let dest = if d.trim().is_empty() {
                    downloads_dir()
                } else {
                    PathBuf::from(d.trim())
                };
                *g = rivet_core::auto::Governor::start(self.limits.clone(), rules, &dest, None);
            }
        }
    }

    /// Start-up milestone for the probe (cheap; only kept when probing).
    fn mark(&self, name: &'static str) {
        if self.args.probe.is_some() {
            self.marks.borrow_mut().push((name, process_age_ms()));
        }
    }

    fn scales(&self) -> [Scale; LIMIT_ROWS] {
        [
            Scale::Rate,
            Scale::Rate,
            Scale::Rate,
            Scale::Cpu,
            Scale::Ram,
            Scale::Threads(rivet_platform::limits::logical_cpus() as u32),
            Scale::Conns,
        ]
    }

    fn values(s: &LimitSettings) -> [u64; LIMIT_ROWS] {
        [
            s.download_bps,
            s.upload_bps,
            s.disk_bps,
            s.cpu_percent as u64,
            s.ram_bytes,
            s.threads as u64,
            s.max_connections as u64,
        ]
    }

    fn sync_limits_ui(&self) {
        let s = self.limits.settings();
        let v = Self::values(&s);
        self.suppress.set(true);
        for (i, sc) in self.scales().iter().enumerate() {
            send(
                self.hw.sliders.get()[i],
                TBM_SETPOS,
                1,
                sc.pos(v[i]) as isize,
            );
            ui::set_text(self.hw.nums.get()[i], &sc.text(v[i]));
        }
        let sel = match self.profile.get() {
            Some(Profile::MaxSpeed) => 0,
            Some(Profile::Balanced) => 1,
            Some(Profile::Quiet) => 2,
            Some(Profile::Background) => 3,
            None => 4,
        };
        send(self.hw.profile, CB_SETCURSEL, sel, 0);
        self.suppress.set(false);
    }

    fn set_limit(&self, i: usize, v: u64) {
        let mut s = self.limits.settings();
        match i {
            0 => s.download_bps = v,
            1 => s.upload_bps = v,
            2 => s.disk_bps = v,
            3 => s.cpu_percent = v as u32,
            4 => s.ram_bytes = v,
            5 => s.threads = v as u32,
            _ => s.max_connections = v as u32,
        }
        let _ = self.limits.set(&s);
        self.profile.set(None);
        self.sync_limits_ui();
        invalidate(self.hw.main, None);
    }

    fn fonts_for_dpi(&self) {
        let d = self.dpi.get();
        let f = Fonts {
            normal: ui::font(9, 400, d),
            bold: ui::font(9, 600, d),
            big: ui::font(12, 600, d),
            small: ui::font(8, 400, d),
        };
        self.fonts.set(f);
        let h = &self.hw;
        let all = [
            h.source,
            h.src_browse,
            h.dest,
            h.dest_browse,
            h.profile,
            h.extract,
            h.keep,
            h.link,
            h.overwrite,
            h.dht,
            h.seed,
            h.cancel,
            h.details,
            h.limits,
            h.preset,
            h.queue,
            h.when,
            h.queue_view.get(),
            h.queue_clear.get(),
            h.post_edits.get()[0],
            h.post_edits.get()[1],
            h.post_edits.get()[2],
            h.post_edits.get()[3],
            h.post_toggles.get()[0],
            h.post_toggles.get()[1],
            h.post_toggles.get()[2],
            h.post_toggles.get()[3],
            h.filter.get(),
            h.list.get(),
            h.tree.get(),
            h.routes.get(),
            h.layout.get(),
            h.export.get(),
            h.open.get(),
        ];
        for c in all
            .iter()
            .chain(h.tabs.get().iter())
            .chain(h.nums.get().iter())
            .chain(h.auto_combos.get().iter())
            .chain(h.auto_edits.get().iter())
        {
            set_font(*c, f.normal);
        }
        set_font(h.start, f.big);
        // Monospace-ish alignment isn't needed; the layout view uses the UI font.
    }

    fn apply_theme(&self) {
        let p = self.pal.get();
        let h = &self.hw;
        ui::dark_title(h.main, p.dark);
        for e in [
            h.source,
            h.dest,
            h.filter.get(),
            h.routes.get(),
            h.layout.get(),
        ] {
            ui::theme(e, p.dark, "edit");
        }
        for e in h.nums.get().into_iter().chain(h.auto_edits.get()) {
            ui::theme(e, p.dark, "edit");
        }
        for c in h.auto_combos.get() {
            ui::theme(c, p.dark, "combo");
        }
        ui::theme(h.queue_view.get(), p.dark, "edit");
        for c in [h.profile, h.overwrite, h.when] {
            ui::theme(c, p.dark, "combo");
        }
        ui::theme(h.list.get(), p.dark, "list");
        ui::theme(h.tree.get(), p.dark, "tree");
        let header = send(h.list.get(), LVM_GETHEADER, 0, 0) as HWND;
        ui::theme(header, p.dark, "header");
        send(h.list.get(), LVM_SETBKCOLOR, 0, cref(p.surface) as isize);
        send(
            h.list.get(),
            LVM_SETTEXTBKCOLOR,
            0,
            cref(p.surface) as isize,
        );
        send(h.list.get(), LVM_SETTEXTCOLOR, 0, cref(p.text) as isize);
        send(h.tree.get(), TVM_SETBKCOLOR, 0, cref(p.surface) as isize);
        send(h.tree.get(), TVM_SETTEXTCOLOR, 0, cref(p.text) as isize);
        invalidate(h.main, None);
        // SAFETY: repaint all children with the new colours.
        unsafe {
            RedrawWindow(
                h.main,
                std::ptr::null(),
                std::ptr::null_mut(),
                RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_ERASE | RDW_FRAME,
            );
        }
    }

    // ---- layout --------------------------------------------------------------

    fn kind(&self) -> Option<Kind> {
        job::kind_of(&ui::get_text(self.hw.source))
    }

    /// Height of the window's client area for the open panels.
    fn wanted_height(&self) -> i32 {
        client_height(
            self.limits_open.get(),
            self.details_open.get(),
            self.dpi.get(),
        )
    }

    fn resize_window(&self) {
        // SAFETY: plain window geometry calls.
        unsafe {
            let mut wr: RECT = std::mem::zeroed();
            let mut cr: RECT = std::mem::zeroed();
            GetWindowRect(self.hw.main, &mut wr);
            GetClientRect(self.hw.main, &mut cr);
            let frame_h = (wr.bottom - wr.top) - (cr.bottom - cr.top);
            let w = (wr.right - wr.left).max(scale(760, self.dpi.get()));
            let h = (self.wanted_height() + frame_h).min(work_area_height());
            if w == wr.right - wr.left && h == wr.bottom - wr.top {
                self.layout();
            } else {
                // WM_SIZE runs the layout.
                SetWindowPos(
                    self.hw.main,
                    std::ptr::null_mut(),
                    0,
                    0,
                    w,
                    h,
                    SWP_NOMOVE | SWP_NOZORDER,
                );
            }
        }
    }

    fn layout(&self) {
        batched(|| self.layout_inner());
        invalidate(self.hw.main, None);
    }

    fn layout_inner(&self) {
        let d = self.dpi.get();
        let s = |v: i32| scale(v, d);
        let h = &self.hw;
        let mut cr: RECT = unsafe { std::mem::zeroed() };
        // SAFETY: plain call.
        unsafe { GetClientRect(h.main, &mut cr) };
        let (w, m) = (cr.right, s(16));
        let label_w = s(84);
        let x = m + label_w;
        let btn_w = s(90);
        let row_h = s(26);
        let mut a = Areas::default();
        let mut y = s(14);
        a.src_label = rect(m, y, label_w, row_h);
        place(h.source, rect(x, y, w - x - m - btn_w - s(8), row_h));
        place(h.src_browse, rect(w - m - btn_w, y, btn_w, row_h));
        y += row_h + s(4);
        a.info = rect(x, y, w - x - m, s(58));
        y += s(62);
        a.dest_label = rect(m, y, label_w, row_h);
        place(h.dest, rect(x, y, w - x - m - btn_w - s(8), row_h));
        place(h.dest_browse, rect(w - m - btn_w, y, btn_w, row_h));
        y += row_h + s(12);
        // Options row.
        let mut ox = m;
        let item = |hwnd: HWND, ww: i32, ox: &mut i32, on: bool| {
            show(hwnd, on);
            if on {
                place(hwnd, rect(*ox, y, ww, row_h));
                *ox += ww + s(10);
            }
        };
        place(h.profile, rect(ox, y, s(130), s(200)));
        ox += s(140);
        let torrent = self.kind() == Some(Kind::Torrent);
        item(h.extract, s(78), &mut ox, true);
        item(h.keep, s(112), &mut ox, true);
        item(h.link, s(104), &mut ox, true);
        item(h.dht, s(60), &mut ox, torrent);
        item(h.seed, s(100), &mut ox, torrent);
        place(
            h.overwrite,
            rect((w - m - s(170)).max(ox), y, s(170), s(200)),
        );
        y += row_h + s(14);
        a.bar = rect(m, y, w - 2 * m, s(26));
        y += s(32);
        a.status = rect(m, y, w - 2 * m, s(40));
        y += s(46);
        let bh = s(40);
        // Left: panel and preset buttons, "when done". Right: Start, with
        // Cancel (running) or Add to queue (looked up) in the same spot.
        let by = y + (bh - row_h) / 2;
        place(h.details, rect(m, by, s(90), row_h));
        place(h.limits, rect(m + s(96), by, s(90), row_h));
        place(h.preset, rect(m + s(192), by, s(90), row_h));
        place(h.when, rect(m + s(288), by, s(150), s(200)));
        let start_x = w - m - s(150);
        place(h.start, rect(start_x, y, s(150), bh));
        place(h.cancel, rect(start_x - s(120), by, s(112), row_h));
        place(h.queue, rect(start_x - s(120), by, s(112), row_h));
        y += bh + s(14);
        a.panel_top = y;

        let lim = self.limits_open.get();
        if lim {
            a.limits_hdr = rect(m, y, w - 2 * m, s(24));
            y += s(30);
            for i in 0..LIMIT_ROWS {
                let ry = y + i as i32 * s(30);
                a.limit_label[i] = rect(m, ry, s(110), row_h);
                place(h.sliders.get()[i], rect(m + s(114), ry, s(220), row_h));
                place(h.nums.get()[i], rect(m + s(340), ry, s(70), row_h));
                a.limit_unit[i] = rect(m + s(416), ry, s(58), row_h);
                a.meter[i] = rect(m + s(478), ry + s(3), w - m - (m + s(478)), row_h - s(6));
            }
            y += LIMIT_ROWS as i32 * s(30) + s(10);
            // Automatic rules: what to do when..., CPU target, games, schedule.
            let cw = (w - 2 * m) / 4;
            for (i, (label, combo)) in a
                .auto_label
                .iter_mut()
                .zip(h.auto_combos.get())
                .enumerate()
            {
                let cx = m + i as i32 * cw;
                *label = rect(cx, y, s(62), row_h);
                place(combo, rect(cx + s(64), y, cw - s(72), s(200)));
            }
            y += s(30);
            let e = h.auto_edits.get();
            a.cpu_label = rect(m, y, s(110), row_h);
            place(e[0], rect(m + s(114), y, s(60), row_h));
            a.cpu_unit = rect(m + s(180), y, s(120), row_h);
            a.apps_label = rect(m + s(300), y, s(52), row_h);
            place(e[1], rect(m + s(354), y, w - m - (m + s(354)), row_h));
            y += s(30);
            a.sched_label = rect(m, y, s(110), row_h);
            place(e[2], rect(m + s(114), y, w - m - (m + s(114)), row_h));
            y += s(30);
        }
        for i in 0..LIMIT_ROWS {
            show(h.sliders.get()[i], lim);
            show(h.nums.get()[i], lim);
        }
        for c in h.auto_combos.get().into_iter().chain(h.auto_edits.get()) {
            show(c, lim);
        }

        let det = self.details_open.get();
        let tab = self.tab.get();
        for (i, t) in h.tabs.get().iter().enumerate() {
            show(*t, det);
            if det {
                place(*t, rect(m + i as i32 * s(132), y, s(124), row_h));
            }
        }
        let files = det && tab == Tab::Files;
        let pick = det && tab == Tab::Pick;
        let lay = det && tab == Tab::Layout;
        for c in [h.filter.get(), h.list.get(), h.export.get(), h.open.get()] {
            show(c, files);
        }
        show(h.tree.get(), pick);
        show(h.routes.get(), lay);
        show(h.layout.get(), lay);
        let qt = det && tab == Tab::Queue;
        let at = det && tab == Tab::After;
        for c in h.post_edits.get().iter().chain(h.post_toggles.get().iter()) {
            show(*c, at);
        }
        show(h.queue_view.get(), qt);
        show(h.queue_clear.get(), qt);
        if det {
            y += row_h + s(8);
            let bottom = cr.bottom - m;
            if files {
                place(h.filter.get(), rect(m, y, s(200), row_h));
                place(h.open.get(), rect(w - m - s(110), y, s(110), row_h));
                place(
                    h.export.get(),
                    rect(w - m - s(110) - s(130), y, s(122), row_h),
                );
                a.counts = rect(m + s(210), y, w - m - s(250) - (m + s(210)), row_h);
                y += row_h + s(6);
                place(h.list.get(), rect(m, y, w - 2 * m, (bottom - y).max(s(60))));
                // Columns share the width: name, size, destination, stage, speed.
                let lw = (w - 2 * m - s(24)).max(s(300));
                for (i, pct) in [33, 10, 33, 13, 11].iter().enumerate() {
                    send(
                        h.list.get(),
                        LVM_SETCOLUMNWIDTH,
                        i,
                        (lw * pct / 100) as isize,
                    );
                }
            } else if pick {
                a.counts = rect(m, y, w - 2 * m, row_h);
                y += row_h + s(4);
                place(h.tree.get(), rect(m, y, w - 2 * m, (bottom - y).max(s(60))));
            } else if at {
                a.counts = rect(m, y, w - 2 * m, row_h);
                y += row_h + s(6);
                let e = h.post_edits.get();
                let full = |y| rect(m, y, w - 2 * m, row_h);
                place(e[0], full(y));
                y += row_h + s(6);
                place(e[1], full(y));
                y += row_h + s(10);
                for (i, t) in h.post_toggles.get().iter().enumerate() {
                    place(*t, rect(m + i as i32 * s(176), y, s(170), row_h));
                }
                y += row_h + s(10);
                place(e[2], full(y));
                y += row_h + s(6);
                place(e[3], full(y));
            } else if qt {
                a.counts = rect(m, y, w - 2 * m - s(130), row_h);
                place(h.queue_clear.get(), rect(w - m - s(122), y, s(122), row_h));
                y += row_h + s(6);
                place(
                    h.queue_view.get(),
                    rect(m, y, w - 2 * m, (bottom - y).max(s(60))),
                );
            } else {
                a.counts = rect(m, y, w - 2 * m, row_h);
                y += row_h + s(4);
                let rh = s(90);
                place(h.routes.get(), rect(m, y, w - 2 * m, rh));
                y += rh + s(8);
                place(
                    h.layout.get(),
                    rect(m, y, w - 2 * m, (bottom - y).max(s(60))),
                );
            }
        }
        self.areas.set(a);
    }

    // ---- painting --------------------------------------------------------------

    fn paint(&self, hdc: HDC) {
        let p = self.pal.get();
        let f = self.fonts.get();
        let a = self.areas.get();
        let d = self.dpi.get();
        let mut cr: RECT = unsafe { std::mem::zeroed() };
        // SAFETY: plain call.
        unsafe { GetClientRect(self.hw.main, &mut cr) };
        ui::fill(hdc, &cr, p.bg);
        ui::text(hdc, "Source", &a.src_label, p.dim, f.normal, 0);
        ui::text(hdc, "Install to", &a.dest_label, p.dim, f.normal, 0);

        // Info lines under the source: the host first, prominently.
        let lines = self.info_lines();
        let lh = scale(19, d);
        for (i, (t, tone)) in lines.iter().take(3).enumerate() {
            let r = rect(
                a.info.left,
                a.info.top + i as i32 * lh,
                a.info.right - a.info.left,
                lh,
            );
            let (c, font) = match tone {
                Tone::Strong => (p.text, f.bold),
                Tone::Warn => (p.warn, f.bold),
                Tone::Normal => (p.dim, f.normal),
            };
            ui::text(hdc, t, &r, c, font, 0);
        }

        self.paint_bar(hdc, &a.bar);
        let (l1, l2) = self.status_lines();
        let half = (a.status.bottom - a.status.top) / 2;
        let r1 = RECT {
            bottom: a.status.top + half,
            ..a.status
        };
        let r2 = RECT {
            top: a.status.top + half,
            ..a.status
        };
        ui::text(
            hdc,
            &l1.0,
            &r1,
            match l1.1 {
                Tone::Warn => p.error,
                Tone::Strong => p.text,
                Tone::Normal => p.dim,
            },
            if l1.1 == Tone::Normal {
                f.normal
            } else {
                f.bold
            },
            0,
        );
        ui::text(
            hdc,
            &l2.0,
            &r2,
            if l2.1 == Tone::Warn { p.warn } else { p.dim },
            f.normal,
            0,
        );

        if self.limits_open.get() {
            ui::text(
                hdc,
                "Limits apply live. Rightmost slider position or an empty field = no limit.",
                &a.limits_hdr,
                p.dim,
                f.small,
                0,
            );
            for (i, n) in AUTO_NAMES.iter().enumerate() {
                ui::text(hdc, n, &a.auto_label[i], p.text, f.normal, 0);
            }
            ui::text(hdc, "Keep CPU under", &a.cpu_label, p.text, f.normal, 0);
            ui::text(hdc, "% (whole system)", &a.cpu_unit, p.dim, f.small, 0);
            ui::text(hdc, "Games", &a.apps_label, p.text, f.normal, 0);
            ui::text(hdc, "Schedule", &a.sched_label, p.text, f.normal, 0);
            let u = self.usage.borrow().clone();
            // Meters show the caps in force (after automatic rules).
            let s = self.limits.effective();
            let caps = Self::values(&s);
            let scales = self.scales();
            let peak = self.peak_rate.get();
            for i in 0..LIMIT_ROWS {
                ui::text(hdc, LIMIT_NAMES[i], &a.limit_label[i], p.text, f.normal, 0);
                ui::text(hdc, scales[i].unit(), &a.limit_unit[i], p.dim, f.small, 0);
                let (used, cap, label) = match i {
                    0 => (
                        u.net_bps,
                        caps[0] as f64,
                        format!("{}/s", human(u.net_bps as u64)),
                    ),
                    1 => (
                        u.up_bps,
                        caps[1] as f64,
                        format!("{}/s", human(u.up_bps as u64)),
                    ),
                    2 => (
                        u.disk_bps,
                        caps[2] as f64,
                        format!("{}/s", human(u.disk_bps as u64)),
                    ),
                    3 => (
                        u.cpu_percent,
                        caps[3] as f64,
                        format!("{:.0}% of the machine", u.cpu_percent),
                    ),
                    4 => (
                        u.ram as f64,
                        self.limits.ram(rivet_core::download::DEFAULT_RAM) as f64,
                        format!("app {}", human(u.ram)),
                    ),
                    5 => (
                        self.limits.thread_budget() as f64,
                        0.0,
                        format!("up to {} threads", self.limits.thread_budget()),
                    ),
                    _ => (
                        u.connections as f64,
                        caps[6] as f64,
                        format!("{} open", u.connections),
                    ),
                };
                let scale_max = if cap > 0.0 {
                    cap
                } else {
                    match i {
                        0..=2 => peak[i].max(1.0),
                        3 => 100.0,
                        _ => used.max(1.0),
                    }
                };
                let frac = (used / scale_max).clamp(0.0, 1.0);
                let r = a.meter[i];
                ui::fill(hdc, &r, p.track);
                let fr = RECT {
                    right: r.left + ((r.right - r.left) as f64 * frac) as i32,
                    ..r
                };
                let busy = cap > 0.0 && used >= cap * 0.9 && i != 4;
                ui::fill(hdc, &fr, if busy { p.warn } else { p.accent });
                let txt = if cap > 0.0 && i != 4 && i != 5 {
                    format!("{label}  (cap {})", scales[i].text(caps[i]))
                } else {
                    label
                };
                let tr = RECT {
                    left: r.left + scale(6, d),
                    ..r
                };
                ui::text(hdc, &txt, &tr, p.text, f.small, 0);
            }
        }
        if self.details_open.get() {
            let c = self.counts_text();
            ui::text(hdc, &c, &a.counts, p.dim, f.normal, 0);
        }
    }

    fn paint_bar(&self, hdc: HDC, r: &RECT) {
        let (w, h) = (
            (r.right - r.left).max(1) as usize,
            (r.bottom - r.top).max(1) as usize,
        );
        let p = self.pal.get();
        let mut bar = self.bar.borrow_mut();
        let bar = &mut *bar;
        bar.px.resize(w * h, p.track);
        let prog = self.progress.borrow().clone();
        let list = self.list.borrow();
        let items = list.items.clone();
        drop(list);
        let raw_single = self.list.borrow().single.is_some();
        match (&prog, raw_single) {
            // One raw file: the byte map of the download.
            (Some(pg), true) => {
                let total = pg.total.load(Relaxed);
                let st = pg.stage();
                let verified = if st == Stage::Done {
                    u64::MAX
                } else {
                    pg.verified.load(Relaxed)
                };
                procbar::render_map(&mut bar.px, w, h, &pg.map, total, verified, &p);
            }
            _ => {
                let v = items.view();
                let ptr = Arc::as_ptr(&items) as usize;
                if bar.version != items.version()
                    || bar.items_ptr != ptr
                    || bar.cum.len() != v.len() + 1
                {
                    bar.cum = procbar::layout(&v);
                    bar.version = items.version();
                    bar.items_ptr = ptr;
                }
                // The archive's own download along the top while it streams.
                let band = prog.as_ref().and_then(|pg| {
                    let total = pg.total.load(Relaxed);
                    let downloading = matches!(self.kind(), Some(Kind::Http));
                    (downloading && total != u64::MAX && total > 0)
                        .then(|| procbar::band_from_map(&pg.map, total))
                });
                if v.is_empty() {
                    bar.px.fill(p.track);
                } else {
                    procbar::render_items(&mut bar.px, w, h, &v, &bar.cum, band.as_deref(), &p);
                }
            }
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..unsafe { std::mem::zeroed() }
            },
            ..unsafe { std::mem::zeroed() }
        };
        // One blit for the whole strip.
        // SAFETY: the buffer holds w*h 32-bit pixels, top-down.
        unsafe {
            SetDIBitsToDevice(
                hdc,
                r.left,
                r.top,
                w as u32,
                h as u32,
                0,
                0,
                0,
                h as u32,
                bar.px.as_ptr().cast(),
                &bmi,
                DIB_RGB_COLORS,
            );
        }
    }

    fn info_lines(&self) -> Vec<(String, Tone)> {
        if let Some(n) = self.note.borrow().as_ref() {
            return vec![(n.clone(), Tone::Normal)];
        }
        match self.st.get() {
            St::Empty => vec![(
                "Paste a link (https://, magnet:), a .torrent or an archive, or drop a file here"
                    .into(),
                Tone::Normal,
            )],
            St::Planning => vec![("Looking it up...".into(), Tone::Normal)],
            St::PlanFailed => vec![(self.message.borrow().0.clone(), Tone::Warn)],
            _ => self
                .plan
                .borrow()
                .as_ref()
                .map(|p| p.lines.clone())
                .unwrap_or_default(),
        }
    }

    fn status_lines(&self) -> ((String, Tone), (String, Tone)) {
        let st = self.st.get();
        let msg = self.message.borrow().clone();
        match st {
            St::Running | St::Stopping => {
                let Some(pg) = self.progress.borrow().clone() else {
                    return ((String::new(), Tone::Normal), (String::new(), Tone::Normal));
                };
                let snap = pg.snapshot();
                let u = self.usage.borrow().clone();
                // Streaming archives write nothing until extracted: count
                // what has arrived too.
                let done = snap
                    .written
                    .max(snap.consumed)
                    .max(snap.total.map_or(0, |t| snap.received.min(t)));
                let peers = self.kind() == Some(Kind::Torrent);
                let mut a = match snap.total {
                    Some(t) if t > 0 => {
                        let eta = (t - done.min(t)) as f64 / u.net_bps.max(1.0);
                        format!(
                            "{:.1}%   {} of {}   ·   {}/s   ·   ETA {}",
                            done as f64 * 100.0 / t as f64,
                            human(done),
                            human(t),
                            human(u.net_bps as u64),
                            fmt_eta(eta)
                        )
                    }
                    _ => format!("{}   ·   {}/s", human(done), human(u.net_bps as u64)),
                };
                match snap.stage {
                    Stage::Verifying if peers => a = "Checking data already on disk...".into(),
                    Stage::Seeding => a = format!("Seeding: {} uploaded", human(snap.uploaded)),
                    Stage::Connecting => a = "Connecting...".into(),
                    _ => {}
                }
                if st == St::Stopping {
                    a = format!("Stopping...   {a}");
                }
                let mut b = format!(
                    "disk {}/s   ·   {} {}   ·   CPU {:.0}%   ·   RAM {}",
                    human(u.disk_bps as u64),
                    snap.connections,
                    if peers { "peers" } else { "connections" },
                    u.cpu_percent,
                    human(u.ram)
                );
                if snap.extracted_files > 0 {
                    b.push_str(&format!("   ·   {} files out", snap.extracted_files));
                }
                if snap.uploaded > 0 && snap.stage != Stage::Seeding {
                    b.push_str(&format!("   ·   up {}", human(snap.uploaded)));
                }
                let mut tone = if u.limited_by.is_empty() {
                    Tone::Normal
                } else {
                    b = format!("Limited by {}   ·   {b}", u.limited_by.join(", "));
                    Tone::Warn
                };
                if u.paused {
                    let why = u.auto.clone().unwrap_or_else(|| "paused".into());
                    a = format!("{}{} (resumes by itself)", why[..1].to_uppercase(), &why[1..]);
                    tone = Tone::Warn;
                } else if let Some(r) = &u.auto {
                    b = format!("Auto: {r}   ·   {b}");
                }
                ((a, Tone::Strong), (b, tone))
            }
            St::Done => {
                let o = self.outcome.borrow();
                let s = o.as_ref().map(|o| o.summary.clone()).unwrap_or_default();
                let w = o
                    .as_ref()
                    .and_then(|o| o.warnings.first().cloned())
                    .map(|w| (format!("warning: {w}"), Tone::Warn))
                    .unwrap_or_else(|| {
                        (
                            "The Details panel lists every file installed.".into(),
                            Tone::Normal,
                        )
                    });
                ((s, Tone::Strong), w)
            }
            St::Failed | St::Paused => (
                msg,
                (
                    if st == St::Paused {
                        "Partial data is kept. Press Resume to continue, or Cancel to remove it."
                            .into()
                    } else {
                        String::new()
                    },
                    Tone::Normal,
                ),
            ),
            St::Planned => {
                let p = self.plan.borrow();
                let ready = match p.as_ref() {
                    Some(p) if p.routed => {
                        let l = self.list.borrow();
                        let v = l.items.view();
                        let c = model::counts(&v);
                        if v.is_empty() {
                            "Ready. Press Start.".to_string()
                        } else {
                            format!("Ready: {} files, {}. Press Start.", c.files, human(c.bytes))
                        }
                    }
                    Some(p) => match &p.save_as {
                        Some(s) => format!("Ready: saves as {}. Press Start.", s.display()),
                        None => "Ready. Press Start.".into(),
                    },
                    None => String::new(),
                };
                let err = self.routes_error.borrow().clone();
                (
                    (ready, Tone::Strong),
                    match err {
                        Some(e) => (e, Tone::Warn),
                        None => (msg.0, msg.1),
                    },
                )
            }
            _ => (msg, (String::new(), Tone::Normal)),
        }
    }

    fn counts_text(&self) -> String {
        match self.tab.get() {
            Tab::Pick => match self.tree.borrow().as_ref() {
                Some(t) => {
                    let (f, b) = t.picked();
                    format!(
                        "Picked {f} of {} files, {} of {}. Unchecked files aren't installed{}.",
                        t.nodes[0].files,
                        human(b),
                        human(t.nodes[0].size),
                        if self.kind() == Some(Kind::Torrent) { " or downloaded" } else { "" }
                    )
                }
                None => "The file list isn't known yet for this source.".into(),
            },
            Tab::After => {
                "All optional. Nothing outside the install folder changes unless you choose it here.".into()
            }
            Tab::Queue => {
                let q = self.queue.borrow();
                let waiting = q.iter().filter(|j| j.status == QStatus::Waiting).count();
                let failed = q
                    .iter()
                    .filter(|j| matches!(j.status, QStatus::Failed(_)))
                    .count();
                if q.is_empty() {
                    "Empty. Look up a source, then press \"Add to queue\"; Start runs the queue in order.".into()
                } else {
                    format!("{} jobs: {waiting} waiting, {failed} failed. Jobs run one after another.", q.len())
                }
            }
            Tab::Layout => {
                "Routes: one per line, e.g.  *.exe;*.dll -> C:\\Apps\\Game   or   assets/** -> D:\\Data. First match wins.".into()
            }
            Tab::Files => {
                let l = self.list.borrow();
                let v = l.items.view();
                let c = model::counts(&v);
                let ps = &c.per_stage;
                let mut s = format!(
                    "{} files, {}   ·   {} done ({})",
                    c.files,
                    human(c.bytes),
                    c.done_files,
                    human(c.done_bytes)
                );
                let names = [
                    (ItemStage::Download, "downloading"),
                    (ItemStage::Extract, "extracting"),
                    (ItemStage::Write, "writing"),
                    (ItemStage::Pending, "waiting"),
                    (ItemStage::Skipped, "skipped"),
                    (ItemStage::Failed, "failed"),
                ];
                for (st, n) in names {
                    if ps[st as usize] > 0 {
                        s.push_str(&format!("   ·   {} {n}", ps[st as usize]));
                    }
                }
                s
            }
        }
    }

    // ---- owner-drawn buttons -------------------------------------------------------

    fn draw_item(&self, di: &DRAWITEMSTRUCT) {
        let p = self.pal.get();
        let f = self.fonts.get();
        let id = di.CtlID as u16;
        let r = di.rcItem;
        let hdc = di.hDC;
        let pressed = di.itemState & ODS_SELECTED != 0;
        let focus = di.itemState & ODS_FOCUS != 0;
        let disabled = di.itemState & ODS_DISABLED != 0;
        let text = ui::get_text(di.hwndItem)
            .replace("&&", "\u{1}")
            .replace('&', "")
            .replace('\u{1}', "&");
        let d = self.dpi.get();
        ui::fill(hdc, &r, p.bg);
        let toggle_idx = match id {
            ID_EXTRACT => Some(0),
            ID_KEEP => Some(1),
            ID_LINK => Some(2),
            ID_DHT => Some(3),
            ID_SEED => Some(4),
            _ => None,
        };
        let post_idx = (ID_POST_TOGGLE0..ID_POST_TOGGLE0 + POST_TOGGLES as u16)
            .contains(&id)
            .then(|| (id - ID_POST_TOGGLE0) as usize);
        if toggle_idx.is_some() || post_idx.is_some() {
            let on = match (toggle_idx, post_idx) {
                (Some(t), _) => self.toggles.get()[t],
                (_, Some(t)) => self.post_on.get()[t],
                _ => false,
            };
            let bs = scale(14, d);
            let by = r.top + (r.bottom - r.top - bs) / 2;
            let b = rect(r.left + scale(2, d), by, bs, bs);
            ui::fill(hdc, &b, if on { p.accent } else { p.border });
            if !on {
                let inner = RECT {
                    left: b.left + 1,
                    top: b.top + 1,
                    right: b.right - 1,
                    bottom: b.bottom - 1,
                };
                ui::fill(hdc, &inner, p.surface);
            } else {
                // A check mark.
                let pts = [
                    POINT {
                        x: b.left + bs * 3 / 14,
                        y: b.top + bs * 7 / 14,
                    },
                    POINT {
                        x: b.left + bs * 6 / 14,
                        y: b.top + bs * 10 / 14,
                    },
                    POINT {
                        x: b.left + bs * 11 / 14,
                        y: b.top + bs * 4 / 14,
                    },
                ];
                // SAFETY: plain GDI drawing with a temporary pen.
                unsafe {
                    let pen = CreatePen(PS_SOLID, scale(2, d), cref(p.accent_text));
                    let old = SelectObject(hdc, pen as _);
                    Polyline(hdc, pts.as_ptr(), 3);
                    SelectObject(hdc, old);
                    DeleteObject(pen as _);
                }
            }
            let tr = RECT {
                left: b.right + scale(6, d),
                ..r
            };
            ui::text(
                hdc,
                &text,
                &tr,
                if disabled { p.dim } else { p.text },
                f.normal,
                0,
            );
            if focus {
                let fr = RECT {
                    left: tr.left - 2,
                    ..r
                };
                // SAFETY: valid DC and rect.
                unsafe { DrawFocusRect(hdc, &fr) };
            }
            return;
        }
        let tab_idx = (ID_TAB0..ID_TAB0 + 5)
            .contains(&id)
            .then(|| (id - ID_TAB0) as usize);
        if let Some(t) = tab_idx {
            let sel = self.tab.get() as usize == t;
            ui::text(
                hdc,
                &text,
                &r,
                if sel { p.text } else { p.dim },
                if sel { f.bold } else { f.normal },
                DT_CENTER,
            );
            if sel {
                let u = rect(
                    r.left,
                    r.bottom - scale(3, d),
                    r.right - r.left,
                    scale(3, d),
                );
                ui::fill(hdc, &u, p.accent);
            }
            if focus {
                // SAFETY: valid DC and rect.
                unsafe { DrawFocusRect(hdc, &r) };
            }
            return;
        }
        let primary = id == ID_START;
        let (bg, fg) = if primary {
            if disabled {
                (p.border, p.dim)
            } else if pressed {
                (p.accent_hot, p.accent_text)
            } else {
                (p.accent, p.accent_text)
            }
        } else if pressed {
            (p.border, p.text)
        } else {
            (p.surface, if disabled { p.dim } else { p.text })
        };
        // SAFETY: plain GDI drawing with temporary objects.
        unsafe {
            let br = CreateSolidBrush(cref(bg));
            let pen = CreatePen(PS_SOLID, 1, cref(if primary { bg } else { p.border }));
            let ob = SelectObject(hdc, br as _);
            let op = SelectObject(hdc, pen as _);
            let rr = scale(6, d);
            RoundRect(hdc, r.left, r.top, r.right, r.bottom, rr, rr);
            SelectObject(hdc, ob);
            SelectObject(hdc, op);
            DeleteObject(br as _);
            DeleteObject(pen as _);
        }
        let label = match id {
            ID_PRESET => format!("{text} \u{25BE}"),
            ID_DETAILS => format!(
                "{} {}",
                text,
                if self.details_open.get() {
                    "\u{25B4}"
                } else {
                    "\u{25BE}"
                }
            ),
            ID_LIMITS => format!(
                "{} {}",
                text,
                if self.limits_open.get() {
                    "\u{25B4}"
                } else {
                    "\u{25BE}"
                }
            ),
            _ => text,
        };
        ui::text(
            hdc,
            &label,
            &r,
            fg,
            if primary { f.big } else { f.normal },
            DT_CENTER,
        );
        if focus {
            let fr = RECT {
                left: r.left + 3,
                top: r.top + 3,
                right: r.right - 3,
                bottom: r.bottom - 3,
            };
            // SAFETY: valid DC and rect.
            unsafe { DrawFocusRect(hdc, &fr) };
        }
    }

    // ---- requests --------------------------------------------------------------------

    fn spec(&self) -> Result<DownloadSpec, String> {
        let source = ui::get_text(self.hw.source).trim().to_string();
        let dest = PathBuf::from(ui::get_text(self.hw.dest).trim());
        if dest.as_os_str().is_empty() {
            return Err("Choose where to install (the \"Install to\" folder)".into());
        }
        let dest = std::path::absolute(&dest).unwrap_or(dest);
        let mut s = DownloadSpec::new(source.clone(), dest.clone());
        let t = self.toggles.get();
        let kind = job::kind_of(&source);
        s.extract = t[0]
            && match kind {
                Some(Kind::Local) | Some(Kind::Torrent) => true,
                _ => looks_like_archive(&name_hint(&source)),
            };
        s.keep_archive = t[1];
        s.link = t[2];
        s.overwrite = match send(self.hw.overwrite, CB_GETCURSEL, 0, 0) {
            1 => Overwrite::Skip,
            2 => Overwrite::Replace,
            3 => Overwrite::Newer,
            _ => Overwrite::Fail,
        };
        s.limits = self.limits.clone();
        let mx = self.limits.max_connections.load(Relaxed);
        if mx > 0 {
            s.max_connections = mx;
            s.initial_connections = s.initial_connections.min(mx);
        }
        let routes = if self.hw.routes.get().is_null() {
            self.routes_text.borrow().clone()
        } else {
            ui::get_text(self.hw.routes.get())
        };
        for line in routes
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
        {
            s.rules
                .push(Rule::parse(line, &dest).map_err(|e| format!("Route: {e}"))?);
        }
        {
            let ps = self.preset_select.borrow();
            s.select.include = ps.include.clone();
            s.select.exclude = ps.exclude.clone();
        }
        if let Some(t) = self.tree.borrow().as_ref() {
            let skip = t.skip_set();
            if !skip.is_empty() {
                s.select.skip = Arc::new(skip);
            }
        }
        Ok(s)
    }

    fn request(&self) -> Result<Request, String> {
        let t = self.toggles.get();
        let mut spec = self.spec()?;
        spec.check = self.check_mode.get();
        if spec.check != rivet_core::extract::Check::Off
            && job::kind_of(&spec.url) != Some(Kind::Http)
        {
            spec.extract = true;
        }
        Ok(Request {
            generation: self.generation.get(),
            spec,
            torrent: TorrentOpts {
                dht: t[3],
                seed: t[4],
                seed_ratio: t[4].then_some(1.0),
            },
            post: self.current_post(),
            auto: self.auto.borrow().clone(),
            defender: self.defender.get(),
            owner: self.hw.main as isize,
        })
    }

    /// Look up the source (debounced while typing).
    fn request_plan(&self) {
        if matches!(self.st.get(), St::Running | St::Stopping) {
            return;
        }
        *self.note.borrow_mut() = None;
        self.plan_control.borrow().cancel();
        let g = self.generation.get() + 1;
        self.generation.set(g);
        *self.plan.borrow_mut() = None;
        *self.tree.borrow_mut() = None;
        self.reset_list(Arc::new(Items::new()), None);
        if self.kind().is_none() {
            self.st.set(St::Empty);
            self.update_controls();
            return;
        }
        let r = match self.request() {
            Ok(r) => r,
            Err(e) => {
                *self.message.borrow_mut() = (e, Tone::Warn);
                self.st.set(St::PlanFailed);
                self.update_controls();
                return;
            }
        };
        // Picks belong to the previous source.
        let mut r = r;
        r.spec.select = Default::default();
        let c = Arc::new(Control::new());
        *self.plan_control.borrow_mut() = c.clone();
        self.st.set(St::Planning);
        *self.message.borrow_mut() = (String::new(), Tone::Normal);
        self.worker.plan(r, c);
        self.update_controls();
    }

    fn reset_list(&self, items: Arc<Items>, single: Option<PathBuf>) {
        {
            let mut l = self.list.borrow_mut();
            l.items = items;
            l.single = single;
            l.rows = Rows {
                sort: l.rows.sort,
                filter: l.rows.filter.clone(),
                ..Default::default()
            };
            let items = l.items.clone();
            let v = items.view();
            let ls = ListState {
                items: l.items.clone(),
                rows: Rows::default(),
                router: l.router.clone(),
                single: l.single.clone(),
            };
            l.rows.rebuild(&v, &|n| ls.dest(n));
        }
        self.refresh_list(true);
    }

    fn refresh_list(&self, all: bool) {
        let n = {
            let mut l = self.list.borrow_mut();
            let items = l.items.clone();
            let v = items.view();
            if l.rows.stale(&v) {
                let ls = ListState {
                    items: l.items.clone(),
                    rows: Rows::default(),
                    router: l.router.clone(),
                    single: l.single.clone(),
                };
                l.rows.rebuild(&v, &|n| ls.dest(n));
            }
            l.rows.len(&v)
        };
        let flags = if all {
            0
        } else {
            LVSICF_NOINVALIDATEALL | LVSICF_NOSCROLL
        };
        send(self.hw.list.get(), LVM_SETITEMCOUNT, n, flags as isize);
        if !all {
            let top = send(self.hw.list.get(), LVM_GETTOPINDEX, 0, 0).max(0) as usize;
            let per = send(self.hw.list.get(), LVM_GETCOUNTPERPAGE, 0, 0).max(0) as usize + 1;
            send(
                self.hw.list.get(),
                LVM_REDRAWITEMS,
                top,
                (top + per).min(n.max(1) - 1) as isize,
            );
        }
    }

    /// Apply a fresh plan: info, preview rows, picker tree, suggested folder.
    fn on_planned(&self, info: PlanInfo) {
        let mut router = Router::new(&info.root);
        if let Ok(s) = self.spec() {
            router.rules = s.rules.clone();
            router.link = s.link;
        }
        // Suggest a folder named after an archive, unless the user chose one.
        if info.routed && info.kind != Kind::Torrent && !self.dest_user_set.get() {
            let d = downloads_dir().join(stem(&info.name));
            self.suppress.set(true);
            ui::set_text(self.hw.dest, &d.display().to_string());
            self.suppress.set(false);
            router.dest = d;
        }
        self.list.borrow_mut().router = router;
        let items = Arc::new(Items::new());
        let mut single = None;
        if let Some(e) = &info.entries {
            items.prefill(
                e.iter()
                    .filter(|e| !e.dir)
                    .map(|e| (e.path.as_str(), e.size)),
            );
            *self.tree.borrow_mut() = Some(Tree::build(
                e.iter()
                    .filter(|e| !e.dir)
                    .map(|e| (e.path.as_str(), e.size)),
            ));
        } else if !info.routed {
            items.prefill([(info.name.as_str(), info.size.unwrap_or(0))]);
            single = info.save_as.clone();
        }
        *self.plan.borrow_mut() = Some(info);
        if let (Some(skip), Some(t)) = (
            self.pending_skip.borrow_mut().take(),
            self.tree.borrow_mut().as_mut(),
        ) {
            for i in 1..t.nodes.len() {
                if skip.contains(&t.path(i).to_lowercase()) {
                    t.set(i, false);
                }
            }
        }
        self.st.set(St::Planned);
        self.reset_list(items, single);
        self.rebuild_tree();
        self.update_preview();
        self.update_controls();
        self.layout();
        if self.autostart.replace(false) || (self.args.start && self.queue_pos.get().is_none()) {
            self.start();
        }
        self.maybe_snapshot(When::Planned);
    }

    /// Re-route the preview rows (routes, picks, link changed).
    fn update_preview(&self) {
        let spec = self.spec();
        *self.routes_error.borrow_mut() = spec.as_ref().err().cloned();
        let Ok(spec) = spec else {
            invalidate(self.hw.main, None);
            return;
        };
        let root = self.plan.borrow().as_ref().map(|p| p.root.clone());
        let Some(mut root) = root else { return };
        if self
            .plan
            .borrow()
            .as_ref()
            .is_some_and(|p| p.kind != Kind::Torrent)
        {
            root = spec.dest_dir.clone();
        }
        let router = Router {
            dest: root,
            rules: spec.rules.clone(),
            select: spec.select.clone(),
            link: spec.link,
        };
        if !matches!(self.st.get(), St::Running | St::Stopping | St::Done) {
            let l = self.list.borrow();
            let v = l.items.view();
            let n = v.len();
            let names: Vec<String> = (0..n).map(|i| v.name(i).to_string()).collect();
            drop(v);
            let routed = self.plan.borrow().as_ref().is_some_and(|p| p.routed);
            for (i, name) in names.iter().enumerate() {
                let skip = routed && router.place(name).full().is_none();
                l.items.set_stage(
                    i as u32,
                    if skip {
                        ItemStage::Skipped
                    } else {
                        ItemStage::Pending
                    },
                );
            }
        }
        // Layout text.
        let text = {
            let l = self.list.borrow();
            let v = l.items.view();
            let entries: Vec<rivet_core::extract::EntryInfo> = (0..v.len())
                .map(|i| rivet_core::extract::EntryInfo {
                    path: v.name(i).to_string(),
                    size: v.size(i),
                    dir: false,
                })
                .collect();
            layout_text(
                &router,
                &entries,
                self.plan.borrow().as_ref().is_some_and(|p| p.routed),
            )
        };
        self.suppress.set(true);
        ui::set_text(self.hw.layout.get(), &text);
        self.suppress.set(false);
        self.list.borrow_mut().router = router;
        self.refresh_list(true);
        invalidate(self.hw.main, None);
    }

    /// The After install options.
    fn current_post(&self) -> rivet_core::install::PostInstall {
        let edits = self.hw.post_edits.get();
        let backing = self.post_text.borrow().clone();
        let text = |i: usize| {
            let t = if edits[i].is_null() {
                backing[i].clone()
            } else {
                ui::get_text(edits[i])
            };
            let t = t.trim().to_string();
            (!t.is_empty()).then_some(t)
        };
        let on = self.post_on.get();
        rivet_core::install::PostInstall {
            name: text(0),
            shortcut_target: text(1),
            start_menu: on[0],
            desktop: on[1],
            path_dirs: text(2).into_iter().collect(),
            uninstall_entry: on[2],
            record: false,
            portable: on[3],
            run: text(3),
        }
    }

    fn start(&self) {
        if let Ok(spec) = self.spec() {
            let targets: Vec<PathBuf> = spec.rules.iter().map(|r| r.target.clone()).collect();
            if let Err(e) = self.current_post().validate(&spec.dest_dir, &targets) {
                *self.message.borrow_mut() = (e.to_string(), Tone::Warn);
                invalidate(self.hw.main, None);
                return;
            }
        }
        if self.queue_pos.get().is_none() && self.queue_waiting() {
            if self.st.get() == St::Planned && !ui::get_text(self.hw.source).trim().is_empty() {
                self.add_to_queue();
            }
            self.next_job();
            return;
        }
        match self.st.get() {
            St::Planned | St::Paused | St::Failed => {}
            St::Done => {
                self.open_folder();
                return;
            }
            _ => return,
        }
        let r = match self.request() {
            Ok(r) => r,
            Err(e) => {
                *self.message.borrow_mut() = (e, Tone::Warn);
                invalidate(self.hw.main, None);
                return;
            }
        };
        let routed = self.plan.borrow().as_ref().is_some_and(|p| p.routed);
        let progress = Arc::new(Progress::with_items());
        let single = self.list.borrow().single.clone();
        if !routed || single.is_some() {
            // One raw file: a single row the UI keeps in step.
            let name = self
                .plan
                .borrow()
                .as_ref()
                .map(|p| p.name.clone())
                .unwrap_or_default();
            let size = self
                .plan
                .borrow()
                .as_ref()
                .and_then(|p| p.size)
                .unwrap_or(0);
            if let Some(it) = &progress.items {
                it.prefill([(name.as_str(), size)]);
            }
        }
        let c = Arc::new(Control::new());
        *self.run_control.borrow_mut() = Some(c.clone());
        *self.progress.borrow_mut() = Some(progress.clone());
        *self.monitor.borrow_mut() = Some(Monitor::new(&self.limits, &progress));
        *self.outcome.borrow_mut() = None;
        self.peak_rate.set([0.0; 3]);
        self.started.set(Some(Instant::now()));
        self.st.set(St::Running);
        *self.message.borrow_mut() = (String::new(), Tone::Normal);
        if let Some(it) = progress.items.clone() {
            self.reset_list(it, single);
        }
        // Rules apply from the first byte.
        self.sync_governor();
        self.worker.run(r, progress, c);
        self.update_controls();
        if self.args.snapshot_when == Some(When::Running) {
            unsafe { SetTimer(self.hw.main, TIMER_SNAPSHOT, 1200, None) };
        }
    }

    fn pause(&self) {
        if let Some(c) = self.run_control.borrow().as_ref() {
            c.interrupt();
        }
        self.st.set(St::Stopping);
        self.update_controls();
    }

    fn cancel(&self) {
        match self.st.get() {
            St::Running | St::Stopping => {
                if let Some(c) = self.run_control.borrow().as_ref() {
                    c.cancel();
                }
                self.st.set(St::Stopping);
            }
            St::Paused => {
                // Partial data from the stopped run: roll it back by running
                // a cancel-only pass is not available; tell the user.
                *self.message.borrow_mut() = (
                    "Stopped. Partial data stays until you resume or delete the .rivet-part files."
                        .into(),
                    Tone::Normal,
                );
                self.st.set(St::Planned);
            }
            St::Planning => {
                self.plan_control.borrow().cancel();
                self.st.set(St::Empty);
            }
            _ => {}
        }
        self.update_controls();
    }

    fn on_finished(&self, res: Result<job::Outcome, rivet_core::Error>) {
        self.tick(); // final numbers
        match res {
            Ok(o) => {
                let problems = o.problems;
                *self.outcome.borrow_mut() = Some(o);
                self.st.set(St::Done);
                self.exit_code.set(if problems { 5 } else { 0 });
                if !self.args.exit_when_done && !self.details_open.get() {
                    self.details_open.set(true);
                    self.create_details();
                    self.tab.set(Tab::Files);
                    self.resize_window();
                }
            }
            Err(e) => {
                let code = exit_code(e.kind);
                self.exit_code.set(code);
                let paused = e.kind == rivet_core::ErrorKind::Interrupted;
                *self.message.borrow_mut() = (
                    if paused {
                        "Paused.".into()
                    } else if e.kind == rivet_core::ErrorKind::Cancelled {
                        "Cancelled. Everything this job wrote was removed.".into()
                    } else {
                        format!("Failed: {e}")
                    },
                    if paused { Tone::Strong } else { Tone::Warn },
                );
                self.st.set(if paused {
                    St::Paused
                } else if e.kind == rivet_core::ErrorKind::Cancelled {
                    St::Planned
                } else {
                    St::Failed
                });
            }
        }
        *self.run_control.borrow_mut() = None;
        *self.progress.borrow_mut() = None;
        if self.args.check == rivet_core::extract::Check::Off {
            self.check_mode.set(rivet_core::extract::Check::Off);
        }
        self.update_controls();
        self.refresh_list(true);
        // Idle again: hand the job's memory back to Windows.
        rivet_platform::limits::trim_working_set();
        if self.close_pending.get() {
            // SAFETY: plain call.
            unsafe { DestroyWindow(self.hw.main) };
            return;
        }
        if let Some(i) = self.queue_pos.get() {
            let st = self.st.get();
            if st == St::Paused {
                // Resume continues this job, then the rest of the queue.
                return;
            }
            let msg = match st {
                St::Done => QStatus::Done(
                    self.outcome
                        .borrow()
                        .as_ref()
                        .map(|o| o.summary.clone())
                        .unwrap_or_default(),
                ),
                _ => QStatus::Failed(self.message.borrow().0.clone()),
            };
            self.set_job_status(i, msg);
            if self.next_job() {
                return;
            }
        }
        self.all_finished();
    }

    /// No job left to run: the after-action, a snapshot, exit for scripts.
    fn all_finished(&self) {
        let failed = self
            .queue
            .borrow()
            .iter()
            .any(|j| matches!(j.status, QStatus::Failed(_)));
        let ok = self.exit_code.get() == 0 && !failed;
        let then = match send(self.hw.when, CB_GETCURSEL, 0, 0) {
            1 => rivet_platform::power::AfterJob::Sleep,
            2 => rivet_platform::power::AfterJob::Shutdown,
            _ => rivet_platform::power::AfterJob::Nothing,
        };
        if ok && then != rivet_platform::power::AfterJob::Nothing {
            let m = match rivet_platform::power::perform(then) {
                Ok(m) => (m, Tone::Strong),
                Err(e) => (
                    format!("Couldn't {}: {e}", rivet_platform::power::describe(then)),
                    Tone::Warn,
                ),
            };
            *self.message.borrow_mut() = m;
            invalidate(self.hw.main, None);
        }
        if self.args.snapshot_when == Some(When::Done) {
            self.snapshot();
        }
        if self.args.exit_when_done {
            let code = if failed && self.exit_code.get() == 0 {
                1
            } else {
                self.exit_code.get()
            };
            // SAFETY: plain call.
            unsafe { PostQuitMessage(code) };
        }
    }

    fn queue_waiting(&self) -> bool {
        self.queue
            .borrow()
            .iter()
            .any(|j| j.status == QStatus::Waiting)
    }

    /// Queue the current source with the current options and picks.
    fn add_to_queue(&self) {
        let source = ui::get_text(self.hw.source).trim().to_string();
        if source.is_empty() {
            return;
        }
        let skip = self
            .tree
            .borrow()
            .as_ref()
            .map(|t| t.skip_set())
            .unwrap_or_default();
        self.queue.borrow_mut().push(QJob {
            source,
            preset: self.current_preset(),
            skip,
            status: QStatus::Waiting,
        });
        self.suppress.set(true);
        ui::set_text(self.hw.source, "");
        self.suppress.set(false);
        self.request_plan(); // back to empty
        self.refresh_queue_view();
        *self.message.borrow_mut() = (
            format!(
                "{} jobs in the queue. Add more, or press Start.",
                self.queue.borrow().len()
            ),
            Tone::Normal,
        );
        self.update_controls();
    }

    /// Start the next waiting job. False when none is left.
    fn next_job(&self) -> bool {
        let next = self
            .queue
            .borrow()
            .iter()
            .position(|j| j.status == QStatus::Waiting);
        let Some(i) = next else {
            self.queue_pos.set(None);
            self.refresh_queue_view();
            return false;
        };
        self.queue_pos.set(Some(i));
        self.set_job_status(i, QStatus::Running);
        let (source, preset, skip) = {
            let q = self.queue.borrow();
            (q[i].source.clone(), q[i].preset.clone(), q[i].skip.clone())
        };
        self.apply_preset(&preset);
        self.suppress.set(true);
        ui::set_text(self.hw.source, &source);
        self.suppress.set(false);
        *self.pending_skip.borrow_mut() = (!skip.is_empty()).then_some(skip);
        self.autostart.set(true);
        self.request_plan();
        true
    }

    fn set_job_status(&self, i: usize, s: QStatus) {
        if let Some(j) = self.queue.borrow_mut().get_mut(i) {
            j.status = s;
        }
        self.refresh_queue_view();
    }

    fn refresh_queue_view(&self) {
        let text: String = self
            .queue
            .borrow()
            .iter()
            .enumerate()
            .map(|(i, j)| {
                let st = match &j.status {
                    QStatus::Waiting => "waiting".to_string(),
                    QStatus::Running => "running".to_string(),
                    QStatus::Done(m) => format!("done: {m}"),
                    QStatus::Failed(m) => format!("FAILED: {m}"),
                };
                format!("{}. {}\r\n    {st}\r\n", i + 1, j.source)
            })
            .collect();
        self.suppress.set(true);
        ui::set_text(self.hw.queue_view.get(), &text);
        self.suppress.set(false);
        let n = self.queue.borrow().len();
        let label = if n == 0 {
            "Queue".to_string()
        } else {
            format!("Queue ({n})")
        };
        ui::set_text(self.hw.tabs.get()[3], &label);
        invalidate(self.hw.tabs.get()[3], None);
    }

    fn update_controls(&self) {
        self.sync_governor();
        let st = self.st.get();
        let h = &self.hw;
        let label = match st {
            St::Running => "&Pause",
            St::Stopping => "Stopping...",
            St::Paused => "&Resume",
            St::Done => "&Open folder",
            St::Failed => "&Retry",
            _ => "&Start",
        };
        ui::set_text(h.start, label);
        enable(
            h.start,
            (matches!(
                st,
                St::Planned | St::Running | St::Paused | St::Done | St::Failed
            ) || self.queue_waiting())
                && self.routes_error.borrow().is_none(),
        );
        show(h.queue, st == St::Planned && self.queue_pos.get().is_none());
        show(
            h.cancel,
            matches!(st, St::Running | St::Stopping | St::Paused | St::Planning),
        );
        let editable = !matches!(st, St::Running | St::Stopping);
        for c in [
            h.source,
            h.src_browse,
            h.dest,
            h.dest_browse,
            h.extract,
            h.keep,
            h.link,
            h.overwrite,
            h.dht,
            h.seed,
            h.routes.get(),
        ] {
            enable(c, editable);
        }
        enable(h.tree.get(), editable);
        enable(h.export.get(), st == St::Done || st == St::Failed);
        enable(h.open.get(), true);
        invalidate(h.start, None);
        invalidate(h.main, None);
    }

    // ---- periodic update (10 Hz) ------------------------------------------------------

    fn tick(&self) {
        let pg = self.progress.borrow().clone();
        if let Some(pg) = pg
            && matches!(self.st.get(), St::Running | St::Stopping)
        {
            if let Some(m) = self.monitor.borrow_mut().as_mut() {
                let u = m.sample(&self.limits, &pg);
                let mut peak = self.peak_rate.get();
                peak[0] = peak[0].max(u.net_bps);
                peak[1] = peak[1].max(u.up_bps);
                peak[2] = peak[2].max(u.disk_bps);
                self.peak_rate.set(peak);
                *self.usage.borrow_mut() = u;
            }
            // A raw single file's row follows the download.
            if self.list.borrow().single.is_some()
                && let Some(it) = &pg.items
            {
                let st = pg.stage();
                it.set_done(0, pg.written.load(Relaxed));
                it.set_stage(
                    0,
                    match st {
                        Stage::Done => ItemStage::Done,
                        Stage::Verifying | Stage::Finalizing => ItemStage::Write,
                        Stage::Connecting => ItemStage::Pending,
                        _ => ItemStage::Download,
                    },
                );
            }
            self.refresh_list(false);
            invalidate(self.hw.main, None);
        } else if self.limits_open.get() {
            // Idle: keep the RAM meter honest without busy work.
            let mut u = self.usage.borrow_mut();
            u.ram = rivet_platform::process::memory_stats().private_bytes;
        }
    }

    // ---- picker tree -------------------------------------------------------------------

    fn rebuild_tree(&self) {
        send(self.hw.tree.get(), TVM_DELETEITEM, 0, TVI_ROOT);
        self.tree_items.borrow_mut().clear();
        let n = match self.tree.borrow().as_ref() {
            Some(t) => t.nodes.len(),
            None => return,
        };
        *self.tree_items.borrow_mut() = vec![0; n];
        self.tree_for.set(self.generation.get());
        self.populate(0, TVI_ROOT);
    }

    fn tree_label(t: &Tree, i: usize) -> String {
        let n = &t.nodes[i];
        if n.is_file {
            format!("{}   {}", t.name(i), human(n.size))
        } else {
            format!("{}   {} files, {}", t.name(i), n.files, human(n.size))
        }
    }

    fn state_bits(c: Check) -> u32 {
        (match c {
            Check::Off => 1u32,
            Check::On => 2,
            Check::Mixed => 3,
        }) << 12
    }

    /// Insert the children of node `i` under tree item `parent`.
    fn populate(&self, i: usize, parent: HTREEITEM) {
        let kids: Vec<(usize, String, bool, Check)> = {
            let t = self.tree.borrow();
            let Some(t) = t.as_ref() else { return };
            t.nodes[i]
                .children
                .iter()
                .map(|&c| {
                    let c = c as usize;
                    (
                        c,
                        Self::tree_label(t, c),
                        !t.nodes[c].is_file,
                        t.nodes[c].check,
                    )
                })
                .collect()
        };
        for (c, label, folder, check) in kids {
            let mut w = wide(&label);
            let ins = TVINSERTSTRUCTW {
                hParent: parent,
                hInsertAfter: TVI_LAST,
                Anonymous: TVINSERTSTRUCTW_0 {
                    item: TVITEMW {
                        mask: TVIF_TEXT | TVIF_PARAM | TVIF_CHILDREN | TVIF_STATE,
                        pszText: w.as_mut_ptr(),
                        cChildren: folder as i32,
                        lParam: c as isize,
                        state: Self::state_bits(check),
                        stateMask: TVIS_STATEIMAGEMASK,
                        ..Default::default()
                    },
                },
            };
            let h = send(
                self.hw.tree.get(),
                TVM_INSERTITEMW,
                0,
                &ins as *const _ as isize,
            );
            if let Some(slot) = self.tree_items.borrow_mut().get_mut(c) {
                *slot = h;
            }
        }
    }

    fn sync_tree_states(&self) {
        let states: Vec<(isize, Check)> = {
            let t = self.tree.borrow();
            let Some(t) = t.as_ref() else { return };
            self.tree_items
                .borrow()
                .iter()
                .enumerate()
                .filter(|(_, h)| **h != 0)
                .map(|(i, h)| (*h, t.nodes[i].check))
                .collect()
        };
        for (h, c) in states {
            let it = TVITEMW {
                mask: TVIF_STATE,
                hItem: h,
                state: Self::state_bits(c),
                stateMask: TVIS_STATEIMAGEMASK,
                ..Default::default()
            };
            send(
                self.hw.tree.get(),
                TVM_SETITEMW,
                0,
                &it as *const _ as isize,
            );
        }
    }

    fn tree_toggle(&self, item: isize) {
        let mut tv = TVITEMW {
            mask: TVIF_PARAM,
            hItem: item,
            ..Default::default()
        };
        send(
            self.hw.tree.get(),
            TVM_GETITEMW,
            0,
            &mut tv as *mut _ as isize,
        );
        let node = tv.lParam as usize;
        if let Some(t) = self.tree.borrow_mut().as_mut() {
            let on = t.nodes[node].check != Check::On;
            t.set(node, on);
        }
        // The control flips the box itself after this; set ours afterwards.
        // SAFETY: plain call.
        unsafe { PostMessageW(self.hw.main, WM_TREE_SYNC, 0, 0) };
    }

    // ---- misc actions ----------------------------------------------------------------------

    fn open_folder(&self) {
        let dest = ui::get_text(self.hw.dest);
        let target = self
            .plan
            .borrow()
            .as_ref()
            .filter(|p| p.kind == Kind::Torrent)
            .map(|p| p.root.display().to_string())
            .unwrap_or(dest);
        let op = wide("open");
        let t = wide(&target);
        // SAFETY: valid strings; opens Explorer on the folder.
        unsafe {
            windows_sys::Win32::UI::Shell::ShellExecuteW(
                self.hw.main,
                op.as_ptr(),
                t.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            );
        }
    }

    fn preset_menu(&self) {
        // SAFETY: a temporary popup menu, destroyed before returning.
        let cmd = unsafe {
            let m = CreatePopupMenu();
            let save = wide("&Save preset...");
            let load = wide("&Load preset...");
            let verify = wide("&Verify install (check files, change nothing)");
            let repair = wide("&Repair install (fix missing or changed files)");
            AppendMenuW(m, MF_STRING, 1, save.as_ptr());
            AppendMenuW(m, MF_STRING, 2, load.as_ptr());
            AppendMenuW(m, MF_SEPARATOR, 0, std::ptr::null());
            let can_check = if self.st.get() == St::Planned {
                MF_STRING
            } else {
                MF_STRING | MF_GRAYED
            };
            AppendMenuW(m, can_check, 3, verify.as_ptr());
            AppendMenuW(m, can_check, 4, repair.as_ptr());
            AppendMenuW(m, MF_SEPARATOR, 0, std::ptr::null());
            let defender = wide("Pause &Defender scanning of this folder during the install (asks for administrator rights)");
            let flags = if self.defender.get() { MF_STRING | MF_CHECKED } else { MF_STRING };
            AppendMenuW(m, flags, 5, defender.as_ptr());
            let undo = wide("Remove Defender exclusions left by an interrupted install");
            if !rivet_core::helper::pending_exclusions().is_empty() {
                AppendMenuW(m, MF_STRING, 6, undo.as_ptr());
            }
            let mut r = rect(0, 0, 0, 0);
            GetWindowRect(self.hw.preset, &mut r);
            let c = TrackPopupMenu(
                m,
                TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN,
                r.left,
                r.bottom,
                0,
                self.hw.main,
                std::ptr::null(),
            );
            DestroyMenu(m);
            c
        };
        match cmd {
            1 => self.save_preset(),
            2 => self.load_preset(),
            3 => self.run_check(rivet_core::extract::Check::Verify),
            4 => self.run_check(rivet_core::extract::Check::Repair),
            5 => {
                self.defender.set(!self.defender.get());
                *self.message.borrow_mut() = if self.defender.get() {
                    (
                        "Defender won't scan the destination during this install (Windows asks for administrator rights at Start; scanning is back afterwards).".into(),
                        Tone::Normal,
                    )
                } else {
                    (String::new(), Tone::Normal)
                };
                invalidate(self.hw.main, None);
            }
            6 => {
                // Off the UI thread: Windows asks, then PowerShell runs.
                let owner = self.hw.main as isize;
                std::thread::spawn(move || {
                    let _ = rivet_core::helper::run_elevated(
                        Vec::new(),
                        None,
                        rivet_core::helper::pending_exclusions(),
                        &rivet_core::progress::Progress::default(),
                        &Control::new(),
                        &Arc::new(Limits::default()),
                        &|_, _| {},
                        Some(owner),
                    );
                });
            }
            _ => {}
        }
    }

    /// Verify or repair the install at the destination against the source.
    fn run_check(&self, c: rivet_core::extract::Check) {
        self.check_mode.set(c);
        self.start();
    }

    /// The current options, routes and limits as a preset.
    fn current_preset(&self) -> rivet_core::preset::Preset {
        let t = self.toggles.get();
        let dest = ui::get_text(self.hw.dest).trim().to_string();
        let routes = if self.hw.routes.get().is_null() {
            self.routes_text.borrow().clone()
        } else {
            ui::get_text(self.hw.routes.get())
        };
        let ps = self.preset_select.borrow();
        let profile = self.profile.get();
        let base = profile.unwrap_or(Profile::Balanced).settings();
        rivet_core::preset::Preset {
            dest: (!dest.is_empty()).then(|| PathBuf::from(dest)),
            overwrite: Some(match send(self.hw.overwrite, CB_GETCURSEL, 0, 0) {
                1 => Overwrite::Skip,
                2 => Overwrite::Replace,
                3 => Overwrite::Newer,
                _ => Overwrite::Fail,
            }),
            extract: Some(t[0]),
            keep_archive: Some(t[1]),
            link: Some(t[2]),
            routes: routes
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect(),
            include: ps.include.iter().map(|g| g.as_str().to_string()).collect(),
            exclude: ps.exclude.iter().map(|g| g.as_str().to_string()).collect(),
            profile: Some(profile.unwrap_or(Profile::Balanced)),
            limits: rivet_core::preset::LimitOverrides::changed_from(
                &base,
                &self.limits.settings(),
            ),
            dht: Some(t[3]),
            seed: Some(t[4]),
            seed_ratio: None,
            start_menu: Some(self.post_on.get()[0]),
            desktop: Some(self.post_on.get()[1]),
            shortcut: self.current_post().shortcut_target,
            add_to_path: self.current_post().path_dirs,
            uninstall_entry: Some(self.post_on.get()[2]),
            portable: Some(self.post_on.get()[3]),
            auto: self.auto.borrow().clone(),
        }
    }

    fn save_preset(&self) {
        let Some(path) = crate::dialogs::save_preset(self.hw.main) else {
            return;
        };
        *self.message.borrow_mut() = match rivet_core::preset::save(&path, &self.current_preset()) {
            Ok(()) => (format!("Preset saved to {}", path.display()), Tone::Normal),
            Err(e) => (e.to_string(), Tone::Warn),
        };
        invalidate(self.hw.main, None);
    }

    fn load_preset(&self) {
        let Some(path) = crate::dialogs::open_preset(self.hw.main) else {
            return;
        };
        match rivet_core::preset::load(&path) {
            Ok(p) => {
                self.apply_preset(&p);
                *self.message.borrow_mut() = (
                    format!("Preset loaded from {}", path.display()),
                    Tone::Normal,
                );
            }
            Err(e) => *self.message.borrow_mut() = (e.to_string(), Tone::Warn),
        }
        invalidate(self.hw.main, None);
    }

    pub fn apply_preset(&self, p: &rivet_core::preset::Preset) {
        let h = &self.hw;
        self.suppress.set(true);
        if let Some(d) = &p.dest {
            ui::set_text(h.dest, &d.display().to_string());
            self.dest_user_set.set(true);
        }
        if let Some(o) = p.overwrite {
            let i = match o {
                Overwrite::Fail => 0,
                Overwrite::Skip => 1,
                Overwrite::Replace => 2,
                Overwrite::Newer => 3,
            };
            send(h.overwrite, CB_SETCURSEL, i, 0);
        }
        let mut t = self.toggles.get();
        for (slot, v) in [
            (0, p.extract),
            (1, p.keep_archive),
            (2, p.link),
            (3, p.dht),
            (4, p.seed),
        ] {
            if let Some(v) = v {
                t[slot] = v;
            }
        }
        self.toggles.set(t);
        let routes = p.routes.join("\r\n");
        *self.routes_text.borrow_mut() = routes.clone();
        ui::set_text(h.routes.get(), &routes);
        self.suppress.set(false);
        let parse = |v: &[String]| -> Vec<rivet_core::route::glob::Glob> {
            v.iter()
                .filter_map(|x| rivet_core::route::glob::parse_list(x).ok())
                .flatten()
                .collect()
        };
        *self.preset_select.borrow_mut() = rivet_core::route::Selection {
            include: parse(&p.include),
            exclude: parse(&p.exclude),
            ..Default::default()
        };
        let _ = self.limits.set(&p.settings());
        self.profile.set(if p.limits == Default::default() {
            p.profile.or(Some(Profile::Balanced))
        } else {
            None
        });
        self.sync_limits_ui();
        for b in [h.extract, h.keep, h.link, h.dht, h.seed] {
            invalidate(b, None);
        }
        let mut on = self.post_on.get();
        for (slot, v) in [
            (0, p.start_menu),
            (1, p.desktop),
            (2, p.uninstall_entry),
            (3, p.portable),
        ] {
            if let Some(v) = v {
                on[slot] = v;
            }
        }
        self.post_on.set(on);
        {
            let mut texts = self.post_text.borrow_mut();
            if let Some(t) = &p.shortcut {
                texts[1] = t.clone();
            }
            if let Some(d) = p.add_to_path.first() {
                texts[2] = d.clone();
            }
            let edits = h.post_edits.get();
            self.suppress.set(true);
            for i in [1, 2] {
                ui::set_text(edits[i], &texts[i]);
            }
            self.suppress.set(false);
        }
        for t in h.post_toggles.get() {
            invalidate(t, None);
        }
        *self.auto.borrow_mut() = p.auto.clone();
        self.sync_auto_ui();
        self.sync_governor();
        self.request_plan();
    }

    fn export_csv(&self) {
        let Some(path) = crate::dialogs::save_csv(self.hw.main, "rivet-install-report.csv") else {
            return;
        };
        let text = {
            let l = self.list.borrow();
            let v = l.items.view();
            model::csv(&v, &|n| l.dest(n))
        };
        let r = std::fs::write(&path, text.as_bytes());
        *self.message.borrow_mut() = match r {
            Ok(()) => (format!("Report saved to {}", path.display()), Tone::Normal),
            Err(e) => (format!("Couldn't save the report: {e}"), Tone::Warn),
        };
        invalidate(self.hw.main, None);
    }

    /// Enter in the source field looks it up; in other fields it starts.
    fn on_enter(&self, from: HWND) -> bool {
        let h = &self.hw;
        if from == h.source {
            self.request_plan();
            return true;
        }
        if from == h.dest {
            self.dest_user_set.set(true);
            self.request_plan();
            return true;
        }
        if let Some(i) = h.nums.get().iter().position(|&n| n == from) {
            self.commit_num(i);
            return true;
        }
        if h.auto_edits.get().contains(&from) {
            self.commit_auto();
            return true;
        }
        if from == h.routes.get()
            || from == h.filter.get()
            || from == h.list.get()
            || from == h.tree.get()
        {
            return false;
        }
        if self.st.get() == St::Planned {
            self.start();
            return true;
        }
        false
    }

    fn commit_num(&self, i: usize) {
        let sc = self.scales()[i];
        match sc.parse(&ui::get_text(self.hw.nums.get()[i])) {
            Some(v) => self.set_limit(i, v),
            None => self.sync_limits_ui(),
        }
    }

    fn snapshot(&self) {
        if self.snapped.get() {
            return;
        }
        if let Some(p) = &self.args.snapshot {
            self.snapped.set(true);
            // Paint the window and every control now so the capture is current.
            // SAFETY: plain call.
            unsafe {
                RedrawWindow(
                    self.hw.main,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    RDW_INVALIDATE | RDW_UPDATENOW | RDW_ALLCHILDREN | RDW_ERASE,
                );
            }
            let _ = crate::dialogs::snapshot(self.hw.main, p);
        }
    }

    fn maybe_snapshot(&self, w: When) {
        if self.args.snapshot_when == Some(w) {
            // Let the window repaint first.
            unsafe { SetTimer(self.hw.main, TIMER_SNAPSHOT, 300, None) };
        }
    }

    fn probe(&self) {
        let Some(p) = &self.args.probe else { return };
        let m = rivet_platform::process::memory_stats();
        let mut text = format!(
            "first_paint_ms={:.1}\nworking_set={}\nprivate={}\n",
            self.probe_t0.get().unwrap_or(-1.0),
            m.working_set,
            m.private_bytes
        );
        for (k, v) in self.marks.borrow().iter() {
            text.push_str(&format!("{k}={v:.1}\n"));
        }
        let _ = std::fs::write(p, text);
    }
}

fn fmt_eta(secs: f64) -> String {
    if !secs.is_finite() || secs > 99.0 * 3600.0 {
        return "--:--".into();
    }
    let s = secs.round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// The layout preview for the Routes tab: per target folder and per drive.
fn layout_text(
    router: &Router,
    entries: &[rivet_core::extract::EntryInfo],
    routed: bool,
) -> String {
    if !routed {
        return "This download is saved as one file; routes apply to archives and torrents.".into();
    }
    if entries.is_empty() {
        return "The file list appears when the download starts (this archive type has no index up front). Routes still apply.".into();
    }
    let l = rivet_core::route::layout::layout(router, entries);
    let mut s = String::new();
    for t in &l.targets {
        s.push_str(&format!(
            "{}    {} files, {}{}{}{}\r\n",
            t.root.display(),
            t.files,
            human(t.bytes),
            match &t.rule {
                Some(r) => format!("    [{r}]"),
                None => "    [default]".into(),
            },
            t.link
                .as_ref()
                .map(|l| format!("    linked at {}", l.display()))
                .unwrap_or_default(),
            if t.needs_admin {
                "    (needs administrator rights)"
            } else {
                ""
            }
        ));
    }
    if l.skipped_files > 0 {
        s.push_str(&format!(
            "not installed: {} files, {}\r\n",
            l.skipped_files,
            human(l.skipped_bytes)
        ));
    }
    s.push_str("\r\n");
    for v in &l.volumes {
        s.push_str(&format!(
            "drive {}    needs {}, {} free{}\r\n",
            v.root.display(),
            human(v.bytes),
            v.free.map(human).unwrap_or("?".into()),
            v.problem().map(|p| format!("    {p}")).unwrap_or_default()
        ));
    }
    for r in router.unlinkable_rules() {
        s.push_str(&format!(
            "note: Link folders only applies to \"dir/**\" routes; \"{r}\" won't be linked\r\n"
        ));
    }
    s
}

/// Milliseconds since this process was created.
fn process_age_ms() -> f64 {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let ft = |f: FILETIME| ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64;
    // SAFETY: plain out-parameters.
    unsafe {
        let z = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut c, mut e, mut k, mut u, mut now) = (z, z, z, z, z);
        GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u);
        GetSystemTimeAsFileTime(&mut now);
        ft(now).saturating_sub(ft(c)) as f64 / 10_000.0
    }
}

/// A single-line link on the clipboard (http(s) or magnet), if any.
fn clipboard_link(owner: HWND) -> Option<String> {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
    // SAFETY: standard clipboard read; the locked memory is a NUL-terminated
    // UTF-16 string, read only until the NUL (bounded at 8 KiB).
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT as u32) == 0 || OpenClipboard(owner) == 0 {
            return None;
        }
        let h = GetClipboardData(CF_UNICODETEXT as u32);
        let mut out = None;
        if !h.is_null() {
            let p = GlobalLock(h) as *const u16;
            if !p.is_null() {
                let mut n = 0;
                while n < 8192 && *p.add(n) != 0 {
                    n += 1;
                }
                let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
                GlobalUnlock(h);
                let t = s.trim();
                let l = t.to_ascii_lowercase();
                if !t.contains(['\n', '\r', ' '])
                    && (l.starts_with("https://")
                        || l.starts_with("http://")
                        || l.starts_with("magnet:"))
                {
                    out = Some(t.to_string());
                }
            }
        }
        CloseClipboard();
        out
    }
}

// ---- window procedure ------------------------------------------------------------------------

unsafe extern "system" fn wndproc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let Some(a) = app() else {
        // SAFETY: default handling before the app exists.
        return unsafe { DefWindowProcW(h, msg, w, l) };
    };
    match handle(a, h, msg, w, l) {
        Some(r) => r,
        // SAFETY: default handling.
        None => unsafe { DefWindowProcW(h, msg, w, l) },
    }
}

fn handle(a: &'static App, h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> Option<LRESULT> {
    let hw = &a.hw;
    match msg {
        WM_PAINT => {
            // Double-buffered: paint into memory, blit once.
            // SAFETY: standard paint sequence with temporary GDI objects.
            unsafe {
                let mut ps: PAINTSTRUCT = std::mem::zeroed();
                let hdc = BeginPaint(h, &mut ps);
                let mut cr: RECT = std::mem::zeroed();
                GetClientRect(h, &mut cr);
                let mem = CreateCompatibleDC(hdc);
                let bmp = CreateCompatibleBitmap(hdc, cr.right.max(1), cr.bottom.max(1));
                let old = SelectObject(mem, bmp as _);
                a.paint(mem);
                BitBlt(hdc, 0, 0, cr.right, cr.bottom, mem, 0, 0, SRCCOPY);
                SelectObject(mem, old);
                DeleteObject(bmp as _);
                DeleteDC(mem);
                EndPaint(h, &ps);
            }
            if a.args.probe.is_some() && a.probe_t0.get().is_none() {
                // Cold start: process creation to the first finished paint.
                a.probe_t0.set(Some(process_age_ms()));
            }
            Some(0)
        }
        WM_ERASEBKGND => Some(1),
        WM_SIZE => {
            if w == SIZE_MINIMIZED as usize {
                if !matches!(a.st.get(), St::Running | St::Stopping) {
                    rivet_platform::limits::trim_working_set();
                }
            } else {
                a.layout();
            }
            Some(0)
        }
        WM_GETMINMAXINFO => {
            // SAFETY: lparam points at a MINMAXINFO for this message.
            let mm = unsafe { &mut *(l as *mut MINMAXINFO) };
            mm.ptMinTrackSize.x = scale(700, a.dpi.get());
            mm.ptMinTrackSize.y = scale(300, a.dpi.get());
            Some(0)
        }
        WM_DPICHANGED => {
            a.dpi.set(hi(w) as u32);
            a.fonts_for_dpi();
            // SAFETY: lparam is the suggested window rect.
            let r = unsafe { &*(l as *const RECT) };
            unsafe {
                SetWindowPos(
                    h,
                    std::ptr::null_mut(),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER,
                );
            }
            a.layout();
            Some(0)
        }
        WM_SETTINGCHANGE => {
            if a.args.theme.is_none() {
                let dark = theme::system_dark();
                if dark != a.pal.get().dark {
                    a.pal.set(theme::palette(dark));
                    ui::allow_dark_app(dark);
                    a.apply_theme();
                }
            }
            None
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX | WM_CTLCOLORSTATIC => {
            let p = a.pal.get();
            let hdc = w as HDC;
            let ctl = l as HWND;
            let readonly = ctl == hw.layout.get();
            let bg = if msg == WM_CTLCOLORSTATIC && !readonly {
                p.bg
            } else {
                p.surface
            };
            // SAFETY: the DC belongs to the control being painted.
            unsafe {
                SetTextColor(hdc, cref(p.text));
                SetBkColor(hdc, cref(bg));
            }
            Some(ui::brush(bg) as LRESULT)
        }
        WM_DRAWITEM => {
            // SAFETY: lparam points at a DRAWITEMSTRUCT for this message.
            let di = unsafe { &*(l as *const DRAWITEMSTRUCT) };
            a.draw_item(di);
            Some(1)
        }
        WM_TIMER => {
            match w {
                TIMER_TICK => a.tick(),
                TIMER_PLAN => {
                    unsafe { KillTimer(h, TIMER_PLAN) };
                    a.request_plan();
                }
                TIMER_ROUTES => {
                    unsafe { KillTimer(h, TIMER_ROUTES) };
                    a.update_preview();
                    a.update_controls();
                }
                TIMER_PROBE => {
                    unsafe { KillTimer(h, TIMER_PROBE) };
                    a.probe();
                }
                TIMER_SNAPSHOT => {
                    unsafe { KillTimer(h, TIMER_SNAPSHOT) };
                    a.snapshot();
                    if a.args.exit_when_done && a.args.snapshot_when.is_none() {
                        unsafe { PostQuitMessage(0) };
                    }
                }
                _ => {}
            }
            Some(0)
        }
        WM_JOB => {
            loop {
                let e = a.worker.events.lock().unwrap().pop_front();
                let Some(e) = e else { break };
                match e {
                    Event::Planned(g, r) if g == a.generation.get() => match r {
                        Ok(info) => a.on_planned(info),
                        Err(e) => {
                            *a.message.borrow_mut() = (
                                if e.kind == rivet_core::ErrorKind::Cancelled
                                    || e.kind == rivet_core::ErrorKind::Interrupted
                                {
                                    "Lookup cancelled.".into()
                                } else {
                                    e.to_string()
                                },
                                Tone::Warn,
                            );
                            a.st.set(St::PlanFailed);
                            a.exit_code.set(exit_code(e.kind));
                            a.update_controls();
                            if a.args.exit_when_done && a.args.start {
                                a.maybe_snapshot(When::Done);
                                if a.args.snapshot_when != Some(When::Done) {
                                    unsafe { PostQuitMessage(a.exit_code.get()) };
                                } else {
                                    a.snapshot();
                                    unsafe { PostQuitMessage(a.exit_code.get()) };
                                }
                            }
                        }
                    },
                    Event::Finished(g, r) if g == a.generation.get() => a.on_finished(r),
                    _ => {}
                }
            }
            Some(0)
        }
        WM_TREE_SYNC => {
            a.sync_tree_states();
            a.update_preview();
            Some(0)
        }
        WM_DROPFILES => {
            let drop = w as HDROP;
            let mut buf = [0u16; 32768];
            let mut pt = POINT { x: 0, y: 0 };
            // SAFETY: valid HDROP from the message; buffers with their lengths.
            let n = unsafe { DragQueryFileW(drop, 0, buf.as_mut_ptr(), buf.len() as u32) };
            unsafe { DragQueryPoint(drop, &mut pt) };
            unsafe { DragFinish(drop) };
            if n > 0 && !matches!(a.st.get(), St::Running | St::Stopping) {
                let p = ui::from_wide(&buf);
                // A folder dropped on the Source row is the source (install
                // from a folder); anywhere else it's the destination.
                let on_source = pt.y < a.areas.get().dest_label.top;
                if std::path::Path::new(&p).is_dir() && !on_source {
                    a.dest_user_set.set(true);
                    ui::set_text(hw.dest, &p);
                } else {
                    a.suppress.set(true);
                    ui::set_text(hw.source, &p);
                    a.suppress.set(false);
                }
                a.request_plan();
            }
            Some(0)
        }
        WM_HSCROLL => {
            let ctl = l as HWND;
            if let Some(i) = hw.sliders.get().iter().position(|&s| s == ctl) {
                if !a.suppress.get() {
                    let pos = send(ctl, TBM_GETPOS, 0, 0).max(0) as u32;
                    let v = a.scales()[i].value(pos);
                    a.set_limit(i, v);
                }
                return Some(0);
            }
            None
        }
        WM_NOTIFY => {
            // SAFETY: lparam points at an NMHDR (or a larger struct starting with one).
            let nm = unsafe { &*(l as *const NMHDR) };
            if nm.hwndFrom == hw.list.get() {
                match nm.code {
                    LVN_GETDISPINFOW => {
                        // SAFETY: the notification carries an NMLVDISPINFOW.
                        let di = unsafe { &mut *(l as *mut NMLVDISPINFOW) };
                        if di.item.mask & LVIF_TEXT != 0 && di.item.cchTextMax > 0 {
                            let text = {
                                let Ok(ls) = a.list.try_borrow() else {
                                    return Some(0);
                                };
                                let v = ls.items.view();
                                let row = di.item.iItem.max(0) as usize;
                                if row >= ls.rows.len(&v) {
                                    String::new()
                                } else {
                                    let item = ls.rows.item(row);
                                    model::cell(&v, item, Col::from_index(di.item.iSubItem), &|n| {
                                        ls.dest(n)
                                    })
                                }
                            };
                            let wtext: Vec<u16> = text.encode_utf16().collect();
                            let n = wtext.len().min(di.item.cchTextMax as usize - 1);
                            // SAFETY: the control's buffer holds cchTextMax wide chars.
                            unsafe {
                                std::ptr::copy_nonoverlapping(wtext.as_ptr(), di.item.pszText, n);
                                *di.item.pszText.add(n) = 0;
                            }
                        }
                        return Some(0);
                    }
                    LVN_COLUMNCLICK => {
                        // SAFETY: the notification carries an NMLISTVIEW.
                        let lv = unsafe { &*(l as *const NMLISTVIEW) };
                        {
                            let mut ls = a.list.borrow_mut();
                            ls.rows.toggle_sort(Col::from_index(lv.iSubItem));
                            let snapshot = ListState {
                                items: ls.items.clone(),
                                rows: Rows::default(),
                                router: ls.router.clone(),
                                single: ls.single.clone(),
                            };
                            let items = ls.items.clone();
                            let v = items.view();
                            ls.rows.rebuild(&v, &|n| snapshot.dest(n));
                        }
                        a.refresh_list(true);
                        return Some(0);
                    }
                    _ => {}
                }
            }
            if nm.hwndFrom == hw.tree.get() {
                match nm.code {
                    TVN_ITEMEXPANDINGW => {
                        // SAFETY: the notification carries an NMTREEVIEWW.
                        let tv = unsafe { &*(l as *const NMTREEVIEWW) };
                        let node = tv.itemNew.lParam as usize;
                        let first = send(
                            hw.tree.get(),
                            TVM_GETNEXTITEM,
                            TVGN_CHILD as usize,
                            tv.itemNew.hItem,
                        );
                        if first == 0 {
                            a.populate(node, tv.itemNew.hItem);
                        }
                        return Some(0);
                    }
                    NM_CLICK => {
                        let mut ht: TVHITTESTINFO = unsafe { std::mem::zeroed() };
                        // SAFETY: plain cursor and coordinate calls.
                        unsafe {
                            GetCursorPos(&mut ht.pt);
                            ScreenToClient(hw.tree.get(), &mut ht.pt);
                        }
                        let item = send(hw.tree.get(), TVM_HITTEST, 0, &mut ht as *mut _ as isize);
                        if item != 0 && ht.flags & TVHT_ONITEMSTATEICON != 0 {
                            a.tree_toggle(item);
                        }
                        return Some(0);
                    }
                    TVN_KEYDOWN => {
                        // SAFETY: the notification carries an NMTVKEYDOWN.
                        let k = unsafe { &*(l as *const NMTVKEYDOWN) };
                        if k.wVKey == windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_SPACE {
                            let sel = send(hw.tree.get(), TVM_GETNEXTITEM, TVGN_CARET as usize, 0);
                            if sel != 0 {
                                a.tree_toggle(sel);
                            }
                        }
                        return Some(0);
                    }
                    _ => {}
                }
            }
            if nm.code == NM_CUSTOMDRAW && hw.sliders.get().contains(&nm.hwndFrom) {
                // SAFETY: trackbar custom draw carries an NMCUSTOMDRAW.
                let cd = unsafe { &*(l as *const NMCUSTOMDRAW) };
                let p = a.pal.get();
                return Some(match cd.dwDrawStage {
                    CDDS_PREPAINT => CDRF_NOTIFYITEMDRAW as isize,
                    CDDS_ITEMPREPAINT => match cd.dwItemSpec as u32 {
                        TBCD_CHANNEL => {
                            let r = cd.rc;
                            let mid = (r.top + r.bottom) / 2;
                            ui::fill(
                                cd.hdc,
                                &RECT {
                                    top: mid - 2,
                                    bottom: mid + 2,
                                    ..r
                                },
                                p.border,
                            );
                            CDRF_SKIPDEFAULT as isize
                        }
                        TBCD_THUMB => {
                            let r = cd.rc;
                            let focus = unsafe { GetFocus() } == nm.hwndFrom;
                            ui::fill(cd.hdc, &r, if focus { p.accent_hot } else { p.accent });
                            CDRF_SKIPDEFAULT as isize
                        }
                        _ => CDRF_SKIPDEFAULT as isize,
                    },
                    _ => CDRF_DODEFAULT as isize,
                });
            }
            None
        }
        WM_COMMAND => {
            let id = lo(w);
            let code = hi(w) as u32;
            match (id, code) {
                (ID_SOURCE, EN_CHANGE) => {
                    if !a.suppress.get() {
                        *a.note.borrow_mut() = None;
                        a.layout(); // torrent options show/hide
                        unsafe { SetTimer(h, TIMER_PLAN, 600, None) };
                    }
                }
                (ID_DEST, EN_CHANGE) => {
                    if !a.suppress.get() {
                        a.dest_user_set.set(true);
                        unsafe { SetTimer(h, TIMER_PLAN, 800, None) };
                    }
                }
                (ID_PRESET, BN_CLICKED) => a.preset_menu(),
                (i, BN_CLICKED)
                    if (ID_POST_TOGGLE0..ID_POST_TOGGLE0 + POST_TOGGLES as u16).contains(&i) =>
                {
                    let mut on = a.post_on.get();
                    let k = (i - ID_POST_TOGGLE0) as usize;
                    on[k] = !on[k];
                    a.post_on.set(on);
                    invalidate(l as HWND, None);
                }
                (i, EN_CHANGE)
                    if (ID_POST_EDIT0..ID_POST_EDIT0 + POST_EDITS as u16).contains(&i) =>
                {
                    let k = (i - ID_POST_EDIT0) as usize;
                    a.post_text.borrow_mut()[k] = ui::get_text(hw.post_edits.get()[k]);
                }
                (ID_QUEUE, BN_CLICKED) => a.add_to_queue(),
                (ID_QUEUE_CLEAR, BN_CLICKED) => {
                    a.queue
                        .borrow_mut()
                        .retain(|j| j.status == QStatus::Running);
                    a.refresh_queue_view();
                    a.update_controls();
                }
                (ID_ROUTES, EN_CHANGE) => {
                    *a.routes_text.borrow_mut() = ui::get_text(hw.routes.get());
                    if !a.suppress.get() {
                        unsafe { SetTimer(h, TIMER_ROUTES, 300, None) };
                    }
                }
                (ID_FILTER, EN_CHANGE) => {
                    {
                        let mut ls = a.list.borrow_mut();
                        ls.rows.filter = ui::get_text(hw.filter.get());
                        let snapshot = ListState {
                            items: ls.items.clone(),
                            rows: Rows::default(),
                            router: ls.router.clone(),
                            single: ls.single.clone(),
                        };
                        let items = ls.items.clone();
                        let v = items.view();
                        ls.rows.rebuild(&v, &|n| snapshot.dest(n));
                    }
                    a.refresh_list(true);
                }
                (i, CBN_SELCHANGE) if (ID_AUTO0..ID_AUTO0 + 4).contains(&i) => a.commit_auto(),
                (ID_AUTO_CPU..=ID_AUTO_SCHED, EN_KILLFOCUS) => a.commit_auto(),
                (i, EN_KILLFOCUS) if (ID_NUM0..ID_NUM0 + LIMIT_ROWS as u16).contains(&i) => {
                    if !a.suppress.get() {
                        a.commit_num((i - ID_NUM0) as usize);
                    }
                }
                (ID_PROFILE, CBN_SELCHANGE) => {
                    let p = match send(hw.profile, CB_GETCURSEL, 0, 0) {
                        0 => Some(Profile::MaxSpeed),
                        1 => Some(Profile::Balanced),
                        2 => Some(Profile::Quiet),
                        3 => Some(Profile::Background),
                        _ => None,
                    };
                    if let Some(p) = p {
                        let _ = a.limits.set(&p.settings());
                        a.profile.set(Some(p));
                    }
                    a.sync_limits_ui();
                    invalidate(h, None);
                }
                (ID_OVERWRITE, CBN_SELCHANGE) => {
                    if a.plan
                        .borrow()
                        .as_ref()
                        .is_some_and(|p| p.kind == Kind::Torrent)
                    {
                        a.request_plan();
                    }
                }
                (ID_EXTRACT..=ID_SEED, BN_CLICKED) if id != ID_OVERWRITE => {
                    let idx = match id {
                        ID_EXTRACT => 0,
                        ID_KEEP => 1,
                        ID_LINK => 2,
                        ID_DHT => 3,
                        _ => 4,
                    };
                    let mut t = a.toggles.get();
                    t[idx] = !t[idx];
                    a.toggles.set(t);
                    invalidate(l as HWND, None);
                    match idx {
                        0 | 3 => a.request_plan(),
                        2 => a.update_preview(),
                        _ => {}
                    }
                }
                (ID_START, BN_CLICKED) => match a.st.get() {
                    St::Running => a.pause(),
                    _ => a.start(),
                },
                (ID_CANCEL, BN_CLICKED) => a.cancel(),
                (ID_DETAILS, BN_CLICKED) => {
                    a.details_open.set(!a.details_open.get());
                    if a.details_open.get() {
                        a.create_details();
                    }
                    a.resize_window();
                    invalidate(hw.details, None);
                }
                (ID_LIMITS, BN_CLICKED) => {
                    a.limits_open.set(!a.limits_open.get());
                    if a.limits_open.get() {
                        a.create_limits();
                    }
                    a.resize_window();
                    invalidate(hw.limits, None);
                }
                (i, BN_CLICKED) if (ID_TAB0..ID_TAB0 + 5).contains(&i) => {
                    a.tab.set(match i - ID_TAB0 {
                        0 => Tab::Files,
                        1 => Tab::Pick,
                        2 => Tab::Layout,
                        3 => Tab::Queue,
                        _ => Tab::After,
                    });
                    for t in hw.tabs.get() {
                        invalidate(t, None);
                    }
                    a.layout();
                }
                (ID_SRC_BROWSE, BN_CLICKED) => {
                    if let Some(p) = crate::dialogs::open_file(h) {
                        a.suppress.set(true);
                        ui::set_text(hw.source, &p.display().to_string());
                        a.suppress.set(false);
                        a.request_plan();
                    }
                }
                (ID_DEST_BROWSE, BN_CLICKED) => {
                    if let Some(p) = crate::dialogs::pick_folder(h) {
                        a.dest_user_set.set(true);
                        a.suppress.set(true);
                        ui::set_text(hw.dest, &p.display().to_string());
                        a.suppress.set(false);
                        a.request_plan();
                    }
                }
                (ID_EXPORT, BN_CLICKED) => a.export_csv(),
                (ID_OPEN, BN_CLICKED) => a.open_folder(),
                _ => return None,
            }
            Some(0)
        }
        WM_CLOSE => {
            if matches!(a.st.get(), St::Running | St::Stopping) {
                // Keep partial data and close once the job has stopped.
                a.close_pending.set(true);
                a.pause();
                return Some(0);
            }
            None
        }
        WM_DESTROY => {
            // SAFETY: plain call.
            unsafe { PostQuitMessage(a.exit_code.get()) };
            Some(0)
        }
        _ => None,
    }
}
