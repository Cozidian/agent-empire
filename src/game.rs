//! The game: galaxy model, camera, input and the main loop.
//!
//! Folders are planets, their parent folders are star systems, and agents are
//! ships in orbit around the folder they work in.

use crate::client::{Client, Cmd, Msg};
use crate::draw;
use crate::gfx::*;
use crate::role::Role;
use crate::structure::{Built, KINDS, Kind};
use crate::proto::{AgentView, Ask, Mission, Outcome, Overlap, Pulse, RefitState, Report, ScreenView, ShipSpec, War};
use crate::survey;
use crate::sound::{Cue, Sound};
use crate::screenshots::{self, Attachment};
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, KeyCode,
    KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, MouseButton, MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::{cursor, execute, style, terminal};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::f32::consts::TAU;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

/// Re-ping a blocked agent this often (seconds).
/// Re-announce a still-blocked agent this often.
const NAG: f32 = 120.0;
/// A turn shorter than this finishing is not worth a sound.
const SHORT_TURN: f32 = 6.0;
const FPS: u64 = 30;
/// Resource files listed in a project's workspace before the rest fold into one row.
const RESOURCE_ROWS: usize = 8;
const DIM_LOG: V3 = v3(0.5, 0.55, 0.65);
/// How many situation log entries are kept.
const LOG_KEEP: usize = 500;

/// What a situation log entry is about, for filtering.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Ev {
    Alert,
    Mission,
    Agent,
    Trade,
    Prestige,
    World,
    Error,
}

impl Ev {
    pub const ALL: [Ev; 7] = [Ev::Alert, Ev::Mission, Ev::Agent, Ev::Trade, Ev::Prestige, Ev::World, Ev::Error];

    pub fn label(self) -> &'static str {
        match self {
            Ev::Alert => "alerts",
            Ev::Mission => "missions",
            Ev::Agent => "agents",
            Ev::Trade => "trade",
            Ev::Prestige => "prestige",
            Ev::World => "worlds",
            Ev::Error => "errors",
        }
    }
}

/// One situation log entry, with what it's about.
pub struct LogEntry {
    pub id: u64,
    pub at: i64,
    pub clock: String,
    pub msg: String,
    pub col: V3,
    pub kind: Ev,
    pub world: Option<String>,
    pub agent: Option<u32>,
}

impl LogEntry {
    fn on(&mut self, world: &str) -> &mut Self {
        self.world = Some(world.to_string());
        self
    }

    fn by(&mut self, agent: impl Into<Option<u32>>) -> &mut Self {
        self.agent = agent.into();
        self
    }
}

/// The situation log view's filter: one kind of entry, one world (and its stations), some text.
#[derive(Default)]
pub struct SitFilter {
    pub kind: Option<Ev>,
    pub world: Option<String>,
    pub query: String,
}
/// Default names for new stations (they become branch names).
/// Radius of a system's first planetary orbit, and the gap between orbits.
const ORBIT0: f32 = 70.0;
const ORBIT_STEP: f32 = 42.0;

// ─────────────────────────────── model ─────────────────────────────────

/// Declaration order is attention order.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Status {
    Blocked,
    Done,
    Working,
    Booting,
    Idle,
    Exited,
}

impl Status {
    fn parse(s: &str) -> Self {
        match s {
            "blocked" => Self::Blocked,
            "done" => Self::Done,
            "working" => Self::Working,
            "booting" => Self::Booting,
            "exited" => Self::Exited,
            _ => Self::Idle,
        }
    }
    pub fn color(self) -> V3 {
        match self {
            Self::Blocked => v3(1.0, 0.25, 0.15),
            Self::Done => v3(0.3, 1.0, 0.5),
            Self::Working => v3(0.2, 0.85, 1.0),
            Self::Booting => v3(1.0, 0.75, 0.3),
            Self::Idle => v3(0.42, 0.5, 0.68),
            Self::Exited => v3(0.35, 0.35, 0.38),
        }
    }
    pub fn glyph(self, t: f32) -> char {
        match self {
            Self::Blocked => '▲',
            Self::Done => '✔',
            Self::Working => ['◐', '◓', '◑', '◒'][(t * 6.0) as usize % 4],
            Self::Booting => '✦',
            Self::Idle => '○',
            Self::Exited => '✝',
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Blocked => "AWAITING ORDERS",
            Self::Done => "READY TO CHECK",
            Self::Working => "WORKING",
            Self::Booting => "LAUNCHING",
            Self::Idle => "STANDING BY",
            Self::Exited => "LOST",
        }
    }
    pub fn needs_you(self) -> bool {
        matches!(self, Self::Blocked | Self::Done)
    }
}

pub fn kind_color(k: &str) -> V3 {
    match k {
        "claude" => v3(1.0, 0.58, 0.32),
        "codex" => v3(0.78, 0.88, 1.0),
        "grok" => v3(0.82, 0.5, 1.0),
        "opencode" => v3(0.45, 0.95, 0.6),
        "gemini" => v3(0.45, 0.65, 1.0),
        "shell" => v3(0.6, 0.62, 0.66),
        _ => hsv(rnd(k.bytes().fold(7u32, |h, b| h.wrapping_mul(31) ^ b as u32)), 0.55, 1.0),
    }
}

pub struct Agent {
    pub id: u32,
    pub kind: String,
    pub cwd: String,
    pub title: String,
    pub status: Status,
    pub since: f32,
    pub born: f32,
    pub dying: Option<f32>,
    pub seed: f32,
    pub last_ping: f32,
    /// When it last started working.
    pub busy_at: f32,
    pub turns: u32,
    /// Looping or erroring, as far as Advisor (or the repeat check) can tell; only while it is Working.
    pub pulse: Option<Pulse>,
    pub report: Report,
    pub ask: Option<Ask>,
    pub war: Vec<War>,
    /// Working ships on its world doing what looks like the same job.
    pub overlap: Vec<Overlap>,
    pub role: Role,
    /// The design it was launched from, by name ("" for none).
    pub design: String,
    /// Its own orders and skills as it's running now.
    pub spec: ShipSpec,
    /// A refit ordered for it (pending until the daemon relaunches it), and how it went.
    pub refit: Option<RefitState>,
    pub wpos: (f32, f32),
    /// In front of its planet (drawn after it).
    pub front: bool,
    /// The command a terminal session runs instead of the shell: an editor on a file.
    pub run: Vec<String>,
    /// How its last finished turn looked, when Advisor (or the keyword scan) could tell.
    pub outcome: Option<Outcome>,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Sel {
    GitHub,
    Research,
    Sys(String),
    Sector(u64, String),
    Planet(String),
    Agent(u32),
}

pub struct Planet {
    pub key: String,
    pub name: String,
    pub agents: Vec<usize>,
    pub terrain: u8,
    pub seed: f32,
    pub wpos: (f32, f32),
    pub r: f32,
    /// A station (git worktree) orbits this planet instead of a star.
    pub host: Option<usize>,
    pub moons: Vec<usize>,
    /// Development from prestige: 0 outpost, 1 colony, 2 city world, 3 ecumenopolis.
    pub level: u8,
    /// No agents here now: a world from the empire's history.
    pub dormant: bool,
    /// 0 (lively) … 1 (forgotten, lost in the nebula), from how long it's been left alone.
    pub fog: f32,
    /// Unix time of the last sign of life (agents or commits).
    pub last_seen: u64,
}

pub struct System {
    pub key: String,
    pub name: String,
    pub wpos: (f32, f32),
    pub planets: Vec<usize>,
    pub orbits: Vec<f32>,
    pub star: V3,
}

pub struct World {
    pub systems: Vec<System>,
    pub planets: Vec<Planet>,
    pub lanes: Vec<(usize, usize)>,
    /// The GitHub trade station, when any world has a GitHub remote.
    pub station: Option<(f32, f32)>,
}

pub fn research_pos(w: &World) -> (f32, f32) {
    if w.systems.is_empty() { return (0.0, -55.0); }
    let x = w.systems.iter().map(|s| s.wpos.0 - s.orbits.last().copied().unwrap_or(0.0)).fold(f32::MAX, f32::min) - 90.0;
    let y = w.systems.iter().map(|s| s.wpos.1).sum::<f32>() / w.systems.len() as f32;
    (x, y)
}

impl World {
    pub fn planet(&self, key: &str) -> Option<&Planet> {
        self.planets.iter().find(|p| p.key == key)
    }
    pub fn system_of(&self, planet: usize) -> Option<&System> {
        let p = self.planets[planet].host.unwrap_or(planet);
        self.systems.iter().find(|s| s.planets.contains(&p))
    }
}

pub struct Cam {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub tx: f32,
    pub ty: f32,
    pub tz: f32,
}

/// A one-line text editor.
#[derive(Default, Clone)]
pub struct Line {
    pub s: String,
    pub cur: usize,
}

impl Line {
    /// Paste keeping line breaks, for text that can span lines.
    pub(crate) fn paste_lines(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n").replace('\t', "    ");
        let clean: String = text.chars().filter(|&c| c == '\n' || !c.is_control()).collect();
        let byte = self.byte(self.cur);
        self.s.insert_str(byte, &clean);
        self.cur += clean.chars().count();
    }

    /// Move to the line above or below, keeping the column; false if there isn't one.
    fn vertical(&mut self, up: bool) -> bool {
        let chars: Vec<char> = self.s.chars().collect();
        let start = |i: usize| chars[..i].iter().rposition(|&c| c == '\n').map_or(0, |p| p + 1);
        let end = |i: usize| chars[i..].iter().position(|&c| c == '\n').map_or(chars.len(), |p| i + p);
        let here = start(self.cur);
        let col = self.cur - here;
        let to = if up {
            if here == 0 {
                return false;
            }
            start(here - 1)
        } else {
            let e = end(self.cur);
            if e == chars.len() {
                return false;
            }
            e + 1
        };
        self.cur = (to + col).min(end(to));
        true
    }

    fn byte(&self, i: usize) -> usize {
        self.s.char_indices().nth(i).map_or(self.s.len(), |(b, _)| b)
    }
    fn len(&self) -> usize {
        self.s.chars().count()
    }
    pub(crate) fn set(&mut self, s: String) {
        self.cur = s.chars().count();
        self.s = s;
    }
    /// Returns true if the text changed.
    pub(crate) fn key(&mut self, k: &KeyEvent) -> bool {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Char('u') if ctrl => {
                self.set(String::new());
                true
            }
            KeyCode::Char('w') | KeyCode::Backspace if ctrl || (k.code == KeyCode::Backspace && k.modifiers.contains(KeyModifiers::ALT)) => {
                let head: String = self.s.chars().take(self.cur).collect();
                let trimmed = head.trim_end_matches('/');
                let cut = trimmed.rfind('/').map_or(0, |i| i + 1);
                let tail: String = self.s.chars().skip(self.cur).collect();
                self.set(head[..cut].to_string());
                let cur = self.cur;
                self.s.push_str(&tail);
                self.cur = cur;
                true
            }
            KeyCode::Char('a') if ctrl => {
                self.cur = 0;
                false
            }
            KeyCode::Char('e') if ctrl => {
                self.cur = self.len();
                false
            }
            KeyCode::Char(c) if !ctrl => {
                let b = self.byte(self.cur);
                self.s.insert(b, c);
                self.cur += 1;
                true
            }
            KeyCode::Backspace if self.cur > 0 => {
                self.cur -= 1;
                let b = self.byte(self.cur);
                self.s.remove(b);
                true
            }
            KeyCode::Delete if self.cur < self.len() => {
                let b = self.byte(self.cur);
                self.s.remove(b);
                true
            }
            KeyCode::Left => {
                self.cur = self.cur.saturating_sub(1);
                false
            }
            KeyCode::Right => {
                self.cur = (self.cur + 1).min(self.len());
                false
            }
            KeyCode::Home => {
                self.cur = 0;
                false
            }
            KeyCode::End => {
                self.cur = self.len();
                false
            }
            _ => false,
        }
    }
}

pub struct Colonize {
    pub path: Line,
    pub kind: usize,
    pub comps: Vec<String>,
    pub comp_i: usize,
    /// The path doesn't exist yet and the player has been asked to confirm.
    pub mkdir: bool,
}

/// A landed view of a world's AI buildings. Files are read only when selected.
#[derive(Clone)]
pub struct PlanetView {
    pub key: String,
    pub built: Vec<Built>,
    pub sel: usize,
    pub file: usize,
    /// Buildings, files, or the file preview.
    pub focus: usize,
    pub scroll: usize,
    pub preview: String,
}

impl PlanetView {
    fn new(key: String) -> Self {
        let built = crate::structure::survey(&key);
        let mut v = Self { key, built, sel: 0, file: 0, focus: 0, scroll: 0, preview: String::new() };
        v.read();
        v
    }

    pub fn building(&self) -> Option<&Built> { self.built.iter().find(|b| b.kind == KINDS[self.sel]) }
    pub fn files(&self) -> &[String] { self.building().map_or(&[], |b| b.files.as_slice()) }
    pub fn path(&self) -> Option<String> {
        self.files().get(self.file).map(|f| if KINDS[self.sel] == Kind::Academy { format!("{f}/SKILL.md") } else { f.clone() })
    }

    /// Look again (files may have been written, renamed or removed), keeping the selection.
    fn refresh(&mut self) {
        let path = self.files().get(self.file).cloned();
        self.built = crate::structure::survey(&self.key);
        self.file = path.and_then(|p| self.files().iter().position(|f| f == &p)).unwrap_or(0);
        self.read();
    }

    /// Look again and select `file` (relative to the world), when it's of the building on show.
    fn show(&mut self, file: &str) {
        self.built = crate::structure::survey(&self.key);
        let n = self.files().len();
        self.file = (0..n).find(|&i| { self.file = i; self.path().as_deref() == Some(file) }).unwrap_or(0);
        self.focus = self.focus.max(1);
        self.read();
    }

    fn read(&mut self) {
        use std::io::Read;
        self.scroll = 0;
        self.preview = match self.path() {
            None => "This plot is empty. Enter lays a first draft to write yourself; B briefs a ship to build it.".into(),
            Some(p) => {
                let read = || -> io::Result<String> {
                    let p = Path::new(&self.key).join(p);
                    if !std::fs::metadata(&p)?.is_file() { return Err(io::Error::other("not a regular file")); }
                    let f = std::fs::File::open(p)?;
                    let mut bytes = Vec::new();
                    f.take(65_537).read_to_end(&mut bytes)?;
                    let truncated = bytes.len() > 65_536;
                    bytes.truncate(65_536);
                    let mut text: String = String::from_utf8_lossy(&bytes).chars().filter(|c| !c.is_control() || *c == '\n' || *c == '\t').collect();
                    text = text.replace('\t', "    ");
                    if truncated { text.push_str("\n[Preview limited to 64 KiB]"); }
                    if text.is_empty() { text = "[Empty file]".into(); }
                    Ok(text)
                };
                read().unwrap_or_else(|e| format!("Cannot read this file: {e}. Press R to refresh."))
            }
        };
    }

    pub fn lines(&self, width: usize) -> Vec<String> {
        let mut out = Vec::new();
        for line in self.preview.lines() {
            let chars: Vec<char> = line.chars().collect();
            if chars.is_empty() { out.push(String::new()); }
            for part in chars.chunks(width.max(1)) { out.push(part.iter().collect()); }
        }
        out
    }
}

#[derive(Default, Debug, PartialEq)]
pub struct SectorStats {
    pub worlds: usize, pub ships: usize, pub working: usize, pub blocked: usize, pub finished: usize,
    pub missions: usize, pub queued: usize, pub anomalies: usize,
}

impl SectorStats {
    pub fn activity(&self) -> String { format!("{} ships · {} working · {} waiting · {} finished", self.ships, self.working, self.blocked, self.finished) }
    pub fn work(&self) -> String { format!("{} missions under way · {} queued · {} anomalies", self.missions, self.queued, self.anomalies) }
}

pub enum Mode {
    Galaxy,
    Research,
    Workspace { key: String, sel: usize },
    Root(Line),
    Folders { sel: usize },
    /// On a world's surface, browsing its buildings and their files.
    Planet(PlanetView),
    Commander,
    Anomalies { id: u64, typing: bool },
    Trade { sel: usize },
    /// Its terminal, full screen.
    Comms(u32),
    Colonize(Colonize),
    Deploy { planet: String, kind: usize },
    Confirm { id: u32 },
    /// A ship's card: what it's doing, and what you can do with it.
    Ship { id: u32, sel: usize },
    /// What a world needs, as a menu of quick actions.
    Actions { planet: String, sel: usize },
    /// A world's structures (its AI resources): what stands, and what can be built.
    Build { planet: String, sel: usize },
    /// A world's missions (its stations' too), grouped by `App::log_sort`; `open` ones show in full.
    Log { world: String, sel: usize, open: HashSet<u32>, from_home: Option<u32> },
    /// A short task for the planet's next available agent or a new ship.
    Brief { planet: String, text: Line, kind: usize, launch: bool, attachments: Vec<Attachment>, sending: bool },
    /// The situation log in full: filter it, read an entry's details. `id` is the selected entry
    /// (it stays put as news arrives); `typing` edits the search.
    Situation { id: u64, typing: bool },
    Help,
}

/// The ships on a world a mission can be given to, in the composer's order.
pub fn brief_ships(agents: &[Agent], planet: &str) -> Vec<u32> {
    let mut v: Vec<u32> = agents.iter().filter(|a| a.cwd == planet && a.kind != "shell" && a.dying.is_none() && a.status != Status::Exited).map(|a| a.id).collect();
    v.sort();
    v
}

/// How the mission log is grouped.
#[derive(Clone, Copy, PartialEq)]
pub enum LogSort {
    Fleet,
    Status,
    Planet,
}

pub struct TradeRow {
    pub path: String,
    pub pr: Option<survey::Pr>,
}

/// A world's open pull requests and the ones needing its owner.
#[derive(Debug, PartialEq)]
pub struct PrSignal { pub total: usize, pub reviews: usize, pub failed: usize, pub stale: bool }
impl PrSignal {
    pub fn label(&self) -> String {
        if self.total == 0 { return "◇ PR ?".into(); }
        format!("◇ PR {}{}", self.total, if self.stale { " ?" } else if self.failed > 0 { " !" } else if self.reviews > 0 { " ↗" } else { "" })
    }
    pub fn color(&self) -> V3 {
        if self.stale { v3(0.55, 0.62, 0.7) } else if self.failed > 0 { v3(1.0, 0.45, 0.4) }
        else if self.reviews > 0 { v3(1.0, 0.78, 0.4) } else { v3(0.55, 0.75, 0.9) }
    }
}

/// A ready-to-send mission for a pull request: review someone else's, fix or finish your own.
pub fn pr_brief(pr: &survey::Pr, mine: bool) -> String {
    let (n, title) = (pr.number, &pr.title);
    // agents may be at work in this checkout, so nobody switches its branch
    if !mine {
        format!("Review PR #{n} \"{title}\" by @{}. Read it with `gh pr view {n}` and `gh pr diff {n}` (don't switch this checkout's branch; use a temporary git worktree if you need to run it). Then give me a review: what it does, bugs and risks, and suggestions, most important first. Don't post anything to GitHub until I say so.", pr.author)
    } else if pr.ci == "fail" {
        format!("Fix the failing checks on my PR #{n} \"{title}\". Find out why with `gh pr checks {n}` and `gh run view --log-failed`, fix it in a temporary git worktree on the PR's branch (don't switch this checkout's branch), and push the fix to the PR.")
    } else {
        format!("Address the review feedback on my PR #{n} \"{title}\". Read it with `gh pr view {n} --comments`, make the changes in a temporary git worktree on the PR's branch (don't switch this checkout's branch), and push them to the PR. Tell me what you changed and anything you disagreed with.")
    }
}

/// Which pull requests the GitHub station lists.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum TradeView {
    All,
    Review,
    Mine,
}

impl TradeView {
    pub fn next(self) -> Self {
        match self {
            Self::All => Self::Review,
            Self::Review => Self::Mine,
            Self::Mine => Self::All,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "all open PRs",
            Self::Review => "waiting on your review",
            Self::Mine => "your PRs",
        }
    }
}

impl LogSort {
    pub fn next(self) -> Self {
        match self {
            Self::Status => Self::Planet,
            Self::Planet => Self::Fleet,
            Self::Fleet => Self::Status,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Planet => "world",
            Self::Fleet => "fleet",
        }
    }
}

pub enum Fx {
    Ring { x: f32, y: f32, t0: f32, col: V3, speed: f32, dur: f32 },
    Spark { x: f32, y: f32, vx: f32, vy: f32, t0: f32, life: f32, col: V3 },
}

pub struct App {
    pub research: crate::research::View,
    pub workspace: crate::workspace::Config,
    pub projects: Vec<String>,
    pub outputs: HashMap<u32, String>,
    pub discovering: Option<std::sync::mpsc::Receiver<Vec<String>>>,
    workspace_return: Option<String>,
    pub agents: Vec<Agent>,
    pub online: bool,
    pub err: String,
    pub loaded: bool,
    pub sel: Option<Sel>,
    seq: u64,
    pub cam: Cam,
    pub fitted: bool,
    pub sys_pos: HashMap<String, (f32, f32)>,
    pub fx: Vec<Fx>,
    pub log: VecDeque<LogEntry>,
    /// What the situation log view shows.
    pub sit: SitFilter,
    pub sectors: crate::sector::Book,
    pub sector_focus: Option<u64>,
    pub anomalies: crate::anomaly::Book,
    /// Fills in report severities in the background when Advisor is on.
    pub severity: crate::severity::Scorer,
    pub anomaly_filter: crate::anomaly::Filter,
    pub anomaly_detail: usize,
    pub anomaly_error: String,
    anomaly_path: Option<PathBuf>,
    anomaly_return: Option<u64>,
    pub toast: Option<(String, f32)>,
    pub mode: Mode,
    planet_return: Option<PlanetView>,
    /// The editor session opened from a world's resources, while you're writing in it.
    editor: Option<u32>,
    /// Worlds whose structures were just written, for the survey to look at again now.
    pub rescan: Vec<String>,
    pub commander: String,
    pub commander_detail: usize,
    commander_return: bool,
    pub kinds: Vec<String>,
    /// Advisor's suggestion for the mission being written (off unless enabled).
    pub route: crate::route::Route,
    pub screen: Option<(u32, ScreenView)>,
    pub panel: bool,
    pub bg: Vec<V3>,
    pub bg_key: (usize, usize, i32),
    /// When the comms window was opened.
    pub comms_at: Instant,
    /// Lines scrolled back in the comms window (0 = live).
    pub scroll: usize,
    /// Outliner rows wheeled past, and the selection it was wheeled at (it follows the selection once that moves).
    pub out_off: usize,
    pub out_pin: Option<Sel>,
    /// Situation log entries wheeled past in the side panel (0 = newest at the top).
    pub log_off: usize,
    pub missions: Vec<Mission>,
    briefing: crate::briefing::Briefing,
    pub log_sort: LogSort,
    pub trade_view: TradeView,
    pub trade_world: Option<String>,
    trade_return: Option<String>,
    pub prestige: Prestige,
    /// Worlds that just levelled up, waiting for their fanfare on the map.
    pub fanfares: Vec<String>,
    /// Every world ever colonized, and when it last had agents.
    pub history: HashMap<String, u64>,
    history_saved: Instant,
    /// Folder and usage stats from the survey thread.
    pub survey: survey::Snapshot,
    /// Text selection in the comms window.
    pub pick: Option<Pick>,
    /// Last click in comms: (cell, when, clicks in a row) for double/triple click.
    click: ((i32, i32), Instant, u8),
}

/// A selection in the comms window, in terminal cells (row, col). `a` is where
/// the drag started; the selection runs between `a` and `b` in reading order.
#[derive(Clone, Copy, Debug)]
pub struct Pick {
    pub a: (i32, i32),
    pub b: (i32, i32),
}

impl Pick {
    /// (start, end) in reading order, both inclusive.
    pub fn span(&self) -> ((i32, i32), (i32, i32)) {
        if self.a <= self.b { (self.a, self.b) } else { (self.b, self.a) }
    }

    pub fn has(&self, r: i32, c: i32) -> bool {
        let (s, e) = self.span();
        (r, c) >= s && (r, c) <= e
    }
}

// ───────────────────────────── paths & names ───────────────────────────

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/".into())
}

pub fn tilde(p: &str) -> String {
    let h = home();
    let h = h.to_string_lossy();
    match p.strip_prefix(h.as_ref()) {
        Some("") => "~".into(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => p.into(),
    }
}

pub(crate) fn expand(p: &str) -> PathBuf {
    match p.strip_prefix('~') {
        Some(rest) => home().join(rest.trim_start_matches('/')),
        None => PathBuf::from(p),
    }
}

pub fn base_name(p: &str) -> String {
    if Path::new(p) == home() {
        return "~".into();
    }
    Path::new(p).file_name().map_or_else(|| p.to_string(), |n| n.to_string_lossy().into_owned())
}

fn parent(p: &str) -> String {
    Path::new(p).parent().map_or_else(|| "/".into(), |x| x.to_string_lossy().into_owned())
}

fn hash(s: &str) -> u32 {
    s.bytes().fold(2_166_136_261u32, |h, b| (h ^ b as u32).wrapping_mul(16_777_619))
}

/// Strip spinners and status glyphs agents put in front of their titles.
fn clean_title(t: &str) -> String {
    t.trim_start_matches(|c: char| !c.is_alphanumeric()).trim().to_string()
}

pub fn clock() -> String {
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
    }
}

/// Agent CLIs installed on this machine (plus a plain shell).
fn detect_kinds() -> Vec<String> {
    const SPECIES: [&str; 3] = ["claude", "codex", "grok"];
    let path = std::env::var_os("PATH").unwrap_or_default();
    let has = |bin: &str| std::env::split_paths(&path).any(|d| d.join(bin).is_file());
    let v: Vec<String> = SPECIES.iter().filter(|b| has(b)).map(|k| k.to_string()).collect();
    if v.is_empty() { SPECIES.map(String::from).to_vec() } else { v }
}

/// Directory completions for a typed path.
fn complete(input: &str) -> Vec<String> {
    let (dir, prefix) = match input.rfind('/') {
        Some(i) => (&input[..=i], &input[i + 1..]),
        None => ("", input),
    };
    let base = if dir.is_empty() { PathBuf::from(".") } else { expand(dir) };
    let Ok(rd) = std::fs::read_dir(base) else { return Vec::new() };
    let mut v: Vec<_> = rd
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| prefix.starts_with('.') || !n.starts_with('.'))
        .filter_map(|n| fuzzy_score(prefix, &n).map(|score| (score, n.to_lowercase(), n)))
        .collect();
    v.sort();
    v.into_iter().map(|(_, _, n)| format!("{dir}{n}/")).collect()
}

/// Exact names, prefixes, substrings, then ordered letters with the fewest gaps.
fn fuzzy_score(query: &str, name: &str) -> Option<(u8, usize, usize)> {
    let (q, n) = (query.to_lowercase(), name.to_lowercase());
    if q == n { return Some((0, 0, 0)); }
    if n.starts_with(&q) { return Some((1, 0, 0)); }
    if let Some(i) = n.find(&q) { return Some((2, 0, n[..i].chars().count())); }
    let (q, n): (Vec<_>, Vec<_>) = (q.chars().collect(), n.chars().collect());
    let mut best = None;
    for start in 0..n.len() {
        if n[start] != q[0] { continue; }
        let mut at = 1;
        for end in start + 1..n.len() {
            if n[end] == q[at] { at += 1; }
            if at == q.len() {
                let score = (3, end - start + 1 - q.len(), start);
                best = Some(best.map_or(score, |b| std::cmp::min(b, score)));
                break;
            }
        }
    }
    best
}

// ─────────────────────────────── layout ────────────────────────────────

/// Screen layout: the galaxy viewport (pixels) and the outliner panel (cells).
pub struct Lay {
    pub cols: i32,
    pub rows: i32,
    pub pw: i32,
    pub vw: f32,
    pub vh: f32,
    pub vy0: f32,
}

impl Lay {
    pub fn new(fb: &Fb, panel: bool) -> Self {
        let (cols, rows) = (fb.cols as i32, fb.rows as i32);
        let pw = if panel && cols >= 90 { (cols as f32 * 0.32).clamp(36.0, 52.0) as i32 } else { 0 };
        Self { cols, rows, pw, vw: ((cols - pw) * 2) as f32, vh: ((rows - 2) * 4) as f32, vy0: 4.0 }
    }
    pub fn to_screen(&self, c: &Cam, (x, y): (f32, f32)) -> (f32, f32) {
        ((x - c.x) * c.z + self.vw * 0.5, (y - c.y) * c.z + self.vy0 + self.vh * 0.5)
    }
    pub fn to_world(&self, c: &Cam, (sx, sy): (f32, f32)) -> (f32, f32) {
        ((sx - self.vw * 0.5) / c.z + c.x, (sy - self.vy0 - self.vh * 0.5) / c.z + c.y)
    }
}

// ──────────────────────────────── app ──────────────────────────────────

impl App {
    pub fn pr_signal(&self, p: &Planet) -> Option<PrSignal> {
        if p.host.is_some() { return None; }
        let s = self.survey.worlds.get(&p.key).filter(|s| s.github)?;
        let total = s.prs.iter().chain(&s.others).map(|p| p.number).collect::<HashSet<_>>().len();
        let stale = s.prs_error.is_some() || s.prs_checked.is_none_or(|at| survey::now() - at > 450);
        if total == 0 && !stale { return None; }
        Some(PrSignal { total, reviews: s.others.iter().filter(|p| p.asks_you && !p.draft).count(), failed: s.prs.iter().filter(|p| p.ci == "fail").count(), stale })
    }

    pub fn trade_visible_rows(&self, w: &World) -> Vec<TradeRow> {
        self.trade_rows(w).into_iter().filter(|r| self.trade_world.as_ref().is_none_or(|p| &r.path == p)).collect()
    }

    fn open_prs(&mut self, key: &str, t: f32) {
        let key = self.moon_host(key).unwrap_or_else(|| key.into());
        if !self.survey.worlds.get(&key).is_some_and(|s| s.github) { self.toast("No GitHub repository found for this planet", t); return; }
        self.trade_return = if let Mode::Workspace { key, .. } = &self.mode { Some(key.clone()) } else { None };
        self.trade_world = Some(key); self.trade_view = TradeView::All;
        self.mode = Mode::Trade { sel: 0 };
    }

    fn open_station(&mut self) {
        self.trade_world = None; self.trade_return = None; self.mode = Mode::Trade { sel: 0 };
    }

    /// Projects currently in this galaxy; worktrees share their host's PRs.
    pub fn trade_rows(&self, w: &World) -> Vec<TradeRow> {
        let mut projects: Vec<_> = w.planets.iter().filter(|p| p.host.is_none())
            .filter_map(|p| self.survey.worlds.get(&p.key).filter(|s| s.github).map(|s| (&p.key, s))).collect();
        projects.sort_by_key(|(key, s)| (!s.prs.iter().any(|p| p.ci == "fail"), !s.others.iter().any(|p| p.asks_you), *key));
        let mut rows = Vec::new();
        for (path, s) in projects {
            rows.push(TradeRow { path: path.clone(), pr: None });
            let mut prs: Vec<survey::Pr> = match self.trade_view {
                TradeView::All => s.prs.iter().chain(&s.others).cloned().collect(),
                TradeView::Review => s.others.iter().filter(|p| p.asks_you).cloned().collect(),
                TradeView::Mine => s.prs.clone(),
            };
            // yours, then reviews asked of you, then the rest; failing checks first in each
            let mine = |p: &survey::Pr| s.prs.iter().any(|m| m.number == p.number);
            prs.sort_by_key(|p| (if mine(p) { 0 } else if p.asks_you { 1 } else { 2 }, match p.ci { "fail" => 0, "pending" => 1, "pass" => 2, _ => 3 }, p.number));
            let mut seen = HashSet::new(); prs.retain(|p| seen.insert(p.number));
            rows.extend(prs.into_iter().map(|pr| TradeRow { path: path.clone(), pr: Some(pr) }));
        }
        rows
    }

    /// Open the mission composer for a station row: a fitting brief for a PR, a blank one for a project.
    fn trade_mission(&mut self, w: &World, index: usize) {
        let Some(row) = self.trade_visible_rows(w).into_iter().nth(index) else { return };
        let mine = row.pr.as_ref().is_some_and(|pr| self.survey.worlds.get(&row.path).is_some_and(|s| s.prs.iter().any(|m| m.number == pr.number)));
        let mut text = Line::default();
        if let Some(pr) = &row.pr {
            text.set(pr_brief(pr, mine));
        }
        // queue it if someone's there to take it, otherwise send a ship
        let crewed = self.has_agent(&row.path);
        self.mode = Mode::Brief { planet: row.path, text, kind: 0, launch: !crewed, attachments: Vec::new(), sending: false };
    }

    fn open_trade_row(&mut self, w: &World, index: usize, client: &Client, t: f32) {
        if let Some(row) = self.trade_visible_rows(w).get(index) {
            if let Some(pr) = &row.pr {
                client.open_pr(row.path.clone(), pr.number);
                self.toast(format!("opening PR #{} in browser", pr.number), t);
            } else {
                self.sel = Some(Sel::Planet(row.path.clone()));
                self.mode = Mode::Galaxy;
                self.glide_to_sel(w);
            }
        }
    }

    fn new() -> Self {
        Self {
            research: Default::default(),
            workspace: Default::default(), projects: vec![], outputs: HashMap::new(), discovering: None, workspace_return: None,
            agents: Vec::new(),
            online: false,
            err: String::new(),
            loaded: false,
            sel: None,
            seq: 0,
            cam: Cam { x: 0.0, y: 0.0, z: 1.0, tx: 0.0, ty: 0.0, tz: 1.0 },
            fitted: false,
            sys_pos: HashMap::new(),
            fx: Vec::new(),
            log: VecDeque::new(),
            sit: SitFilter::default(),
            sectors: Default::default(),
            sector_focus: None,
            anomalies: Default::default(),
            severity: crate::severity::Scorer::new(),
            anomaly_filter: Default::default(),
            anomaly_detail: 0,
            anomaly_error: String::new(),
            anomaly_path: if cfg!(test) { None } else { Some(crate::anomaly::path()) },
            anomaly_return: None,
            toast: None,
            mode: Mode::Galaxy,
            commander: String::new(),
            commander_detail: 0,
            commander_return: false,
            planet_return: None,
            editor: None,
            rescan: Vec::new(),
            kinds: detect_kinds(),
            route: crate::route::Route::new(),
            screen: None,
            panel: true,
            bg: Vec::new(),
            bg_key: (0, 0, 0),
            comms_at: Instant::now(),
            scroll: 0,
            out_off: 0,
            out_pin: None,
            log_off: 0,
            log_sort: LogSort::Status,
            trade_view: TradeView::All,
            trade_world: None, trade_return: None,
            pick: None,
            survey: survey::Snapshot::default(),
            missions: Vec::new(),
            briefing: Default::default(),
            prestige: if cfg!(test) { Default::default() } else { std::fs::read_to_string(prestige_file()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default() },
            fanfares: Vec::new(),
            history: if cfg!(test) { Default::default() } else { std::fs::read_to_string(history_file()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default() },
            history_saved: Instant::now(),
            click: ((-1, -1), Instant::now(), 0),
        }
    }

    /// What the world at `key` needs from you, most pressing first.
    pub fn needs(&self, key: &str) -> Vec<Need> {
        let mut v = Vec::new();
        let here: Vec<&Agent> = self.agents.iter().filter(|a| a.cwd == key && a.kind != "shell" && a.dying.is_none()).collect();
        for a in here.iter().filter(|a| a.status == Status::Blocked) {
            let q = a.ask.as_ref().map_or("a question".to_string(), |q| format!("\"{}\"", clip(&q.question, 40)));
            v.push(Need { badge: "▲".into(), label: format!("{} is waiting on you: {q}", a.kind), col: Status::Blocked.color(), act: Some(Act::Comms(a.id)) });
        }
        if let Some(a) = here.iter().find(|a| !a.war.is_empty()) {
            let files = a.war.iter().flat_map(|w| w.files.clone()).collect::<Vec<_>>().join(", ");
            v.push(Need { badge: "⚔".into(), label: format!("border conflict over {files}: give {} priority", a.kind), col: RED, act: Some(Act::Priority(a.id)) });
        }
        let s = self.survey.worlds.get(key);
        let prs = s.and_then(|w| w.host.as_ref()).and_then(|h| self.survey.worlds.get(h)).or(s).map(|w| w.prs.clone()).unwrap_or_default();
        for pr in prs.iter().filter(|p| p.ci == "fail") {
            let text = format!("CI is failing on PR #{} ({}). Find out why with `gh pr checks {}` and fix it.", pr.number, pr.title, pr.number);
            v.push(Need { badge: format!("✖#{}", pr.number), label: format!("CI failing on #{}: send someone to fix it", pr.number), col: RED, act: Some(Act::Mission(text)) });
        }
        if let Some(w) = s.filter(|w| w.git) {
            if w.dirty > 0 {
                let text = "Commit the uncommitted changes in this repo with clear messages, split into logical commits where it makes sense.".to_string();
                v.push(Need { badge: format!("±{}", w.dirty), label: format!("{} uncommitted file{}: get them committed", w.dirty, if w.dirty == 1 { "" } else { "s" }), col: AMBER, act: Some(Act::Mission(text)) });
            }
            if w.behind > 0 {
                let text = format!("Pull the latest changes from upstream into {} and sort out anything that comes up.", w.branch);
                v.push(Need { badge: format!("↓{}", w.behind), label: format!("{} commit{} behind upstream: pull", w.behind, if w.behind == 1 { "" } else { "s" }), col: AMBER, act: Some(Act::Mission(text)) });
            }
            if w.ahead > 0 {
                let text = format!("Push the unpushed commits on {} to the remote.", w.branch);
                v.push(Need { badge: format!("↑{}", w.ahead), label: format!("{} unpushed commit{}: push", w.ahead, if w.ahead == 1 { "" } else { "s" }), col: AMBER, act: Some(Act::Mission(text)) });
            }
        }
        let queued = self.missions.iter().filter(|m| m.cwd == key && m.state == "queued").count();
        if queued > 0 && here.is_empty() {
            v.push(Need { badge: format!("○{queued}"), label: format!("{queued} mission{} queued with no one here to take {}: press e to send a ship", if queued == 1 { "" } else { "s" }, if queued == 1 { "it" } else { "them" }), col: AMBER, act: None });
        }
        for a in here.iter().filter(|a| a.status == Status::Done) {
            let title = if a.title.is_empty() { String::new() } else { format!(" ({})", clip(&a.title, 30)) };
            // a turn that looks failed or half done says so; one that looks fine reads as it always did
            match a.outcome.as_ref().and_then(Outcome::warn) {
                Some(w) => v.push(Need { badge: w.glyph.into(), label: format!("{} finished{title}, {}: take a look", a.kind, w.text.to_lowercase()), col: warn_color(w.red), act: Some(Act::Comms(a.id)) }),
                None => v.push(Need { badge: "✔".into(), label: format!("{} finished{title}: take a look", a.kind), col: Status::Done.color(), act: Some(Act::Comms(a.id)) }),
            }
        }
        v
    }

    /// Carry out a quick action for the world at `key`.
    fn act(&mut self, key: &str, act: Act, client: &Client, l: &Lay, t: f32) {
        match act {
            Act::Mission(value) => {
                let launch = !self.has_agent(key);
                let mut text = Line::default(); text.set(value);
                self.workspace_return = Some(key.into());
                self.mode = Mode::Brief { planet: key.into(), text, kind: 0, launch, attachments: vec![], sending: false };
            }
            Act::Comms(id) => {
                self.sel = Some(Sel::Agent(id));
                self.open_comms(id, client, l);
            }
            Act::Priority(id) => {
                client.send(Cmd::Priority(id));
                self.mode = Mode::Galaxy;
                self.toast("priority given: its rivals were told to stand down", t);
            }
        }
    }

    /// The structure of `kind` standing on the world at `key`, if any.
    pub fn structure(&self, key: &str, kind: Kind) -> Option<&Built> {
        self.survey.worlds.get(key)?.structures.iter().find(|b| b.kind == kind)
    }

    /// Draft the order to build (or renovate) a structure, in the mission composer, for a
    /// builder: the player reads it, edits it if they like, and sends it.
    fn construct(&mut self, key: &str, kind: Kind) {
        let mut text = Line::default();
        text.set(kind.brief(self.structure(key, kind)));
        let crewed = self.has_agent(key);

        self.mode = Mode::Brief { planet: key.to_string(), text, kind: 0, launch: !crewed, attachments: Vec::new(), sending: false };
    }

    /// Missions in log order, each with its group heading. Within a group: under way,
    /// then queued (in dispatch order), then done (newest first).
    pub fn mission_log(&self, world: &str) -> Vec<(String, &Mission)> {
        let rank = |m: &Mission| match m.state.as_str() {
            "active" | "sent" => 0,
            "queued" => 1,
            _ => 2,
        };
        // (sort key, heading) of a mission's group
        let group = |m: &Mission| -> (String, String) {
            match self.log_sort {
                LogSort::Status => (rank(m).to_string(), ["UNDER WAY", "QUEUED", "DONE"][rank(m)].into()),
                LogSort::Planet => (m.cwd.clone(), format!("● {}", base_name(&m.cwd).to_uppercase())),
                LogSort::Fleet => match m.fleet {
                    Some(f) => (format!("0{f:010}"), format!("⚑ FLEET ORDER #{f}")),
                    None => ("1".into(), "SINGLE MISSIONS".into()),
                },
            }
        };
        let ours = |m: &&Mission| m.cwd == world || self.moon_host(&m.cwd).as_deref() == Some(world);
        let mut v: Vec<((String, String), &Mission)> = self.missions.iter().filter(ours).map(|m| (group(m), m)).collect();
        v.sort_by_key(|(g, m)| (g.0.clone(), rank(m), if rank(m) == 2 { std::cmp::Reverse(m.done_at.unwrap_or(m.at)) } else { std::cmp::Reverse(0) }, m.id));
        v.into_iter().map(|((_, head), m)| (head, m)).collect()
    }

    fn level(&self, key: &str) -> u8 {
        level_of(self.prestige.worlds.get(key).copied().unwrap_or(0))
    }

    /// Prestige for a world, once per event `id`; a new development level gets a fanfare.
    fn award(&mut self, key: &str, id: String, pts: u32, why: &str, cues: &mut Vec<Cue>) {
        // stations earn for their world
        let key = self.moon_host(key).unwrap_or_else(|| key.to_string());
        if !self.prestige.counted.insert(id) {
            return;
        }
        let before = self.prestige.worlds.get(&key).copied().unwrap_or(0);
        let after = before + pts;
        self.prestige.worlds.insert(key.clone(), after);
        let _ = std::fs::create_dir_all(crate::daemon::dirs_state());
        let _ = std::fs::write(prestige_file(), serde_json::to_string(&self.prestige).unwrap_or_default());
        let place = base_name(&key);
        self.say(Ev::Prestige, format!("✦ +{pts} prestige · {place}: {why}"), v3(1.0, 0.85, 0.4)).on(&key);
        let (l0, l1) = (level_of(before), level_of(after));
        if l1 > l0 {
            let name = LEVELS[l1 as usize].1;
            self.say(Ev::Prestige, format!("♛ {place} is now a{} {name}!", if name.starts_with(['a', 'e', 'i', 'o', 'u']) { "n" } else { "" }), v3(1.0, 0.9, 0.5)).on(&key);
            self.fanfares.push(key);
            cues.push(Cue::Fanfare);
        }
    }

    /// How long a world has been left alone: (dormant, fog, last sign of life).
    fn fog(&self, key: &str, live: usize, now: u64) -> (bool, f32, u64) {
        if live > 0 {
            return (false, 0.0, now);
        }
        let commit = self.survey.worlds.get(key).and_then(|w| w.last_commit).unwrap_or(0).max(0) as u64;
        let last = self.history.get(key).copied().unwrap_or(0).max(commit);
        let days = now.saturating_sub(last) as f32 / 86_400.0;
        (true, 0.25 + 0.75 * smoothstep(2.0, 21.0, days), last)
    }

    /// Rings and sparks: docking, collisions.
    fn burst(&mut self, (x, y): (f32, f32), col: V3, t: f32, n: u32) {
        self.fx.push(Fx::Ring { x, y, t0: t, col, speed: 45.0, dur: 1.2 });
        self.fx.push(Fx::Ring { x, y, t0: t + 0.15, col, speed: 25.0, dur: 1.0 });
        for i in 0..n {
            let a = rnd(i * 7 + (t * 100.0) as u32) * TAU;
            let sp = 10.0 + rnd(i * 13 + 5) * 30.0;
            self.fx.push(Fx::Spark { x, y, vx: a.cos() * sp, vy: a.sin() * sp, t0: t, life: 0.6 + rnd(i * 3) * 1.0, col });
        }
    }

    /// The ship card's menu; priority only matters in a border conflict.
    pub fn ship_acts(&self, id: u32) -> Vec<ShipAct> {
        let Some(a) = self.agent(id) else { return Vec::new() };
        let mut v = vec![ShipAct::Comms, ShipAct::Mission];
        if !a.war.is_empty() {
            v.push(ShipAct::Priority);
        }

        v.push(ShipAct::Decommission);
        v
    }

    fn ship_act(&mut self, id: u32, act: ShipAct, client: &Client, l: &Lay, t: f32) {
        let Some(a) = self.agent(id) else {
            self.mode = Mode::Galaxy;
            return;
        };
        let cwd = a.cwd.clone();
        match act {
            ShipAct::Comms => self.open_comms(id, client, l),
            ShipAct::Mission => self.mode = Mode::Brief { planet: cwd, text: Line::default(), kind: 0, launch: false, attachments: Vec::new(), sending: false },
            ShipAct::Priority => self.act(&cwd, Act::Priority(id), client, l, t),

            ShipAct::Decommission => self.mode = Mode::Confirm { id },
        }
    }

    pub fn moon_host(&self, key: &str) -> Option<String> {
        self.survey.worlds.get(key).and_then(|w| w.host.clone()).or_else(|| {
            self.survey.worlds.iter().find_map(|(p, w)| {
                let host = w.host.as_ref().unwrap_or(p);
                (host != key && w.worktrees.iter().any(|s| s == key)).then(|| host.clone())
            })
        })
    }

    /// Live agents in a system or on a world.
    pub fn fleet(&self, w: &World, target: &Sel) -> Vec<&Agent> {
        let planets: Vec<&Planet> = match target {
            Sel::Sys(k) => w
                .systems
                .iter()
                .filter(|s| &s.key == k)
                .flat_map(|s| s.planets.iter().flat_map(|&i| std::iter::once(i).chain(w.planets[i].moons.iter().copied())))
                .map(|i| &w.planets[i])
                .collect(),
            Sel::Planet(k) => w.planet(k).into_iter().collect(),
            Sel::Agent(_) | Sel::Research | Sel::GitHub | Sel::Sector(_, _) => Vec::new(),
        };
        planets.iter().flat_map(|p| p.agents.iter().map(|&i| &self.agents[i])).filter(|a| a.kind != "shell" && a.dying.is_none() && a.status != Status::Exited).collect()
    }

    /// New mission log from the daemon; announce what changed.
    fn track(&mut self, missions: Vec<Mission>, cues: &mut Vec<Cue>) {
        for m in missions.iter().filter(|m| m.state == "done") {
            self.award(&m.cwd, format!("mission-{}-{}", m.id, m.at), 2, &format!("mission accomplished ({})", clip(&m.text, 30)), cues);
        }
        if self.loaded && !self.missions.is_empty() {
            for m in &missions {
                let old = self.missions.iter().find(|o| o.id == m.id).map(|o| o.state.as_str());
                if old == Some(m.state.as_str()) {
                    continue;
                }
                let place = base_name(&m.cwd);
                let what = clip(&m.text, 40);
                match m.state.as_str() {
                    "sent" | "active" if !matches!(old, Some("sent") | Some("active")) => {
                        self.say(Ev::Mission, format!("➤ mission to {place}: {what}"), v3(0.6, 0.85, 1.0)).on(&m.cwd).by(m.agent);
                    }
                    "done" => {
                        self.say(Ev::Mission, format!("★ mission complete on {place}: {what}"), v3(1.0, 0.85, 0.4)).on(&m.cwd).by(m.agent);
                    }
                    _ => {}
                }
            }
        }
        // a fleet order is done when all its missions are
        let fleets: std::collections::BTreeSet<u32> = missions.iter().filter_map(|m| m.fleet).collect();
        for f in fleets {
            let all: Vec<&Mission> = missions.iter().filter(|m| m.fleet == Some(f)).collect();
            let was_done = self.missions.iter().filter(|m| m.fleet == Some(f)).all(|m| m.state == "done") && self.missions.iter().any(|m| m.fleet == Some(f));
            if self.loaded && all.iter().all(|m| m.state == "done") && !was_done {
                let what = clip(&all[0].text, 40);
                self.say(Ev::Mission, format!("★ fleet order complete · {} ships · {what}", all.len()), v3(1.0, 0.85, 0.4));
            }
        }
        // keep the log on the mission being read when another ship finishes or a queued task arrives
        let reading = match &self.mode {
            Mode::Log { world, sel, from_home: Some(_), .. } if self.missions != missions =>
                self.mission_log(world).get(*sel).map(|(_, m)| (world.clone(), m.id, *sel)),
            _ => None,
        };
        self.missions = missions;
        if let Some((world, id, old)) = reading {
            let log = self.mission_log(&world);
            let next = log.iter().position(|(_, m)| m.id == id).unwrap_or_else(|| old.min(log.len().saturating_sub(1)));
            if let Mode::Log { sel, .. } = &mut self.mode { *sel = next; }
        }
    }

    /// The blocked agent whose question is on screen: the selected one if it's
    /// asking, otherwise whoever has been waiting longest.
    pub fn transmission(&self) -> Option<&Agent> {
        let asking = |a: &&Agent| a.dying.is_none() && a.status == Status::Blocked && a.ask.as_ref().is_some_and(|q| !q.options.is_empty());
        if let Some(Sel::Agent(id)) = self.sel
            && let Some(a) = self.agents.iter().filter(asking).find(|a| a.id == id)
        {
            return Some(a);
        }
        self.agents.iter().filter(asking).min_by(|a, b| a.since.total_cmp(&b.since))
    }

    pub fn agent(&self, id: u32) -> Option<&Agent> {
        self.agents.iter().find(|a| a.id == id && a.dying.is_none())
    }

    /// Report to the situation log; tag the entry with `.on(world)` and `.by(agent)`.
    fn say(&mut self, kind: Ev, msg: String, col: V3) -> &mut LogEntry {
        self.seq += 1;
        self.log.push_front(LogEntry { id: self.seq, at: survey::now(), clock: clock(), msg, col, kind, world: None, agent: None });
        self.log.truncate(LOG_KEEP);
        &mut self.log[0]
    }

    /// The situation log as filtered by `sit`, newest first.
    pub fn situation(&self) -> Vec<&LogEntry> {
        let q = self.sit.query.to_lowercase();
        self.log
            .iter()
            .filter(|e| self.sit.kind.is_none_or(|k| k == e.kind))
            .filter(|e| match (&self.sit.world, &e.world) {
                (None, _) => true,
                (Some(w), Some(ew)) => ew == w || self.moon_host(ew).as_ref() == Some(w),
                (Some(_), None) => false,
            })
            .filter(|e| q.is_empty() || e.msg.to_lowercase().contains(&q))
            .collect()
    }

    fn toast(&mut self, msg: impl Into<String>, t: f32) {
        self.toast = Some((msg.into(), t));
    }

    fn apply(&mut self, list: Vec<AgentView>, t: f32, cues: &mut Vec<Cue>) {
        self.outputs.retain(|id, _| list.iter().any(|v| v.id == *id && v.kind != "shell"));
        for v in list.iter().filter(|v| v.kind != "shell") { if !v.output.is_empty() { self.outputs.insert(v.id, v.output.clone()); } else if v.status == "working" { self.outputs.remove(&v.id); } }
        self.online = true;
        let first = !self.loaded;
        self.loaded = true;
        if first {
            let worlds = list.iter().map(|v| &v.cwd).collect::<std::collections::HashSet<_>>().len();
            self.say(Ev::World, format!("◆ uplink established · {} agents on {worlds} worlds", list.len()), v3(0.6, 0.85, 1.0));
        }
        for v in &list {
            let st = Status::parse(&v.status);
            // what it was last asked to do; the window title often stays on its first prompt
            let title = if v.kind == "shell" { format!("Terminal #{}", v.id) }
                else if v.task.is_empty() { clean_title(&v.title) } else { v.task.clone() };
            if let Some(i) = self.agents.iter().position(|a| a.id == v.id && a.dying.is_none()) {
                if self.agents[i].cwd != v.cwd {
                    self.agents[i].cwd = v.cwd.clone();
                    self.say(Ev::Agent, format!("▣ {} moved to {}", v.kind, base_name(&v.cwd)), kind_color(&v.kind)).on(&v.cwd).by(v.id);
                }
                if v.kind == "shell" { self.agents[i].title = title.clone(); }
                let old = self.agents[i].status;
                if old != st {
                    let a = &self.agents[i];
                    let (kind, cwd, title, pos) = (a.kind.clone(), a.cwd.clone(), a.title.clone(), a.wpos);
                    // no sounds for the agent you're already talking to, or for quick little turns
                    let watching = self.talking_to() == Some(v.id);
                    let quick = st == Status::Done && t - a.busy_at < SHORT_TURN;
                    let mut heard = Vec::new();
                    self.transition(old, st, (v.id, &kind, &cwd), &title, pos, t, &mut heard);
                    if !watching && !quick {
                        cues.extend(heard);
                    }
                    let a = &mut self.agents[i];
                    a.status = st;
                    if st == Status::Blocked {
                        a.last_ping = t;
                    }
                    if st == Status::Working && old != Status::Blocked {
                        a.busy_at = t;
                    }
                }
                let a = &mut self.agents[i];
                a.since = t - v.age;
                a.turns = v.turns;
                a.pulse = v.pulse.clone();
                a.report = v.report.clone();
                a.ask = v.ask.clone();
                a.outcome = v.outcome.clone();
                // what's aboard can change under a refit; say how one ended
                let was = a.refit.as_ref().map(|r| r.state.clone());
                (a.role, a.design, a.spec, a.refit) = (Role::parse(&v.role), v.design.clone(), v.spec.clone(), v.refit.clone());
                if let Some(r) = v.refit.as_ref().filter(|r| was.as_deref() != Some(r.state.as_str()) && was.is_some()) {
                    let (kind, planet) = (a.kind.clone(), base_name(&a.cwd));
                    let line = match r.state.as_str() {
                        "active" => {
                            cues.push(Cue::Done);
                            Some((format!("⚒ {kind} on {planet} refitted: {} aboard", refit_name(r)), v3(0.5, 0.9, 0.6)))
                        }
                        "failed" => {
                            cues.push(Cue::Alert);
                            Some((format!("✖ refit of {kind} on {planet} failed: {}", r.note), v3(1.0, 0.4, 0.3)))
                        }
                        "unsupported" => Some((format!("⊘ {kind} on {planet} can't be refitted: {}", r.note), v3(0.7, 0.7, 0.75))),
                        _ => None,
                    };
                    if let Some((msg, col)) = line {
                        self.say(Ev::Agent, msg, col).on(&v.cwd).by(v.id);
                    }
                }
                let a = &mut self.agents[i];
                // a new border conflict (reported once, by the lower id of the pair)
                let (old_war, kind, planet, pos) = (a.war.clone(), a.kind.clone(), base_name(&a.cwd), a.wpos);
                for w in &v.war {
                    if w.rival > v.id && !old_war.iter().any(|o| o.rival == w.rival) {
                        let rival = self.agents.iter().find(|r| r.id == w.rival).map_or("another agent".into(), |r| r.kind.clone());
                        self.say(Ev::Alert, format!("⚔ border conflict on {planet}: {kind} and {rival} both editing {}", w.files.join(", ")), v3(1.0, 0.45, 0.3)).on(&v.cwd).by(v.id);
                        self.fx.push(Fx::Ring { x: pos.0, y: pos.1, t0: t, col: v3(1.0, 0.4, 0.2), speed: 50.0, dur: 1.2 });
                        cues.push(Cue::Alert);
                    }
                }
                let a = &mut self.agents[i];
                a.war = v.war.clone();
                a.overlap = v.overlap.clone();
                if !title.is_empty() {
                    a.title = title;
                }
            } else {
                // an editor is a tool you opened, not an arrival
                if !first && v.run.is_empty() {
                    if self.talking_to() != Some(v.id) {
                        cues.push(Cue::Spawn);
                    }
                    let role = Role::parse(&v.role);
                    let what = if role == Role::None { v.kind.clone() } else { format!("{} {}", v.kind, role.name()) };
                    self.say(Ev::Agent, format!("✦ {what} arrived at {}", base_name(&v.cwd)), kind_color(&v.kind)).on(&v.cwd).by(v.id);
                }
                self.agents.push(Agent {
                    id: v.id,
                    kind: v.kind.clone(),
                    cwd: v.cwd.clone(),
                    title,
                    status: st,
                    since: t - v.age,
                    born: if first { t - 10.0 } else { t },
                    dying: None,
                    seed: rnd(v.id.wrapping_mul(2_654_435_761)),
                    last_ping: t,
                    busy_at: t,
                    turns: v.turns,
                    pulse: v.pulse.clone(),
                    report: v.report.clone(),
                    ask: v.ask.clone(),
                    war: v.war.clone(),
                    overlap: v.overlap.clone(),
                    role: Role::parse(&v.role),
                    design: v.design.clone(),
                    spec: v.spec.clone(),
                    refit: v.refit.clone(),
                    wpos: (0.0, 0.0),
                    front: true,
                    run: v.run.clone(),
                    outcome: v.outcome.clone(),
                });
            }
        }
        let mut gone = Vec::new();
        for a in &mut self.agents {
            if a.dying.is_none() && !list.iter().any(|v| v.id == a.id) {
                a.dying = Some(t);
                gone.push((a.id, a.kind.clone(), a.cwd.clone(), a.status == Status::Exited));
            }
        }
        for (id, k, cwd, dark) in gone {
            if !first && !dark {
                cues.push(Cue::Gone);
                self.say(Ev::Agent, format!("✝ {k} left {}", base_name(&cwd)), s3(0.5)).on(&cwd).by(id);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn transition(&mut self, from: Status, to: Status, (id, kind, cwd): (u32, &str, &str), title: &str, (x, y): (f32, f32), t: f32, cues: &mut Vec<Cue>) {
        let planet = base_name(cwd);
        let ring = |col: V3, speed: f32| Fx::Ring { x, y, t0: t, col, speed, dur: 1.0 };
        match (from, to) {
            (_, Status::Blocked) => {
                cues.push(Cue::Blocked);
                self.fx.push(ring(to.color(), 40.0));
                self.say(Ev::Alert, format!("▲ {kind} on {planet} awaits orders"), to.color()).on(cwd).by(id);
            }
            (_, Status::Done) => {
                cues.push(Cue::Done);
                self.fx.push(ring(to.color(), 30.0));
                for i in 0..36 {
                    let a = rnd(i * 7 + (t * 100.0) as u32) * TAU;
                    let sp = 8.0 + rnd(i * 13 + 5) * 20.0;
                    self.fx.push(Fx::Spark { x, y, vx: a.cos() * sp, vy: a.sin() * sp, t0: t, life: 0.6 + rnd(i * 3) * 0.8, col: to.color() });
                }
                let what = if title.is_empty() { String::new() } else { format!(": {title}") };
                self.say(Ev::Agent, format!("✔ {kind} finished on {planet}{what}"), to.color()).on(cwd).by(id);
            }
            (_, Status::Exited) => {
                cues.push(Cue::Gone);
                self.say(Ev::Agent, format!("✝ {kind} on {planet} went dark"), s3(0.55)).on(cwd).by(id);
            }
            (_, Status::Working) => self.fx.push(ring(to.color(), 20.0)),
            _ => {}
        }
    }

    /// Advisor's pick for the mission being written: preselects the species, nothing more.
    fn route_step(&mut self) {
        if !self.route.enabled { return; }
        let input = match &self.mode {
            Mode::Brief { planet, text, .. } => crate::route::Input::new(&base_name(planet), &text.s, &self.kinds),
            _ => None,
        };
        let open = matches!(self.mode, Mode::Brief { .. });
        if let Some(i) = self.route.step(Instant::now(), open, input.as_ref(), crate::route::ask) {
            // the composer lists every installed species; Advisor's list is the known ones among them
            let name = input.as_ref().map(|inp| inp.kinds[i].clone());
            if let (Some(name), Mode::Brief { kind, .. }) = (name, &mut self.mode)
                && let Some(at) = self.kinds.iter().position(|k| *k == name)
            {
                *kind = at;
            }
        }
    }

    fn tick(&mut self, t: f32, cues: &mut Vec<Cue>) {
        self.research.poll(false);
        let talking = self.talking_to();
        for a in &mut self.agents {
            let watching = talking == Some(a.id);
            if a.status == Status::Blocked && a.dying.is_none() && !watching && t - a.last_ping > NAG {
                a.last_ping = t;
                cues.push(Cue::Blocked);
                self.fx.push(Fx::Ring { x: a.wpos.0, y: a.wpos.1, t0: t, col: Status::Blocked.color(), speed: 40.0, dur: 1.2 });
            }
        }
        self.fx.retain(|f| match f {
            Fx::Ring { t0, dur, .. } => t - t0 < *dur,
            Fx::Spark { t0, life, .. } => t - t0 < *life,
        });
        self.agents.retain(|a| a.dying.is_none_or(|d| t - d < 1.0));
    }

    /// Group agents into planets and systems, and place everything in orbit.
    fn world(&mut self, t: f32, dt: f32) -> World {
        let mut pmap: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (i, a) in self.agents.iter().enumerate() {
            pmap.entry(a.cwd.clone()).or_default().push(i);
        }
        pmap.entry(crate::workspace::HOME.into()).or_default();
        for key in &self.projects { pmap.entry(key.clone()).or_default(); }
        // the empire remembers: worlds with no one there now stay on the map, dormant
        let now = survey::now().max(0) as u64;
        for a in self.agents.iter().filter(|a| a.dying.is_none()) {
            if self.survey.worlds.get(&a.cwd).is_some_and(|w| w.host.is_none()) || !self.survey.worlds.contains_key(&a.cwd) {
                self.history.insert(a.cwd.clone(), now);
            }
        }
        if !cfg!(test) && self.history_saved.elapsed() > Duration::from_secs(10) {
            self.history_saved = Instant::now();
            let _ = std::fs::create_dir_all(crate::daemon::dirs_state());
            let _ = std::fs::write(history_file(), serde_json::to_string(&self.history).unwrap_or_default());
        }
        let mut past: Vec<(&String, &u64)> = self.history.iter().filter(|(k, _)| !pmap.contains_key(*k) && !self.workspace.hidden.contains(k)).collect();
        past.sort_by_key(|(_, t)| std::cmp::Reverse(**t));
        let past: Vec<String> = past.into_iter().take(HISTORY_WORLDS).map(|(k, _)| k.clone()).filter(|k| Path::new(k).is_dir()).collect();
        for k in past {
            if !self.survey.worlds.get(&k).is_some_and(|w| w.host.is_some()) {
                pmap.entry(k).or_default();
            }
        }
        // sector members remain charted even without ships or a recent history entry
        for key in self.sectors.sectors.iter().flat_map(|s| s.worlds.iter()) {
            if Path::new(key).is_dir() && !self.workspace.hidden.contains(key) { pmap.entry(key.clone()).or_default(); }
        }
        // worktrees are stations of the world they were split from (which shows up even if empty)
        let mut host_of: BTreeMap<String, String> = pmap.keys().filter_map(|k| Some((k.clone(), self.survey.worlds.get(k)?.host.clone()?))).collect();
        for key in pmap.keys().cloned().collect::<Vec<_>>() {
            let Some(s) = self.survey.worlds.get(&key) else { continue };
            let host = s.host.as_ref().unwrap_or(&key);
            for path in &s.worktrees {
                if path == host || self.workspace.hidden.contains(path) { continue; }
                pmap.entry(path.clone()).or_default(); host_of.insert(path.clone(), host.clone());
            }
        }
        for h in host_of.values() {
            pmap.entry(h.clone()).or_default();
        }
        let mut smap: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for k in pmap.keys().filter(|k| !host_of.contains_key(*k)) {
            smap.entry(parent(k)).or_default().push(k.clone());
        }
        let n = smap.len();
        let k = 1.0 - (-dt * 3.0).exp();
        // space systems by the size of the biggest one, so nothing overlaps
        let widest = smap.values().map(|p| p.len()).max().unwrap_or(1) as f32;
        let spacing = (ORBIT0 + ORBIT_STEP * (widest - 1.0) + 40.0) * 1.25;
        let mut systems = Vec::new();
        let mut planets: Vec<Planet> = Vec::new();
        for (i, (skey, pkeys)) in smap.iter().enumerate() {
            let target = if n == 1 {
                (0.0, 0.0)
            } else {
                let a = i as f32 * 2.399_963 + 0.6;
                let r = spacing * (i as f32 + 0.6).sqrt();
                (a.cos() * r, a.sin() * r * 0.7)
            };
            let p = self.sys_pos.entry(skey.clone()).or_insert(target);
            *p = (mixf(p.0, target.0, k), mixf(p.1, target.1, k));
            let spos = *p;
            let sh = hash(skey);
            let star = mix(v3(1.0, 0.5, 0.28), v3(0.55, 0.78, 1.0), rnd(sh ^ 173));
            let mut sys = System { key: skey.clone(), name: if skey == &parent(crate::workspace::HOME) { "Home".into() } else { base_name(skey) }, wpos: spos, planets: Vec::new(), orbits: Vec::new(), star };
            for (j, pkey) in pkeys.iter().enumerate() {
                let h = hash(pkey);
                let seed = rnd(h);
                let orbit = ORBIT0 + ORBIT_STEP * j as f32;
                let ang = seed * TAU + t * 0.015 / (1.0 + 0.4 * j as f32);
                let mut members = pmap[pkey].clone();
                members.sort_by_key(|&i| self.agents[i].id);
                let live = members.iter().filter(|&&i| self.agents[i].dying.is_none()).count();
                let r = 10.0 + 2.2 * live.min(6) as f32;
                let wpos = (spos.0 + ang.cos() * orbit, spos.1 + ang.sin() * orbit * 0.55);
                let m = members.len().max(1) as f32;
                for (q, &ai) in members.iter().enumerate() {
                    let a = &mut self.agents[ai];
                    let ang = t * (0.15 + a.seed * 0.1) + q as f32 * TAU / m;
                    let orb = r + 8.0 + (q % 2) as f32 * 4.0;
                    a.wpos = (wpos.0 + ang.cos() * orb, wpos.1 + ang.sin() * orb * 0.55);
                    a.front = ang.sin() > 0.0;
                }
                sys.orbits.push(orbit);
                sys.planets.push(planets.len());
                let (dormant, fog, last_seen) = if pkey == crate::workspace::HOME || self.projects.contains(pkey) { (live == 0, 0.0, now) } else { self.fog(pkey, live, now) };
                planets.push(Planet { key: pkey.clone(), name: if pkey == crate::workspace::HOME { "Home".into() } else { base_name(pkey) }, agents: members, terrain: (h >> 8) as u8 % 7, seed, wpos, r, host: None, moons: Vec::new(), dormant, fog, last_seen, level: if pkey == crate::workspace::HOME { 3 } else { self.level(pkey) } });
            }
            systems.push(sys);
        }
        // stations, in close orbit around their worlds
        for (mkey, hkey) in &host_of {
            let Some(hi) = planets.iter().position(|p| &p.key == hkey) else { continue };
            let q = planets[hi].moons.len() as f32;
            let (hpos, hr) = (planets[hi].wpos, planets[hi].r);
            let h = hash(mkey);
            let seed = rnd(h);
            let orbit = hr + 22.0 + 12.0 * q;
            let ang = seed * TAU + t * 0.08 / (1.0 + 0.5 * q);
            let wpos = (hpos.0 + ang.cos() * orbit, hpos.1 + ang.sin() * orbit * 0.55);
            let mut members = pmap[mkey].clone();
            members.sort_by_key(|&i| self.agents[i].id);
            let live = members.iter().filter(|&&i| self.agents[i].dying.is_none()).count();
            let r = 5.0 + 1.0 * live.min(4) as f32;
            let m = members.len().max(1) as f32;
            for (q, &ai) in members.iter().enumerate() {
                let a = &mut self.agents[ai];
                let ang = t * (0.2 + a.seed * 0.1) + q as f32 * TAU / m;
                let orb = r + 5.0;
                a.wpos = (wpos.0 + ang.cos() * orb, wpos.1 + ang.sin() * orb * 0.55);
                a.front = ang.sin() > 0.0;
            }
            let name = self.survey.worlds.get(mkey).map(|w| w.branch.clone()).filter(|b| !b.is_empty()).unwrap_or_else(|| base_name(mkey));
            let idx = planets.len();
            planets[hi].moons.push(idx);
            // stations never draw as spheres; the terrain only tints their card accent
            planets.push(Planet { key: mkey.clone(), name, agents: members, terrain: 3, seed, wpos, r, host: Some(hi), moons: Vec::new(), dormant: live == 0, fog: 0.0, last_seen: now, level: 0 });
        }
        let mut lanes = Vec::new();
        for i in 0..systems.len() {
            let mut d: Vec<(f32, usize)> = (0..systems.len())
                .filter(|&j| j != i)
                .map(|j| {
                    let (a, b) = (systems[i].wpos, systems[j].wpos);
                    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2), j)
                })
                .collect();
            d.sort_by(|a, b| a.0.total_cmp(&b.0));
            for &(_, j) in d.iter().take(2) {
                let e = (i.min(j), i.max(j));
                if !lanes.contains(&e) {
                    lanes.push(e);
                }
            }
        }
        // the trade station keeps to the edge of known space, up and to the right
        let traders = planets.iter().any(|p| self.survey.worlds.get(&p.key).is_some_and(|w| w.github));
        let station = (traders && !systems.is_empty()).then(|| {
            let maxx = systems.iter().map(|s| s.wpos.0).fold(f32::MIN, f32::max);
            let miny = systems.iter().map(|s| s.wpos.1).fold(f32::MAX, f32::min);
            let target = (maxx + spacing * 0.75, miny - spacing * 0.35);
            let p = self.sys_pos.entry("\0station".into()).or_insert(target);
            *p = (mixf(p.0, target.0, k), mixf(p.1, target.1, k));
            *p
        });
        if let Some(home) = planets.iter().find(|p| p.key == crate::workspace::HOME).map(|p| p.wpos) {
            for a in self.agents.iter_mut().filter(|a| a.kind != "shell" && a.born > 0.0 && t - a.born < 3.0) {
                let progress = smoothstep(0.0, 3.0, t - a.born);
                a.wpos = (mixf(home.0, a.wpos.0, progress), mixf(home.1, a.wpos.1, progress) - (progress * std::f32::consts::PI).sin() * 25.0);
                a.front = true;
            }
        }
        World { systems, planets, lanes, station }
    }

    /// Outliner order: systems, their planets, their agents (most urgent first).
    pub fn rows(&self, w: &World) -> Vec<Sel> {
        let mut v = Vec::new();
        if w.station.is_some() { v.push(Sel::GitHub); }
        for s in &w.systems {
            v.push(Sel::Sys(s.key.clone()));
            if self.sector_map() {
                v.extend(self.sectors.sectors.iter().filter(|g| s.planets.iter().any(|&i| self.sector_has(g, &w.planets[i].key))).map(|g| Sel::Sector(g.id, s.key.clone())));
            }
            for &pi in &s.planets {
                let p = &w.planets[pi];
                for p in std::iter::once(p).chain(p.moons.iter().map(|&m| &w.planets[m])) {
                    v.push(Sel::Planet(p.key.clone()));
                    let mut ags: Vec<&Agent> = p.agents.iter().map(|&i| &self.agents[i]).filter(|a| a.dying.is_none()).collect();
                    ags.sort_by_key(|a| (a.status, a.id));
                    v.extend(ags.iter().map(|a| Sel::Agent(a.id)));
                }
            }
        }
        v.push(Sel::Research);
        v
    }

    pub fn sel_pos(&self, w: &World) -> Option<(f32, f32)> {
        match self.sel.as_ref()? {
            Sel::Research => Some(research_pos(w)),
            Sel::GitHub => w.station,
            Sel::Sector(id, k) => self.sector_regions(w).into_iter().find(|r| r.id == *id && r.system == *k).map(|r| r.center()),
            Sel::Sys(k) => w.systems.iter().find(|s| &s.key == k).map(|s| s.wpos),
            Sel::Planet(k) => w.planet(k).map(|p| p.wpos),
            Sel::Agent(id) => self.agent(*id).map(|a| a.wpos),
        }
    }

    /// Keep a selected ship or station associated with its star in the distant overview.
    pub fn selected_system<'a>(&self, w: &'a World) -> Option<&'a System> {
        if let Some(Sel::Sys(k) | Sel::Sector(_, k)) = &self.sel {
            return w.systems.iter().find(|s| &s.key == k);
        }
        let key = self.sel_planet()?;
        w.planets.iter().position(|p| p.key == key).and_then(|i| w.system_of(i))
    }

    /// The planet (folder) the selection belongs to.
    pub fn sel_planet(&self) -> Option<String> {
        match self.sel.as_ref()? {
            Sel::Planet(k) => Some(k.clone()),
            Sel::Agent(id) => self.agent(*id).map(|a| a.cwd.clone()),
            Sel::Sys(_) | Sel::Research | Sel::GitHub | Sel::Sector(_, _) => None,
        }
    }

    fn fit(&mut self, w: &World, l: &Lay) {
        if w.systems.is_empty() {
            (self.cam.tx, self.cam.ty, self.cam.tz) = (0.0, 0.0, 1.0);
            return;
        }
        let pad = 60.0;
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for s in &w.systems {
            let r = s.orbits.last().copied().unwrap_or(0.0) + 30.0;
            x0 = x0.min(s.wpos.0 - r);
            x1 = x1.max(s.wpos.0 + r);
            y0 = y0.min(s.wpos.1 - r * 0.55);
            y1 = y1.max(s.wpos.1 + r * 0.55);
        }
        let (rx, ry) = research_pos(w);
        x0 = x0.min(rx - 25.0); x1 = x1.max(rx + 25.0); y0 = y0.min(ry - 25.0); y1 = y1.max(ry + 25.0);
        if let Some((x, y)) = w.station {
            (x0, x1, y0, y1) = (x0.min(x - 40.0), x1.max(x + 40.0), y0.min(y - 30.0), y1.max(y + 30.0));
        }
        self.cam.tx = (x0 + x1) * 0.5;
        self.cam.ty = (y0 + y1) * 0.5;
        self.cam.tz = (l.vw / (x1 - x0 + pad)).min(l.vh / (y1 - y0 + pad)).clamp(MIN_ZOOM, 2.2);
    }

    fn glide_to_sel(&mut self, w: &World) {
        if let Some((x, y)) = self.sel_pos(w) {
            (self.cam.tx, self.cam.ty) = (x, y);
        }
    }

    fn zoom_at(&mut self, l: &Lay, factor: f32, at: (f32, f32)) {
        let before = l.to_world(&self.cam, at);
        let z = (self.cam.z * factor).clamp(MIN_ZOOM, 6.0);
        self.cam.z = z;
        self.cam.tz = z;
        let after = l.to_world(&self.cam, at);
        self.cam.x += before.0 - after.0;
        self.cam.y += before.1 - after.1;
        (self.cam.tx, self.cam.ty) = (self.cam.x, self.cam.y);
    }

    /// The most urgent agent on a planet.
    fn lead_agent(&self, planet: &str) -> Option<u32> {
        self.agents.iter().filter(|a| a.cwd == planet && a.kind != "shell" && a.dying.is_none()).min_by_key(|a| (a.status, a.id)).map(|a| a.id)
    }

    /// The session whose native terminal is on screen.
    pub fn talking_to(&self) -> Option<u32> {
        match self.mode {
            Mode::Comms(id) => Some(id),
            _ => None,
        }
    }

    /// Open the native terminal, returning with Ctrl-] or F12.
    fn open_comms(&mut self, id: u32, client: &Client, l: &Lay) {
        self.mode = Mode::Comms(id);
        self.comms_at = Instant::now();
        self.screen = None;
        self.scroll = 0;
        self.pick = None;
        client.watch(Some(id));
        self.fit_comms(client, l);
        client.send(Cmd::Seen(id));
    }

    /// Size the agent's terminal to the window it's shown in.
    fn fit_comms(&self, client: &Client, l: &Lay) {
        let Some(id) = self.talking_to() else { return };
        let (_, _, cols, rows) = self.terminal_rect(l);
        client.send(Cmd::Resize(id, cols.max(2) as u16, rows.max(2) as u16));
    }

    pub fn terminal_rect(&self, l: &Lay) -> (i32, i32, i32, i32) {
        match &self.mode {
            _ => (1, 2, l.cols - 2, l.rows - 3),
        }
    }

    /// Click and drag in comms selects text, like a terminal: double-click a word,
    /// triple-click a line, and letting go copies it.
    fn select(&mut self, me: event::MouseEvent, l: &Lay, t: f32) {
        let (x, y, iw, ih) = self.terminal_rect(l);
        let cell = ((me.row as i32 - y).clamp(0, ih - 1), (me.column as i32 - x).clamp(0, iw - 1));
        match me.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let (at, when, n) = self.click;
                let n = if at == cell && when.elapsed() < Duration::from_millis(400) { n % 3 + 1 } else { 1 };
                self.click = (cell, Instant::now(), n);
                self.pick = match n {
                    1 => Some(Pick { a: cell, b: cell }),
                    2 => self.word_at(cell),
                    _ => Some(Pick { a: (cell.0, 0), b: (cell.0, iw - 1) }),
                };
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(p) = &mut self.pick {
                    p.b = cell;
                }
            }
            MouseEventKind::Up(MouseButton::Left) => match self.pick {
                // a plain click selects nothing
                Some(p) if p.a == p.b && self.click.2 == 1 => self.pick = None,
                Some(_) => self.copy(t),
                None => {}
            },
            _ => {}
        }
    }

    /// The comms screen as rows of characters (wide-glyph continuations dropped).
    fn screen_rows(&self) -> Vec<Vec<char>> {
        let Some((_, s)) = &self.screen else { return Vec::new() };
        s.lines.iter().map(|l| l.iter().flat_map(|r| r.t.chars()).collect()).collect()
    }

    fn word_at(&self, (r, c): (i32, i32)) -> Option<Pick> {
        let rows = self.screen_rows();
        let row = rows.get(r as usize)?;
        let word = |ch: char| !ch.is_whitespace() && !"│┃|\"'`()[]{}<>,;".contains(ch);
        if !row.get(c as usize).is_some_and(|&ch| word(ch)) {
            return None;
        }
        let mut a = c as usize;
        while a > 0 && word(row[a - 1]) {
            a -= 1;
        }
        let mut b = c as usize;
        while b + 1 < row.len() && word(row[b + 1]) {
            b += 1;
        }
        Some(Pick { a: (r, a as i32), b: (r, b as i32) })
    }

    fn copy(&mut self, t: f32) {
        let text = self.selected_text();
        if text.trim().is_empty() { return; }
        let n = text.chars().count();
        self.toast(if copy_to_clipboard(&text) { format!("copied {n} characters") } else { "✖ no clipboard (install wl-copy or xclip)".into() }, t);
    }

    fn selected_text(&self) -> String {
        let Some(p) = self.pick else { return String::new() };
        let ((r0, c0), (r1, c1)) = p.span();
        let rows = self.screen_rows();
        let mut lines = Vec::new();
        for r in r0..=r1 {
            let row = rows.get(r as usize).map_or(&[][..], |v| v.as_slice());
            let from = if r == r0 { c0 as usize } else { 0 };
            let to = if r == r1 { (c1 as usize + 1).min(row.len()) } else { row.len() };
            let s: String = row.get(from.min(to)..to).unwrap_or(&[]).iter().filter(|&&c| c != '\0').collect();
            lines.push(s.trim_end().to_string());
        }
        lines.join("\n")
    }

    /// Scroll the comms window back (positive) or toward live (negative).
    fn scroll_by(&mut self, lines: isize, client: &Client) {
        let max = self.screen.as_ref().map_or(0, |(_, s)| s.history);
        let next = (self.scroll as isize).saturating_add(lines).clamp(0, max as isize) as usize;
        if next != self.scroll {
            self.scroll = next;
            self.pick = None;
            client.scroll(next);
        }
    }

    fn close_comms(&mut self, client: &Client, w: &World) {
        client.watch(None);
        self.screen = None;
        // back from writing a file: the survey looks at its world again, and the file stays selected
        let wrote = self.editor.take().and_then(|id| self.agent(id)).and_then(|a| Some((a.cwd.clone(), a.run.last()?.clone())));
        if let Some((cwd, _)) = &wrote { self.rescan.push(cwd.clone()); }
        if let Some(key) = self.workspace_return.take() {
            let id = self.talking_to();
            let file = wrote.map(|w| w.1);
            let rows = self.work_rows(w, &key);
            let sel = rows.iter().position(|r| matches!(&r.2, WorkAct::Edit(_, f) if Some(f) == file.as_ref()))
                .or_else(|| rows.iter().position(|r| matches!(r.2, WorkAct::Agent(a) if Some(a) == id))).unwrap_or(0);
            self.mode = Mode::Workspace { key, sel }; return;
        }
        self.mode = if std::mem::take(&mut self.commander_return) { Mode::Commander } else { self.planet_return.take().map_or(Mode::Galaxy, Mode::Planet) };
        // back from writing: show the file as it now stands
        if let Mode::Planet(v) = &mut self.mode { v.refresh(); }
    }

    /// Enter on the current selection.
    fn activate(&mut self, w: &World, l: &Lay, client: &Client) {
        match self.sel.clone() {
            Some(Sel::Research) => self.open_research(),
            Some(Sel::GitHub) => self.open_station(),
            Some(Sel::Agent(id)) => self.open_comms(id, client, l),
            Some(Sel::Planet(k)) => self.mode = Mode::Workspace { key: k, sel: 0 },
            Some(Sel::Sector(id, k)) => {
                if let Some(r) = self.sector_regions(w).into_iter().find(|r| r.id == id && r.system == k) {
                    (self.cam.tx, self.cam.ty) = r.center();
                    let (x0, y0, x1, y1) = r.bounds;
                    self.cam.tz = (l.vw / (x1 - x0 + 60.0)).min(l.vh / (y1 - y0 + 60.0)).clamp(SECTOR_ZOOM + 0.15, 2.5);
                    self.sector_focus = Some(id);
                }
            }
            Some(Sel::Sys(k)) => {
                if let Some(s) = w.systems.iter().find(|s| s.key == k) {
                    let r = s.orbits.last().copied().unwrap_or(40.0) + 40.0;
                    (self.cam.tx, self.cam.ty) = s.wpos;
                    self.cam.tz = if self.cam.z < OVERVIEW_ZOOM && (!self.sectors.sectors.is_empty()) {
                        (OVERVIEW_ZOOM + SECTOR_ZOOM) * 0.5
                    } else {
                        let min = if self.sectors.sectors.is_empty() { OVERVIEW_ZOOM + 0.1 } else { SECTOR_ZOOM + 0.15 };
                        (l.vw / (2.0 * r)).min(l.vh / (1.2 * r)).clamp(min, 4.0)
                    };
                }
            }
            None => {}
        }
    }

    /// The editor you're writing in has been quit.
    fn editor_quit(&self) -> bool {
        self.talking_to().is_some_and(|id| self.editor == Some(id) && self.screen.as_ref().is_some_and(|(i, s)| *i == id && s.exited))
    }

    /// Write a world's file in your own editor: a terminal session that hands you back, when you
    /// quit, to where you opened it (the project, or its resources).
    fn edit(&mut self, key: &str, file: String, client: &Client, l: &Lay, t: f32) {
        // still open from before (you stepped out with F12): go back to it rather than open it twice
        let open = self.agents.iter().find(|a| a.cwd == key && a.run.last() == Some(&file) && a.dying.is_none() && a.status != Status::Exited).map(|a| a.id);
        if let Some(id) = open {
            self.write_in(id, client, l);
            return;
        }
        match crate::structure::editor(|k| std::env::var(k).ok(), crate::structure::installed) {
            Some(mut run) => {
                run.push(file.clone());
                client.send(Cmd::Edit { cwd: key.into(), run });
                self.toast(format!("✎ opening {file}…"), t);
            }
            None => self.toast("No editor found: set $EDITOR, or install nvim", t),
        }
    }

    /// Show editor session `id`, remembering the project or resources view to come back to.
    fn write_in(&mut self, id: u32, client: &Client, l: &Lay) {
        match std::mem::replace(&mut self.mode, Mode::Galaxy) {
            Mode::Planet(v) => self.planet_return = Some(v),
            Mode::Workspace { key, .. } => self.workspace_return = Some(key),
            other => { self.mode = other; return; }
        }
        self.open_comms(id, client, l);
        self.editor = Some(id);
    }

    fn spawn(&mut self, kind: &str, cwd: &Path, client: &Client, t: f32) {
        let cwd = cwd.to_string_lossy().trim_end_matches('/').to_string();
        let cwd = if cwd.is_empty() { "/".into() } else { cwd };
        client.send(Cmd::Spawn { kind: kind.into(), cwd: cwd.clone() });
        self.toast(format!("◆ launching {kind} to {}…", base_name(&cwd)), t);
        self.mode = Mode::Galaxy;
    }
}

// ───────────────────────────────── keys ────────────────────────────────

/// Encode a key press for a terminal application.
fn key_bytes(k: &KeyEvent) -> Option<String> {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let alt = k.modifiers.contains(KeyModifiers::ALT);
    // preserve shifted Enter for the agent's multiline prompt instead of submitting it
    if k.code == KeyCode::Enter && k.modifiers.contains(KeyModifiers::SHIFT) {
        let mods = 2 + if alt { 2 } else { 0 } + if ctrl { 4 } else { 0 };
        return Some(format!("\x1b[13;{mods}u"));
    }
    let s = match k.code {
        KeyCode::Char(c) if ctrl => {
            let b = (c.to_ascii_lowercase() as u8) & 0x1f;
            (b as char).to_string()
        }
        KeyCode::Char(c) => c.to_string(),
        KeyCode::Enter => "\r".into(),
        KeyCode::Backspace => "\x7f".into(),
        KeyCode::Tab => "\t".into(),
        KeyCode::BackTab => "\x1b[Z".into(),
        KeyCode::Esc => "\x1b".into(),
        KeyCode::Up => "\x1b[A".into(),
        KeyCode::Down => "\x1b[B".into(),
        KeyCode::Right => "\x1b[C".into(),
        KeyCode::Left => "\x1b[D".into(),
        KeyCode::Home => "\x1b[H".into(),
        KeyCode::End => "\x1b[F".into(),
        KeyCode::PageUp => "\x1b[5~".into(),
        KeyCode::PageDown => "\x1b[6~".into(),
        KeyCode::Delete => "\x1b[3~".into(),
        KeyCode::Insert => "\x1b[2~".into(),
        KeyCode::F(n @ 1..=4) => format!("\x1bO{}", (b'P' + n - 1) as char),
        _ => return None,
    };
    Some(if alt { format!("\x1b{s}") } else { s })
}

/// Something a world needs from you, and the quick action that deals with it.
pub struct Need {
    /// Short form for the map ("±7"), and the full sentence for cards and menus.
    pub badge: String,
    pub label: String,
    pub col: V3,
    pub act: Option<Act>,
}

pub enum AttentionTarget {
    Anomaly(u64),
    Agent(u32),
    Needs,
    Pr(survey::Pr),
    Deploy,
}

pub struct Attention {
    pub id: String,
    pub world: String,
    pub kind: &'static str,
    pub title: String,
    pub detail: String,
    pub target: AttentionTarget,
    rank: u8,
}

impl App {
    /// Only actionable work, across every charted system; ordinary git dirt is not an alert.
    pub fn attention(&self, w: &World) -> Vec<Attention> {
        let mut rows = Vec::new();
        for a in self.agents.iter().filter(|a| a.kind != "shell" && a.dying.is_none() && a.status.needs_you()) {
            let waiting = a.status == Status::Blocked;
            let title = a.ask.as_ref().filter(|_| waiting).map_or_else(|| {
                if a.title.is_empty() { format!("{} #{} {}", a.kind, a.id, if waiting { "needs your input" } else { "finished work" }) }
                else { a.title.clone() }
            }, |q| q.question.clone());
            let mut detail = format!("{} #{} · {}\n{}", a.kind, a.id, a.status.label(), a.title);
            if let Some(output) = self.outputs.get(&a.id) { detail.push_str(&format!("\n\nLatest terminal output:\n{output}")); }
            if let Some(q) = a.ask.as_ref().filter(|_| waiting) {
                detail.push_str(&format!("\n{}\n{}", q.context.join("\n"), q.question));
                for o in &q.options { detail.push_str(&format!("\n{}: {}", o.key, o.label)); }
            }
            // a finished turn that looks failed or half done comes up before the ordinary finished ones
            let warn = a.outcome.as_ref().and_then(Outcome::warn).filter(|_| !waiting);
            let (kind, rank) = match (waiting, warn) {
                (true, _) => ("Input", 0),
                (_, Some(w)) if w.red => ("Failed?", 2),
                (_, Some(w)) if w.text == "Partly done" => ("Partial?", 3),
                (_, Some(_)) => ("Review?", 3),
                _ => ("Finished", 5),
            };
            if let Some(w) = warn { detail.push_str(&format!("\n{}", w.text)); }
            rows.push(Attention { id: format!("agent:{}", a.id), world: a.cwd.clone(), kind, title, detail, target: AttentionTarget::Agent(a.id), rank });
        }
        for p in &w.planets {
            let here: Vec<_> = self.agents.iter().filter(|a| a.cwd == p.key && a.kind != "shell" && a.dying.is_none()).collect();
            let files: std::collections::BTreeSet<_> = here.iter().flat_map(|a| a.war.iter()).flat_map(|war| war.files.iter().cloned()).collect();
            if !files.is_empty() {
                rows.push(Attention { id: format!("conflict:{}", p.key), world: p.key.clone(), kind: "Conflict", title: "Agents are editing the same files".into(), detail: format!("Choose which agent should have priority.\n{}", files.into_iter().collect::<Vec<_>>().join("\n")), target: AttentionTarget::Needs, rank: 1 });
            }
            let queued = self.missions.iter().filter(|m| m.cwd == p.key && m.state == "queued").count();
            if queued > 0 && !here.iter().any(|a| a.status != Status::Exited) {
                rows.push(Attention { id: format!("uncrewed:{}", p.key), world: p.key.clone(), kind: "Unstaffed", title: format!("{queued} queued missions need an agent"), detail: self.missions.iter().filter(|m| m.cwd == p.key && m.state == "queued").map(|m| m.text.as_str()).collect::<Vec<_>>().join("\n\n"), target: AttentionTarget::Deploy, rank: 4 });
            }
            // Stations share their host's PRs: show each request only once.
            if p.host.is_some() { continue; }
            let Some(s) = self.survey.worlds.get(&p.key) else { continue };
            for (pr, mine) in s.prs.iter().filter(|pr| pr.ci == "fail").map(|pr| (pr, true))
                .chain(s.others.iter().filter(|pr| pr.asks_you).map(|pr| (pr, false))) {
                let freshness = if let Some(error) = &s.prs_error { format!("Cached results · {error}") }
                    else if let Some(at) = s.prs_checked { format!("Checked {} seconds ago", (survey::now() - at).max(0)) }
                    else { "Waiting for GitHub survey".into() };
                rows.push(Attention { id: format!("pr:{}:{}", p.key, pr.number), world: p.key.clone(), kind: if mine { "CI failed" } else { "Review" }, title: format!("#{} {}", pr.number, pr.title), detail: format!("{}\n{}\n{freshness}", if mine { "Your pull request has failing checks." } else { "Your review has been requested." }, pr.title), target: AttentionTarget::Pr(pr.clone()), rank: if mine { 2 } else { 3 } });
            }
        }
        for f in self.anomalies.findings.iter().filter(|f| f.state == crate::anomaly::State::Open && f.kind != "CI") {
            rows.push(Attention { id: format!("anomaly:{}", f.id), world: f.world.clone(), kind: "Anomaly", title: f.title.clone(), detail: f.evidence.clone(), target: AttentionTarget::Anomaly(f.id), rank: f.rank() });
        }
        rows.sort_by(|a, b| (a.rank, &a.world, &a.id).cmp(&(b.rank, &b.world, &b.id)));
        rows
    }

    pub fn attention_selection(&self, rows: &[Attention]) -> usize {
        rows.iter().position(|r| r.id == self.commander).unwrap_or(0)
    }

    fn open_commander(&mut self, w: &World) {
        let rows = self.attention(w);
        let id = rows.get(self.attention_selection(&rows)).map_or(String::new(), |r| r.id.clone());
        if self.commander != id { self.commander_detail = 0; }
        self.commander = id;
        self.mode = Mode::Commander;
    }
}

impl App {
    fn edit_anomalies(&mut self, change: impl FnOnce(&mut crate::anomaly::Book)) {
        let result = match &self.anomaly_path {
            Some(path) => crate::anomaly::edit(path, change),
            None => { change(&mut self.anomalies); Ok(self.anomalies.clone()) }
        };
        match result {
            Ok(book) => { self.anomalies = book; self.anomaly_error.clear(); }
            Err(e) => {
                let msg = format!("Anomalies could not be saved or loaded: {e}");
                if self.anomaly_error != msg { self.say(Ev::Error, msg.clone(), RED); }
                self.anomaly_error = msg;
            }
        }
    }

    /// Reports get a severity from Advisor, a couple at a time, without waiting on it.
    fn score_reports(&mut self) {
        if !self.severity.enabled { return; }
        let scores = self.severity.step(&self.anomalies.findings, crate::severity::ask_advisor);
        if !scores.is_empty() {
            self.edit_anomalies(|book| crate::severity::apply(book, &scores));
        }
    }

    fn refresh_anomalies(&mut self) {
        use crate::anomaly::{Observation, State, Event};
        let mut seen = Vec::new();
        for (path, w) in &self.survey.worlds {
            let host = w.host.as_ref().unwrap_or(path);
            let obs = |key: String, kind: &str, title: String, evidence: String, at: i64, present: bool| Observation {
                key, kind: kind.into(), world: path.clone(), host: host.clone(), title, evidence, at, present,
            };
            if let Some(at) = w.checked {
                seen.push(obs("conflicts".into(), "Git", "Unresolved merge conflicts".into(), format!("git status reports unmerged files:\n{}", w.conflicts.join("\n")), at, !w.conflicts.is_empty()));
                if w.host.is_some() && self.loaded && self.online {
                    let crewed = self.has_agent(path);
                    seen.push(obs("uncrewed".into(), "Moon", "Uncrewed station: worktree has no ship".into(), format!("Branch: {}\nHost: {host}\nNo running agent is assigned here. This does not establish that the worktree is abandoned.", w.branch), at, !crewed));
                }
            }
            if let Some(at) = w.prs_checked.filter(|_| w.prs_error.is_none() && w.host.is_none()) {
                for pr in w.prs.iter().filter(|p| p.ci == "fail" || p.ci == "pass") {
                    seen.push(obs(format!("ci:{}", pr.number), "CI", format!("PR #{} has failing checks", pr.number), format!("{}\nAuthor: {}\nGitHub check rollup: {}", pr.title, pr.author, pr.ci), at, pr.ci == "fail"));
                }
            }
        }
        let missions = self.missions.clone();
        self.edit_anomalies(|book| {
            for o in seen { book.observe(o); }
            for f in &mut book.findings {
                let tag = format!("{} ", f.tag());
                for m in &missions {
                    if m.cwd != f.world || !m.text.starts_with(&tag) || (m.at as i64) < f.first { continue; }
                    if !f.missions.contains(&m.id) {
                        f.missions.push(m.id);
                        f.history.push(Event { at: m.at as i64, note: format!("Investigation mission #{} linked", m.id) });
                        if f.state == State::Open { f.state = State::Investigating; }
                    }
                    if m.state == "done" {
                        let note = format!("Mission #{} finished its turn; finding still needs verification", m.id);
                        if !f.history.iter().any(|h| h.note == note) { f.history.push(Event { at: m.done_at.unwrap_or(m.at) as i64, note }); }
                    }
                }
            }
        });
    }

    pub fn anomaly_count(&self, key: &str, system: bool) -> usize {
        self.anomalies.findings.iter().filter(|f| f.state.active() && if system { f.system == key } else { f.world == key || f.host == key }).count()
    }

    pub fn anomaly_rows(&self) -> Vec<&crate::anomaly::Finding> { self.anomaly_filter.rows(&self.anomalies) }

    fn open_anomalies(&mut self) {
        self.anomaly_filter = crate::anomaly::Filter::default();
        self.anomaly_detail = 0;
        self.mode = Mode::Anomalies { id: self.anomaly_rows().first().map_or(0, |f| f.id), typing: false };
    }

    fn investigate_anomaly(&mut self, id: u64, t: f32) {
        let Some(f) = self.anomalies.findings.iter().find(|f| f.id == id) else { return };
        if !Path::new(&f.world).is_dir() { self.toast("this world's folder is unavailable", t); return; }
        let mut text = Line::default();
        text.set(format!("{} Investigate: {}\n\nWorld: {}\nSource: {}\nObserved evidence:\n{}\n\nInvestigate read-only. Verify whether this still holds and report supporting evidence, possible causes and a concrete next step. Do not fix, commit, merge, push or delete anything. Report uncertainty explicitly.\n\nInclude any additional findings in your reply with their world, evidence and uncertainty. This finding already exists; report its outcome in your reply.", f.tag(), f.title, f.world, crate::anomaly::kind_label(&f.kind), f.evidence));
        let planet = f.world.clone();
        self.anomaly_return = Some(id);
        let launch = !self.has_agent(&planet);
        self.mode = Mode::Brief { planet, text, kind: 0, launch, attachments: vec![], sending: false };
    }
}

fn anomaly_input(app: &mut App, w: &World, l: &Lay, ev: &Event, id: u64, mut typing: bool, t: f32) {
    use crate::anomaly::{State, Filter, KINDS, STATES};
    let ids: Vec<_> = app.anomaly_rows().iter().map(|f| f.id).collect();
    let mut sel = ids.iter().position(|&n| n == id).unwrap_or(0);
    let mut action = None;
    match ev {
        Event::Key(k) if k.kind == KeyEventKind::Release => return,
        Event::Paste(s) if typing => app.anomaly_filter.query.extend(s.chars().filter(|c| !c.is_control())),
        Event::Key(k) if typing => match k.code {
            KeyCode::Esc | KeyCode::Enter => typing = false,
            KeyCode::Backspace => { app.anomaly_filter.query.pop(); }
            KeyCode::Char(c) => app.anomaly_filter.query.push(c),
            _ => {}
        },
        Event::Key(k) => match k.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('A') => { app.mode = Mode::Galaxy; return; }
            KeyCode::Up | KeyCode::Char('k') => sel = sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => sel = (sel + 1).min(ids.len().saturating_sub(1)),
            KeyCode::Home | KeyCode::Char('g') => sel = 0,
            KeyCode::End | KeyCode::Char('G') => sel = ids.len().saturating_sub(1),
            KeyCode::PageUp => app.anomaly_detail = app.anomaly_detail.saturating_sub(4),
            KeyCode::PageDown => app.anomaly_detail = app.anomaly_detail.saturating_add(4),
            KeyCode::Char('/') => typing = true,
            KeyCode::Char('f') => app.anomaly_filter.kind = (app.anomaly_filter.kind + 1) % KINDS.len(),
            KeyCode::Char('v') => app.anomaly_filter.state = (app.anomaly_filter.state + 1) % STATES.len(),
            KeyCode::Char('w') => {
                if app.anomaly_filter.world.take().is_none() {
                    app.anomaly_filter.world = ids.get(sel).and_then(|id| app.anomalies.findings.iter().find(|f| f.id == *id)).map(|f| f.host.clone());
                }
            }
            KeyCode::Char('s') => {
                if app.anomaly_filter.system.take().is_none() {
                    app.anomaly_filter.system = ids.get(sel).and_then(|id| app.anomalies.findings.iter().find(|f| f.id == *id)).map(|f| f.system.clone());
                }
            }
            KeyCode::Backspace => app.anomaly_filter = Filter::default(),
            KeyCode::Enter => action = Some('l'),
            KeyCode::Char(c @ ('t' | 'd' | 'x' | 'r' | 'o')) => action = Some(c),
            _ => {}
        },
        Event::Mouse(m) => match m.kind {
            MouseEventKind::ScrollUp => sel = sel.saturating_sub(1),
            MouseEventKind::ScrollDown => sel = (sel + 1).min(ids.len().saturating_sub(1)),
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(i) = draw::anomaly_hit(l, ids.len(), sel, m.column as i32, m.row as i32) {
                    if i == sel { action = Some('l'); }
                    sel = i;
                }
            }
            _ => {}
        },
        _ => {}
    }
    let rows: Vec<_> = app.anomaly_rows().iter().map(|f| f.id).collect();
    let selected = if rows == ids { rows.get(sel).copied() } else { rows.iter().copied().find(|n| *n == id).or(rows.first().copied()) }.unwrap_or(0);
    if selected != id { app.anomaly_detail = 0; }
    app.mode = Mode::Anomalies { id: selected, typing };
    let Some(f) = app.anomalies.findings.iter().find(|f| f.id == selected) else { return };
    let world = f.world.clone();
    match action {
        Some('t') => app.investigate_anomaly(selected, t),
        Some('l') => {
            if w.planet(&world).is_none() && !Path::new(&world).is_dir() { app.toast("this world's folder is unavailable", t); return; }
            app.history.insert(world.clone(), survey::now().max(0) as u64);
            app.sel = Some(Sel::Planet(world));
            let map = app.world(t, 0.0);
            app.glide_to_sel(&map);
            app.cam.tz = 1.6;
            app.mode = Mode::Galaxy;
        }
        Some(c) => {
            let state = match c { 'd' => State::Deferred, 'x' => State::Dismissed, 'r' => State::Resolved, _ => State::Open };
            app.edit_anomalies(|b| b.set_state(selected, state, survey::now()));
            app.anomaly_detail = 0;
        }
        None => {}
    }
}

impl App {
    pub fn sector_has(&self, sector: &crate::sector::Sector, path: &str) -> bool {
        sector.contains(path, self.survey.worlds.get(path).and_then(|w| w.host.as_deref()))
    }

    pub fn focused_sector(&self) -> Option<&crate::sector::Sector> {
        self.sector_focus.and_then(|id| self.sectors.sectors.iter().find(|s| s.id == id))
    }

    pub fn sector_stats(&self, sector: &crate::sector::Sector) -> SectorStats {
        let mut stats = SectorStats { worlds: sector.worlds.len(), ..Default::default() };
        for a in self.agents.iter().filter(|a| a.dying.is_none() && a.status != Status::Exited && self.sector_has(sector, &a.cwd)) {
            stats.ships += 1;
            match a.status { Status::Working => stats.working += 1, Status::Blocked => stats.blocked += 1, Status::Done => stats.finished += 1, _ => {} }
        }
        for m in self.missions.iter().filter(|m| self.sector_has(sector, &m.cwd)) {
            match m.state.as_str() { "active" | "sent" => stats.missions += 1, "queued" => stats.queued += 1, _ => {} }
        }
        stats.anomalies = self.anomalies.findings.iter().filter(|f| f.state.active() && sector.contains(&f.world, Some(&f.host))).count();
        stats
    }

}

fn commander_input(app: &mut App, w: &World, l: &Lay, client: &Client, ev: &Event) {
    let rows = app.attention(w);
    let mut sel = app.attention_selection(&rows);
    let mut open = false;
    let mut mission = false;
    match ev {
        Event::Key(k) if k.kind != KeyEventKind::Release => match k.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('C') => { app.mode = Mode::Galaxy; return; }
            KeyCode::Up | KeyCode::Char('k') => sel = sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => sel = (sel + 1).min(rows.len().saturating_sub(1)),
            KeyCode::Home | KeyCode::Char('g') => sel = 0,
            KeyCode::End | KeyCode::Char('G') => sel = rows.len().saturating_sub(1),
            KeyCode::PageUp => app.commander_detail = app.commander_detail.saturating_sub(4),
            KeyCode::PageDown => app.commander_detail = app.commander_detail.saturating_add(4),
            KeyCode::Enter => open = true,
            KeyCode::Char('t') => mission = true,
            _ => {}
        },
        Event::Mouse(me) => match me.kind {
            MouseEventKind::ScrollUp => sel = sel.saturating_sub(1),
            MouseEventKind::ScrollDown => sel = (sel + 1).min(rows.len().saturating_sub(1)),
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(i) = draw::commander_hit(l, rows.len(), sel, me.column as i32, me.row as i32) {
                    open = i == sel;
                    sel = i;
                }
            }
            _ => {}
        },
        _ => {}
    }
    let Some(row) = rows.get(sel) else { app.commander.clear(); app.commander_detail = 0; return };
    if app.commander != row.id { app.commander_detail = 0; }
    app.commander = row.id.clone();
    if mission && let AttentionTarget::Pr(pr) = &row.target {
        let mine = app.survey.worlds.get(&row.world).is_some_and(|s| s.prs.iter().any(|p| p.number == pr.number));
        let mut text = Line::default();
        text.set(pr_brief(pr, mine));
        let crewed = app.has_agent(&row.world);
        app.mode = Mode::Brief { planet: row.world.clone(), text, kind: 0, launch: !crewed, attachments: vec![], sending: false };
    } else if open {
        app.sel = Some(Sel::Planet(row.world.clone()));
        match &row.target {
            AttentionTarget::Agent(id) => {
                app.sel = Some(Sel::Agent(*id));
                app.commander_return = true;
                app.open_comms(*id, client, l);
            }
            AttentionTarget::Anomaly(id) => {
                app.open_anomalies();
                app.mode = Mode::Anomalies { id: *id, typing: false };
            }
            AttentionTarget::Needs => app.mode = Mode::Actions { planet: row.world.clone(), sel: 0 },
            AttentionTarget::Deploy => app.mode = Mode::Deploy { planet: row.world.clone(), kind: 0 },
            AttentionTarget::Pr(pr) => client.open_pr(row.world.clone(), pr.number),
        }
    }
}

#[derive(Clone)]
pub enum Act {
    /// Hand the world a mission (queued for a free agent, or with a new ship if none).
    Mission(String),
    /// Open comms with an agent.
    Comms(u32),
    Priority(u32),
}

/// What the ship card offers.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ShipAct {
    Comms,
    Mission,
    Priority,
    Decommission,
}

impl ShipAct {
    pub fn label(self) -> &'static str {
        match self {
            Self::Comms => "open comms",
            Self::Mission => "give its world a mission",
            Self::Priority => "give priority in its border conflict",
            Self::Decommission => "decommission",
        }
    }
}

const AMBER: V3 = v3(1.0, 0.75, 0.3);

/// The colour of a warning badge: red when it looks failed, else amber. Never green.
pub fn warn_color(red: bool) -> V3 { if red { RED } else { AMBER } }

/// What a refit is to put aboard, by design name or role.
pub fn refit_name(r: &RefitState) -> String {
    if !r.spec.design.is_empty() { r.spec.design.clone() } else { Role::parse(&r.role).label().to_string() }
}

/// Can this species be relaunched on its own session? (The daemon has the last word.)

const RED: V3 = v3(1.0, 0.4, 0.3);

/// Points each world has earned, and which events were already counted.
#[derive(serde::Serialize, serde::Deserialize, Default)]
pub struct Prestige {
    pub worlds: HashMap<String, u32>,
    pub counted: std::collections::HashSet<String>,
}

fn prestige_file() -> PathBuf {
    crate::daemon::dirs_state().join("prestige.json")
}

/// Prestige needed for each development level, and its name.
pub const LEVELS: [(u32, &str); 4] = [(0, "outpost"), (4, "colony"), (12, "city world"), (25, "ecumenopolis")];

pub fn level_of(points: u32) -> u8 {
    LEVELS.iter().rposition(|(p, _)| points >= *p).unwrap_or(0) as u8
}

fn history_file() -> PathBuf {
    crate::daemon::dirs_state().join("worlds.json")
}

/// The most worlds kept on the map from history.
const HISTORY_WORLDS: usize = 40;

/// Below this scale, individual ships and worlds no longer have room on screen.
pub const OVERVIEW_ZOOM: f32 = 0.45;
/// Between the galaxy overview and planetary detail, sectors trace their member worlds.
pub const SECTOR_ZOOM: f32 = 1.05;
/// The widest galaxy view, shared by the wheel, keys and automatic fit.
const MIN_ZOOM: f32 = 0.02;
/// Scale change per wheel notch and per ± press; small so each view lingers before the next.
const WHEEL_ZOOM: f32 = 1.07;
const KEY_ZOOM: f32 = 1.14;

/// One sector's territory within a star system; stations belong to their host marker.
pub struct SectorRegion {
    pub id: u64,
    pub system: String,
    pub worlds: Vec<usize>,
    pub hull: Vec<(f32, f32)>,
    pub bounds: (f32, f32, f32, f32),
}

impl SectorRegion {
    pub fn center(&self) -> (f32, f32) { ((self.bounds.0 + self.bounds.2) * 0.5, (self.bounds.1 + self.bounds.3) * 0.5) }
    pub fn contains(&self, p: (f32, f32)) -> bool {
        (0..self.hull.len()).all(|i| {
            let (a, b) = (self.hull[i], self.hull[(i + 1) % self.hull.len()]);
            (b.0 - a.0) * (p.1 - a.1) - (b.1 - a.1) * (p.0 - a.0) >= 0.0
        })
    }
}

impl App {
    pub fn sector_map(&self) -> bool { self.cam.z < SECTOR_ZOOM && (self.cam.z >= OVERVIEW_ZOOM && !self.sectors.sectors.is_empty()) }

    pub fn sector_regions(&self, w: &World) -> Vec<SectorRegion> {
        let mut regions = Vec::new();
        for g in &self.sectors.sectors {
            for s in &w.systems {
                let worlds: Vec<_> = s.planets.iter().copied().filter(|&i| self.sector_has(g, &w.planets[i].key)).collect();
                if worlds.is_empty() { continue; }
                let mut points: Vec<_> = worlds.iter().flat_map(|&i| {
                    let p = &w.planets[i];
                    (0..12).map(move |n| {
                        let a = n as f32 * TAU / 12.0;
                        (p.wpos.0 + (p.r + 16.0) * a.cos(), p.wpos.1 + (p.r + 16.0) * a.sin())
                    })
                }).collect();
                points.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
                let bounds = points.iter().fold((f32::MAX, f32::MAX, f32::MIN, f32::MIN), |(x0, y0, x1, y1), &(x, y)| (x0.min(x), y0.min(y), x1.max(x), y1.max(y)));
                // Rounded hulls hug the worlds instead of enclosing an entire system.
                let mut hull: Vec<(f32, f32)> = Vec::new();
                for reverse in [false, true] {
                    let start = hull.len();
                    for n in 0..points.len() {
                        let p = points[if reverse { points.len() - 1 - n } else { n }];
                        while hull.len() >= start + 2 {
                            let (a, b) = (hull[hull.len() - 2], hull[hull.len() - 1]);
                            if (b.0 - a.0) * (p.1 - a.1) - (b.1 - a.1) * (p.0 - a.0) > 0.0 { break; }
                            hull.pop();
                        }
                        hull.push(p);
                    }
                    hull.pop();
                }
                regions.push(SectorRegion { id: g.id, system: s.key.clone(), worlds, hull, bounds });
            }
        }
        regions
    }
}

/// `s`, cut to `n` chars with an ellipsis.
pub fn clip(s: &str, n: usize) -> String {
    let s = s.lines().next().unwrap_or("");
    if s.chars().count() > n { format!("{}…", s.chars().take(n - 1).collect::<String>()) } else { s.to_string() }
}

/// Hand text to the system clipboard: wl-copy, xclip or pbcopy, else the
/// terminal itself via OSC 52.
fn copy_to_clipboard(text: &str) -> bool {
    use std::process::{Command, Stdio};
    let tools: [&[&str]; 3] = [&["wl-copy"], &["xclip", "-selection", "clipboard"], &["pbcopy"]];
    for tool in tools {
        let Ok(mut child) = Command::new(tool[0]).args(&tool[1..]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else {
            continue;
        };
        let written = child.stdin.take().is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
        // wl-copy and xclip fork their clipboard owner; their parent reports
        // connection errors. Do not call a failed Wayland connection a copy.
        let start = Instant::now();
        let success = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.success(),
                Ok(None) if start.elapsed() < Duration::from_secs(2) => std::thread::sleep(Duration::from_millis(10)),
                _ => { let _ = child.kill(); let _ = child.wait(); break false; }
            }
        };
        if written && success { return true; }
    }
    let mut out = io::stdout();
    write!(out, "\x1b]52;c;{}\x07", base64(text.as_bytes())).and_then(|_| out.flush()).is_ok()
}

fn base64(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for ch in b.chunks(3) {
        let n = ch.iter().enumerate().fold(0u32, |n, (i, &c)| n | (c as u32) << (16 - 8 * i));
        for i in 0..4 {
            s.push(if i <= ch.len() { A[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    s
}

/// Ctrl-] (or F12) leaves the comms window; everything else goes to the agent.
fn is_leave(k: &KeyEvent) -> bool {
    k.code == KeyCode::F(12)
        || (k.modifiers.contains(KeyModifiers::CONTROL) && matches!(k.code, KeyCode::Char(']') | KeyCode::Char('5')))
}

// ─────────────────────────────── main loop ─────────────────────────────

pub fn run() -> io::Result<()> {
    // the daemon must be up before we take over the terminal (it may log)
    crate::daemon::ensure_running()?;
    let stale = crate::daemon::ensure_current();
    let client = Client::start();
    let sound = Sound::start(true);

    let mut out = io::stdout();
    terminal::enable_raw_mode()?;
    execute!(out, terminal::EnterAlternateScreen, cursor::Hide, EnableMouseCapture, EnableBracketedPaste,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES), terminal::Clear(terminal::ClearType::All))?;
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        hook(info);
    }));
    let r = game_loop(&mut out, &client, sound.as_ref(), stale);
    restore();
    r
}

fn restore() {
    let mut o = io::stdout();
    let _ = execute!(o, PopKeyboardEnhancementFlags, DisableBracketedPaste, DisableMouseCapture, style::ResetColor, cursor::Show, terminal::LeaveAlternateScreen);
    let _ = terminal::disable_raw_mode();
}

fn game_loop(o: &mut io::Stdout, client: &Client, sound: Option<&Sound>, stale: Option<String>) -> io::Result<()> {
    let mut app = App::new();
    let visit = crate::daemon::dirs_state().join("visit.json");
    match crate::workspace::Config::load() {
        Ok(c) => { app.workspace = c; app.discover(); }
        Err(e) => app.toast(format!("Cannot read workspace: {e}"), 0.0),
    }
    app.sel = Some(Sel::Planet(crate::workspace::HOME.into()));
    if let Some(e) = stale {
        app.say(Ev::Error, format!("✖ {e}"), v3(1.0, 0.4, 0.3));
    }
    let (c, r) = terminal::size()?;
    let mut fb = Fb::new(c as usize, r as usize);
    let mut out = Out::new(fb.cols * fb.rows);
    let t0 = Instant::now();
    let mut last = t0;
    let budget = Duration::from_micros(1_000_000 / FPS);
    // left-button drag: (start cell, camera at start, moved?)
    let mut drag: Option<((u16, u16), (f32, f32), bool)> = None;
    let mut last_cue = Instant::now() - Duration::from_secs(10);
    let survey = survey::Survey::start();
    let mut surveyed = Instant::now() - Duration::from_secs(10);
    // messages picked up while waiting for the next frame
    let mut pending: Vec<Msg> = Vec::new();
    let mut perf = match crate::perf::Trace::from_env() {
        Ok(t) => t,
        Err(e) => { app.toast(format!("Performance log unavailable: {e}"), 0.0); None }
    };

    loop {
        let now = Instant::now();
        let t = (now - t0).as_secs_f32();
        let dt = (now - last).as_secs_f32().min(0.1);
        last = now;

        if let Some(rx) = &app.discovering && let Ok(projects) = rx.try_recv() {
            app.sectors = app.workspace.sectors(&projects); app.projects = projects; app.discovering = None; app.fitted = false;
        }
        app.route_step();
        let mut cues = Vec::new();
        for m in std::mem::take(&mut pending).into_iter().chain(client.rx.try_iter()) {
            match m {
                Msg::MissionResult(result) => {
                    match result {
                        Ok(()) => {
                            let launched = matches!(app.mode, Mode::Brief { launch: true, .. });
                            app.mode = app.workspace_return.take().map_or_else(|| app.anomaly_return.take().map_or_else(|| app.planet_return.take().map_or(Mode::Galaxy, Mode::Planet), |id| Mode::Anomalies { id, typing: false }), |key| Mode::Workspace { key, sel: 0 });
                            app.toast(if launched { "mission launched" } else { "mission queued" }, t);
                        }
                        Err(e) => {
                            if let Mode::Brief { sending, .. } = &mut app.mode { *sending = false; }
                            app.toast(e, t);
                        }
                    }
                }
                Msg::Agents(list, missions) => {
                    if (!app.loaded || app.missions != missions) && let Err(e) = app.briefing.observe(&visit, &missions) {
                        app.say(Ev::Error, format!("Cannot save the Home briefing: {e}"), v3(1.0, 0.4, 0.3));
                    }
                    app.apply(list, t, &mut cues);
                    app.track(missions, &mut cues);
                }
                Msg::Down(e) => {
                    app.online = false;
                    app.err = e;
                }
                Msg::Screen(id, s) => {
                    // two fetchers may cross in flight; never step back to an older frame of the same view
                    let older = app.screen.as_ref().is_some_and(|(i, o)| *i == id && o.scroll == s.scroll && s.version < o.version);
                    if app.talking_to() == Some(id) && !older {
                        app.screen = Some((id, s));
                    }
                }
                Msg::Editing(id) => {
                    // only if you're still where it was opened from; otherwise it waits under Terminals
                    app.write_in(id, client, &Lay::new(&fb, app.panel));
                }
                Msg::Spawned { id, kind, cwd } => {
                    app.say(Ev::Agent, format!("◆ {kind} launched to {}", base_name(&cwd)), kind_color(&kind)).on(&cwd).by(id);
                    app.sel = Some(Sel::Agent(id));
                    if matches!(app.mode, Mode::Galaxy) {
                        app.open_comms(id, client, &Lay::new(&fb, app.panel));
                    }
                }
                Msg::Error(e) => {
                    app.say(Ev::Error, format!("✖ {e}"), v3(1.0, 0.4, 0.3));
                    app.toast(format!("✖ {e}"), t);
                    cues.push(Cue::Alert);
                }
            }
        }
        app.tick(t, &mut cues);
        if let Some(s) = sound
            && let Some(&c) = cues.iter().min_by_key(|c| c.rank())
            && (c.rank() == 0 || last_cue.elapsed() > Duration::from_secs(3))
        {
            s.play(c);
            last_cue = Instant::now();
        }

        let lay = Lay::new(&fb, app.panel);
        let world = app.world(t, dt);
        for key in std::mem::take(&mut app.fanfares) {
            if let Some(p) = world.planet(&key) {
                let pos = p.wpos;
                app.burst(pos, v3(1.0, 0.85, 0.35), t, 120);
                app.fx.push(Fx::Ring { x: pos.0, y: pos.1, t0: t + 0.3, col: v3(1.0, 0.95, 0.7), speed: 70.0, dur: 1.8 });
                app.toast(format!("♛ {} levelled up", p.name), t);
            }
        }
        if !app.fitted && app.loaded {
            app.fit(&world, &lay);
            (app.cam.x, app.cam.y, app.cam.z) = (app.cam.tx, app.cam.ty, app.cam.tz);
            app.fitted = true;
        }
        for path in std::mem::take(&mut app.rescan) {
            survey.rescan(&path);
            surveyed = Instant::now() - Duration::from_secs(1);
        }
        if surveyed.elapsed() > Duration::from_millis(500) {
            survey.watch(world.planets.iter().filter(|p| p.key != crate::workspace::HOME).map(|p| p.key.clone()).collect());
            let snap = survey.snapshot();
            let mut awards: Vec<(String, String, u32, String)> = Vec::new();
            for (path, w) in &snap.worlds {
                let old = app.survey.worlds.get(path);
                // everything committed again, with agents at work there
                if w.git && w.dirty == 0 && old.is_some_and(|o| o.git && o.dirty > 0) && app.agents.iter().any(|a| &a.cwd == path && a.dying.is_none()) {
                    let n = old.map_or(0, |o| o.dirty);
                    awards.push((path.clone(), format!("clean-{path}-{}", survey::now()), 1, format!("all committed ({n} file{})", if n == 1 { "" } else { "s" })));
                }
                for (n, title) in &w.merged {
                    awards.push((path.clone(), format!("merged-{path}-{n}"), 5, format!("PR #{n} merged: {}", clip(title, 30))));
                }
                for pr in w.prs.iter().filter(|p| p.ci == "pass") {
                    if old.and_then(|o| o.prs.iter().find(|p| p.number == pr.number)).is_some_and(|p| p.ci != "pass") {
                        awards.push((path.clone(), format!("green-{path}-{}", pr.number), 1, format!("CI green on #{}", pr.number)));
                    }
                }
                // structures raised or torn down since the last survey
                if let Some(had) = old.map(|o| o.structures.iter().map(|b| b.kind).collect::<Vec<Kind>>()) {
                    for b in w.structures.iter().filter(|b| !had.contains(&b.kind)) {
                        let k = b.kind;
                        app.say(Ev::World, format!("{} {} raised on {} ({})", k.glyph(), k.name(), base_name(path), b.files.join(", ")), k.color()).on(path);
                        cues.push(Cue::Done);
                        let host = app.moon_host(path).unwrap_or_else(|| path.clone());
                        awards.push((path.clone(), format!("built-{host}-{}", k.name()), 1, format!("{} built ({})", k.name(), k.what())));
                    }
                    for k in had.into_iter().filter(|k| !w.structures.iter().any(|b| b.kind == *k)) {
                        app.say(Ev::World, format!("{} {} torn down on {}", k.glyph(), k.name(), base_name(path)), DIM_LOG).on(path);
                    }
                }
                for pr in &w.prs {
                    let before = app.survey.worlds.get(path).and_then(|o| o.prs.iter().find(|p| p.number == pr.number)).map(|p| p.ci);
                    match (before, pr.ci) {
                        (Some(b), "fail") if b != "fail" => {
                            app.say(Ev::Alert, format!("✖ CI failed on #{} ({}): {}", pr.number, base_name(path), pr.title), v3(1.0, 0.4, 0.3)).on(path);
                            cues.push(Cue::Alert);
                        }
                        (Some(b), "pass") if b != "pass" => {
                            app.say(Ev::Trade, format!("✔ CI green on #{} ({}): {}", pr.number, base_name(path), pr.title), v3(0.4, 0.95, 0.6)).on(path);
                            cues.push(Cue::Done);
                        }
                        (None, _) if app.survey.worlds.contains_key(path) && app.survey.worlds[path].github => {
                            app.say(Ev::Trade, format!("▸ PR #{} docked at the station ({}): {}", pr.number, base_name(path), pr.title), v3(0.6, 0.85, 1.0)).on(path);
                        }
                        _ => {}
                    }
                }
            }
            app.survey = snap;
            app.refresh_anomalies();

            for (path, id, pts, why) in awards {
                app.award(&path, id, pts, &why, &mut cues);
            }
            surveyed = Instant::now();
        }
        app.score_reports();
        // quitting the editor hands you straight back to the file
        if app.editor_quit() {
            app.close_comms(client, &world);
        }
        // a comms target that's gone for good drops you back to the galaxy
        // (a freshly launched agent takes a moment to show up in the list)
        if let Some(id) = app.talking_to()
            && !app.agents.iter().any(|a| a.id == id)
            && app.comms_at.elapsed() > Duration::from_secs(4)
        {
            app.close_comms(client, &world);
        }

        if let Mode::Ship { id, .. } = app.mode
            && app.agent(id).is_none()
        {
            app.mode = Mode::Galaxy;
        }

        while event::poll(Duration::ZERO)? {
            let ev = event::read()?;
            if let Event::Resize(c, r) = ev {
                fb = Fb::new(c as usize, r as usize);
                out = Out::new(fb.cols * fb.rows);
                app.bg_key = (0, 0, 0);
                execute!(o, terminal::Clear(terminal::ClearType::All))?;
                app.fit_comms(client, &Lay::new(&fb, app.panel));
                continue;
            }
            if handle(&mut app, &world, &lay, client, sound, ev, t, &mut drag) {
                if app.talking_to().is_some() {
                    app.close_comms(client, &world);
                }
                return Ok(());
            }
        }

        // camera easing
        let k = 1.0 - (-dt * 6.0).exp();
        app.cam.x = mixf(app.cam.x, app.cam.tx, k);
        app.cam.y = mixf(app.cam.y, app.cam.ty, k);
        app.cam.z = mixf(app.cam.z, app.cam.tz, k);

        let draw_at = perf.as_ref().map(|_| Instant::now());
        draw::frame(&mut fb, &mut app, &world, &lay, t, sound);
        let present_at = perf.as_ref().map(|_| Instant::now());
        out.present(&fb, o)?;
        if let (Some(trace), Some(d), Some(p)) = (&mut perf, draw_at, present_at) {
            let ms = [(d - now).as_secs_f64() * 1000.0, (p - d).as_secs_f64() * 1000.0, p.elapsed().as_secs_f64() * 1000.0];
            if let Err(e) = trace.frame(&app.mode, (fb.cols, fb.rows), ms, || serde_json::json!({
                "zoom": app.cam.z, "planets": world.planets.len(), "agents": app.agents.len(), "effects": app.fx.len(),
                "audio": sound.is_some(), "muted": sound.is_some_and(|s| s.muted.load(Relaxed)),
                "music_muted": sound.is_some_and(|s| s.music_muted.load(Relaxed))
            })) {
                perf = None;
                app.toast(format!("Performance log stopped: {e}"), t);
            }
        }

        let deadline = now + budget;
        if app.talking_to().is_none() {
            if let Some(rest) = deadline.checked_duration_since(Instant::now()) {
                std::thread::sleep(rest);
            }
            continue;
        }
        // in comms, wake at once for a keypress or a fresh screen instead of sleeping out the frame
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || event::poll(left.min(Duration::from_millis(2)))? {
                break;
            }
            let before = pending.len();
            pending.extend(client.rx.try_iter());
            if pending[before..].iter().any(|m| matches!(m, Msg::Screen(..))) {
                break;
            }
        }
    }
}

fn attach_paths(attachments: &mut Vec<Attachment>, paths: &[PathBuf], dir: &Path) -> Result<(), String> {
    if attachments.len() + paths.len() > screenshots::MAX_ATTACHMENTS {
        return Err("Attach up to 8 screenshots per mission".into());
    }
    attachments.extend(screenshots::import(paths, dir)?);
    Ok(())
}

fn paste_brief(text: &mut Line, attachments: &mut Vec<Attachment>, pasted: &str, dir: &Path) -> Result<(), String> {
    if let Some(paths) = screenshots::dropped_paths(pasted) {
        attach_paths(attachments, &paths, dir)
    } else {
        text.paste_lines(pasted);
        Ok(())
    }
}

/// Handle one input event. Returns true to quit.
#[allow(clippy::too_many_arguments)]
/// Navigate the buildings without sending any order until its draft is submitted.
fn planet_input(app: &mut App, l: &Lay, client: &Client, ev: &Event, t: f32) {
    let Mode::Planet(mut v) = std::mem::replace(&mut app.mode, Mode::Galaxy) else { return };
    let g = draw::PlanetLayout::new(l);
    let before = (v.sel, v.file);
    let mut delta: isize = 0;
    let mut edge = None;
    let (mut build, mut comms, mut shell) = (false, false, false);
    // write the selected file in your editor; lay a new one first when asked or when the plot is empty
    let (mut write, mut found) = (false, false);
    match ev {
        Event::Key(k) if k.kind != KeyEventKind::Release => match k.code {
            KeyCode::Esc | KeyCode::Char('q') => { app.mode = Mode::Workspace { key: v.key, sel: 0 }; return; }
            KeyCode::Tab | KeyCode::Right => v.focus = (v.focus + 1) % 3,
            KeyCode::BackTab | KeyCode::Left => v.focus = (v.focus + 2) % 3,
            KeyCode::Up | KeyCode::Char('k') => delta = -1,
            KeyCode::Down | KeyCode::Char('j') => delta = 1,
            KeyCode::PageUp => { v.focus = 2; delta = -(g.preview_rows as isize); }
            KeyCode::PageDown => { v.focus = 2; delta = g.preview_rows as isize; }
            KeyCode::Home | KeyCode::Char('g') => edge = Some(false),
            KeyCode::End | KeyCode::Char('G') => edge = Some(true),
            KeyCode::Char(d @ '1'..='8') => { v.sel = d as usize - '1' as usize; v.focus = 0; }
            KeyCode::Enter if v.focus == 0 && !v.files().is_empty() => v.focus = 1,
            KeyCode::Enter | KeyCode::Char('e') => write = true,
            KeyCode::Char('n') => found = true,
            KeyCode::Char('B') => build = true,
            KeyCode::Char('b') => shell = true,
            KeyCode::Char('c') => comms = true,
            KeyCode::Char('r' | 'R') if k.modifiers.contains(KeyModifiers::CONTROL) => v.refresh(),
            _ => {}
        },
        Event::Mouse(me) => {
            let (x, y) = (me.column as i32, me.row as i32);
            if me.kind == MouseEventKind::Up(MouseButton::Left) && y == 0 && x < 14 { app.mode = Mode::Workspace { key: v.key, sel: 0 }; return; }
            let focus = if y >= g.y && y < l.rows - 2 {
                Some(if x < g.split { 0 } else if y < g.preview_y - 1 { 1 } else { 2 })
            } else { None };
            if let Some(focus) = focus {
                match me.kind {
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                        v.focus = focus;
                        delta = if me.kind == MouseEventKind::ScrollUp { -1 } else { 1 };
                        if focus == 2 { delta *= 3; }
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        v.focus = focus;
                        if focus == 0 {
                            let i = v.sel.saturating_sub(g.buildings - 1) + ((y - g.y) / g.step) as usize;
                            if i < KINDS.len() { v.sel = i; }
                        } else if focus == 1 {
                            let i = v.file.saturating_sub(g.files - 1) + (y - g.y) as usize;
                            if i < v.files().len() { v.file = i; }
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    let max_scroll = v.lines(g.width as usize).len().saturating_sub(g.preview_rows as usize);
    let max = match v.focus { 0 => KINDS.len() - 1, 1 => v.files().len().saturating_sub(1), _ => max_scroll };
    let pos = match v.focus { 0 => &mut v.sel, 1 => &mut v.file, _ => &mut v.scroll };
    *pos = edge.map_or_else(|| pos.saturating_add_signed(delta).min(max), |end| if end { max } else { 0 });
    if before.0 != v.sel { v.file = 0; }
    if before != (v.sel, v.file) { v.read(); }
    if write || found {
        let kind = KINDS[v.sel];
        let file = match v.path() {
            Some(p) if !found => Ok(p),
            _ => kind.found(Path::new(&v.key)).map_err(|e| format!("✖ cannot lay the {}: {e}", kind.name())),
        };
        match file {
            Ok(f) => {
                v.show(&f);
                let key = v.key.clone();
                app.mode = Mode::Planet(v);
                app.edit(&key, f, client, l, t);
            }
            Err(e) => { app.toast(e, t); app.mode = Mode::Planet(v); }
        }
    } else if build {
        let (key, kind) = (v.key.clone(), KINDS[v.sel]);
        app.survey.worlds.entry(key.clone()).or_default().structures = v.built.clone();
        app.planet_return = Some(v);
        app.construct(&key, kind);
    } else if shell {
        // back here once you leave the terminal
        let key = v.key.clone();
        app.planet_return = Some(v);
        app.spawn("shell", Path::new(&key), client, t);
    } else if comms {
        if let Some(id) = app.lead_agent(&v.key) {
            app.planet_return = Some(v);
            app.open_comms(id, client, l);
        } else {
            v.preview = "No ships in orbit. Return to the galaxy and press e to deploy one.".into();
            app.mode = Mode::Planet(v);
        }
    } else { app.mode = Mode::Planet(v); }
}

/// The ordinary actions available on a planet.
#[derive(Clone)]
pub enum WorkAct { Research, Project(String), Finished { project: String, id: u32, at: u64 }, Agent(u32), Launch, Terminal, Task, Files, Edit(Kind, String), Anomalies, Pulls, Root, Add, Refresh }

impl App {
    fn open_research(&mut self) {
        let project = self.sel_planet().filter(|p| p != crate::workspace::HOME);
        self.research.projects = self.projects.clone();
        self.research.open(project); self.mode = Mode::Research;
    }

    fn has_agent(&self, key: &str) -> bool { self.agents.iter().any(|a| a.cwd == key && a.kind != "shell" && a.dying.is_none() && a.status != Status::Exited) }

    fn discover(&mut self) {
        let c = self.workspace.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.discovering = Some(rx);
        std::thread::spawn(move || { let _ = tx.send(c.projects()); });
    }

    fn add_folder(&mut self, path: &Path, t: f32) {
        let result = path.canonicalize().map_err(|e| e.to_string()).and_then(|p| {
            let key = p.to_string_lossy().into_owned();
            let mut c = self.workspace.clone();
            c.hidden.retain(|p| p != &key);
            if !c.folders.contains(&key) { c.folders.push(key.clone()); }
            if !cfg!(test) { c.save().map_err(|e| e.to_string())?; }
            self.workspace = c;
            self.projects.push(key.clone()); self.projects.sort(); self.projects.dedup();
            self.sectors = self.workspace.sectors(&self.projects);
            self.discover();
            self.sel = Some(Sel::Planet(key.clone())); self.mode = Mode::Workspace { key, sel: 0 };
            Ok(())
        });
        if let Err(e) = result { self.toast(e, t); }
    }

    pub fn home_need(&self, key: &str) -> Option<&Agent> {
        self.agents.iter().filter(|a| a.cwd == key && a.kind != "shell" && a.dying.is_none() && a.status.needs_you()).min_by_key(|a| (a.status, a.id))
    }

    fn remove_source(&mut self, root: bool, key: &str, t: f32) {
        if key == crate::workspace::HOME { return; }
        let mut c = self.workspace.clone();
        if root {
            if c.root == key { c.root.clear(); }
            c.roots.retain(|p| p != key);
            for p in self.projects.iter().chain(self.history.keys()).chain(self.agents.iter().map(|a| &a.cwd)) {
                if Path::new(p).starts_with(key) && !c.includes(p) && !c.hidden.contains(p) { c.hidden.push(p.clone()); }
            }
        } else { c.hide(key); }
        if !cfg!(test) && let Err(e) = c.save() { self.toast(format!("Cannot save workspace: {e}"), t); return; }
        self.workspace = c;
        self.projects.retain(|p| !self.workspace.hidden.contains(p));
        self.sectors = self.workspace.sectors(&self.projects);
        self.sector_focus = None; self.fitted = false;
        self.discover();
        self.toast("Removed from the map; files and sessions kept", t);
    }

    pub fn work_group(&self, key: &str, action: &WorkAct) -> String {
        if key != crate::workspace::HOME {
            return match action {
                WorkAct::Agent(id) if self.agent(*id).is_some_and(|a| a.kind == "shell") => "TERMINALS",
                WorkAct::Agent(_) => "AGENTS",
                WorkAct::Edit(..) | WorkAct::Files => "RESOURCES",
                WorkAct::Anomalies | WorkAct::Pulls => "PROJECT",
                _ => "WORK",
            }.into();
        }
        if let WorkAct::Finished { project, .. } = action { return tilde(project); }
        if let WorkAct::Project(key) = action {
            if self.home_need(key).is_some() { return "NEEDS YOU".into(); }
            let folder = parent(key);
            Path::new(&folder).strip_prefix(&self.workspace.root).ok().filter(|p| !p.as_os_str().is_empty())
                .map_or_else(|| tilde(&folder), |p| p.to_string_lossy().into_owned())
        } else { "WORKSPACE".into() }
    }

    pub fn work_rows(&self, w: &World, key: &str) -> Vec<(String, String, WorkAct)> {
        let mut rows = vec![];
        if key == crate::workspace::HOME {
            let mut planets: Vec<_> = w.planets.iter().filter(|p| p.key != crate::workspace::HOME).collect();
            planets.sort_by_key(|p| (self.home_need(&p.key).map_or(2, |a| if a.status == Status::Blocked { 0 } else { 1 }), parent(&p.key), p.name.to_lowercase()));
            for p in planets {
                let mut counts = vec![];
                for (shell, name) in [(false, "ship"), (true, "terminal")] {
                    let n = self.agents.iter().filter(|a| a.cwd == p.key && (a.kind == "shell") == shell && a.dying.is_none()).count();
                    if n > 0 { counts.push(format!("{n} {name}{}", if n == 1 { "" } else { "s" })); }
                }
                let note = self.home_need(&p.key).map_or_else(|| counts.join(" · "), |a| a.ask.as_ref().map_or(a.title.as_str(), |q| q.question.as_str()).into());
                rows.push((p.name.clone(), note, WorkAct::Project(p.key.clone())));
            }
            if !self.briefing.rows.is_empty() {
                let at = rows.iter().position(|(_, _, a)| matches!(a, WorkAct::Project(p) if self.home_need(p).is_none())).unwrap_or(rows.len());
                let completed = self.briefing.rows.iter().filter(|m| !self.workspace.hidden.contains(&m.cwd)).filter_map(|m| {
                    Some((clip(m.text.trim(), 140), tilde(&m.cwd), WorkAct::Finished { project: m.cwd.clone(), id: m.id, at: m.done_at? }))
                });
                rows.splice(at..at, completed);
            }
            rows.push(("Manage sectors and folders".into(), "Add sector roots or remove folders from the map".into(), WorkAct::Root));
            rows.push(("Add a folder".into(), "Any existing or new project folder".into(), WorkAct::Add));
            rows.push(("Refresh projects".into(), if self.discovering.is_some() { "Discovering repositories…".into() } else { "Discover Git projects under all sector roots".into() }, WorkAct::Refresh));
        } else {
            rows.push((if w.planet(key).is_some_and(|p| p.host.is_some()) { "Give this station a task" } else { "Give this planet a task" }.into(), "An available agent here takes it; busy agents finish first".into(), WorkAct::Task));
            rows.push(("Launch an agent from Home".into(), "Claude · Codex · Grok".into(), WorkAct::Launch));
            rows.push(("Open another terminal".into(), "An ordinary shell in this project, kept running when you leave".into(), WorkAct::Terminal));
            let mut sessions: Vec<_> = self.agents.iter().filter(|a| a.cwd == key && a.dying.is_none()).collect();
            sessions.sort_by_key(|a| (a.kind == "shell", !a.status.needs_you(), a.id));
            for a in sessions {
                let label = match a.run.last() {
                    Some(file) if a.kind == "shell" => format!("Editor #{} · {file}", a.id),
                    _ if a.kind == "shell" => format!("Terminal #{}", a.id),
                    _ => format!("{} #{} · {}", a.kind, a.id, a.status.label()),
                };
                let note = if a.kind == "shell" && a.status == Status::Exited { "Exited · x to remove".into() }
                    else { a.ask.as_ref().map_or_else(|| if a.title.is_empty() { "Open the terminal to continue".into() } else { a.title.clone() }, |q| q.question.clone()) };
                rows.push((label, note, WorkAct::Agent(a.id)));
            }
            // the world's structures, each file a row that opens straight in your editor
            let built = self.survey.worlds.get(key).map(|w| w.structures.clone()).unwrap_or_default();
            let files: Vec<(Kind, &String)> = built.iter().flat_map(|b| b.files.iter().map(move |f| (b.kind, f))).collect();
            for &(kind, f) in files.iter().take(RESOURCE_ROWS) {
                let path = if kind == Kind::Academy { format!("{f}/SKILL.md") } else { f.clone() };
                rows.push((f.clone(), format!("{} · {} · Enter to edit", kind.name(), kind.about()), WorkAct::Edit(kind, path)));
            }
            let more = files.len().saturating_sub(RESOURCE_ROWS);
            rows.push(match (files.len(), more) {
                (0, _) => ("Add agent resources".into(), "No AGENTS.md, skills or MCP yet: write a first draft, or brief a ship".into(), WorkAct::Files),
                (_, 0) => ("Browse or add resources".into(), format!("{} of {} kinds standing · skills, subagents, hooks, MCP and more", built.len(), KINDS.len()), WorkAct::Files),
                _ => (format!("All resources · {more} more"), format!("{} files in {} kinds · browse, add or brief a ship", files.len(), built.len()), WorkAct::Files),
            });
            let count = self.anomalies.findings.iter().filter(|f| f.world == key && f.state.active()).count();
            rows.push((format!("Anomalies · {count}"), "Detected problems and reported discoveries".into(), WorkAct::Anomalies));
            let host = self.moon_host(key).unwrap_or_else(|| key.into());
            if self.survey.worlds.get(&host).is_some_and(|s| s.github) {
                rows.push(("Pull requests".into(), "Open this repository's PRs · p".into(), WorkAct::Pulls));
            }
        }
        rows.push(("Research Station".into(), "Investigate better agent workflows · snapshots, trials, evidence".into(), WorkAct::Research));
        rows
    }

    fn work_action(&mut self, action: WorkAct, key: &str, client: &Client, l: &Lay, t: f32) {
        self.workspace_return = None; self.planet_return = None; self.commander_return = false;
        match action {
            WorkAct::Research => self.open_research(),
            WorkAct::Project(key) => { self.sel = Some(Sel::Planet(key.clone())); self.mode = Mode::Workspace { key, sel: 0 }; }
            WorkAct::Finished { project, id, .. } => {
                let world = self.moon_host(&project).unwrap_or(project);
                if let Some(sel) = self.mission_log(&world).iter().position(|(_, m)| m.id == id) {
                    self.mode = Mode::Log { world, sel, open: HashSet::from([id]), from_home: Some(id) };
                }
            }
            WorkAct::Agent(id) => { self.workspace_return = Some(key.into()); self.open_comms(id, client, l); }
            WorkAct::Launch => { self.workspace_return = Some(key.into()); self.mode = Mode::Deploy { planet: key.into(), kind: 0 }; }
            WorkAct::Terminal => { self.workspace_return = Some(key.into()); self.spawn("shell", Path::new(key), client, t); }
            WorkAct::Task => {
                let crewed = self.has_agent(key);
                self.workspace_return = Some(key.into());
                self.mode = Mode::Brief { planet: key.into(), text: Line::default(), kind: 0, launch: !crewed, attachments: vec![], sending: false };
            }
            WorkAct::Files => self.mode = Mode::Planet(PlanetView::new(key.into())),
            WorkAct::Edit(_, file) => self.edit(key, file, client, l, t),
            WorkAct::Anomalies => {
                self.open_anomalies(); self.anomaly_filter.world = Some(key.into());
                self.mode = Mode::Anomalies { id: self.anomaly_rows().first().map_or(0, |f| f.id), typing: false };
            }
            WorkAct::Root => self.mode = Mode::Folders { sel: 0 },
            WorkAct::Add => { let mut path = Line::default(); path.set(if self.workspace.root.is_empty() { format!("{}/", home().display()) } else { format!("{}/", self.workspace.root) }); let comps = complete(&path.s); self.mode = Mode::Colonize(Colonize { path, kind: 0, comps, comp_i: 0, mkdir: false }); }
            WorkAct::Refresh => self.discover(),
            WorkAct::Pulls => self.open_prs(key, t),
        }
    }
}

fn workspace_input(app: &mut App, w: &World, l: &Lay, client: &Client, ev: &Event, t: f32) {
    if let Mode::Folders { sel } = app.mode {
        let sources = app.workspace.sources();
        let mut sel = sel.min(sources.len().saturating_sub(1));
        let layout = draw::FoldersLayout::new(sel, l);
        match ev {
            Event::Key(k) if k.kind != KeyEventKind::Release => match k.code {
                KeyCode::Esc | KeyCode::Char('q' | 'V') => { app.mode = Mode::Workspace { key: crate::workspace::HOME.into(), sel: 0 }; return; }
                KeyCode::Up | KeyCode::Char('k') => sel = sel.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => sel = (sel + 1).min(sources.len().saturating_sub(1)),
                KeyCode::Home | KeyCode::Char('g') => sel = 0,
                KeyCode::End | KeyCode::Char('G') => sel = sources.len().saturating_sub(1),
                KeyCode::PageUp => sel = sel.saturating_sub(layout.page),
                KeyCode::PageDown => sel = (sel + layout.page).min(sources.len().saturating_sub(1)),
                KeyCode::Enter | KeyCode::Char('n') => { app.mode = Mode::Root(Line::default()); return; }
                KeyCode::Delete | KeyCode::Char('x') => if let Some((root, key)) = sources.get(sel) { app.remove_source(*root, key, t); },
                _ => {}
            },
            Event::Mouse(m) => match m.kind {
                MouseEventKind::ScrollUp => sel = sel.saturating_sub(1),
                MouseEventKind::ScrollDown => sel = (sel + 1).min(sources.len().saturating_sub(1)),
                MouseEventKind::Up(MouseButton::Left) if m.row as i32 >= 6 && (m.row as i32) < l.rows - 3 => {
                    let at = layout.start + (m.row as usize - 6) / 2;
                    if at < sources.len() && at < layout.start + layout.page { sel = at; }
                }
                _ => {}
            },
            _ => {}
        }
        app.mode = Mode::Folders { sel: sel.min(app.workspace.sources().len().saturating_sub(1)) }; return;
    }
    if let Mode::Root(text) = &mut app.mode {
        match ev {
            Event::Paste(p) => text.paste_lines(p),
            Event::Key(k) if k.kind != KeyEventKind::Release => match k.code {
                KeyCode::Esc => app.mode = Mode::Folders { sel: 0 },
                KeyCode::Tab => if let Some(p) = complete(&text.s).first() { text.set(p.clone()); },
                KeyCode::Enter => {
                    if text.s.trim().is_empty() { app.toast("Enter a sector root folder", t); return; }
                    let path = expand(text.s.trim());
                    if !path.is_dir() { app.toast("Choose an existing sector root folder", t); return; }
                    let Ok(path) = path.canonicalize() else { app.toast("Cannot read that folder", t); return };
                    let key = path.to_string_lossy().into_owned();
                    let mut c = app.workspace.clone();
                    if !c.discovery_roots().contains(&key.as_str()) {
                        if c.root.is_empty() { c.root = key.clone(); } else { c.roots.push(key.clone()); }
                    }
                    c.hidden.retain(|p| !Path::new(p).starts_with(&key));
                    let result = if cfg!(test) { Ok(()) } else { c.save() };
                    match result {
                        Ok(()) => {
                            app.workspace = c; app.discover();
                            let sel = app.workspace.sources().iter().position(|(root, p)| *root && p == &key).unwrap_or(0);
                            app.mode = Mode::Folders { sel };
                        }
                        Err(e) => app.toast(format!("Cannot save workspace: {e}"), t),
                    }
                }
                _ => { text.key(k); }
            },
            _ => {}
        }
        return;
    }
    let Mode::Workspace { key, sel } = &app.mode else { return };
    let (key, mut sel) = (key.clone(), *sel);
    let rows = app.work_rows(w, &key);
    sel = sel.min(rows.len().saturating_sub(1));
    let layout = draw::WorkspaceLayout::new(app, &rows, &key, sel, l);
    let page = layout.items.len().max(1);
    let mut action = None;
    match ev {
        Event::Key(k) if k.kind != KeyEventKind::Release => match k.code {
            KeyCode::Esc | KeyCode::Char('q') => { app.mode = Mode::Galaxy; return; }
            KeyCode::Up | KeyCode::Char('k') => sel = sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => sel = (sel + 1).min(rows.len().saturating_sub(1)),
            KeyCode::PageUp => sel = sel.saturating_sub(page),
            KeyCode::PageDown => sel = (sel + page).min(rows.len().saturating_sub(1)),
            KeyCode::Home | KeyCode::Char('g') => sel = 0,
            KeyCode::End | KeyCode::Char('G') => sel = rows.len().saturating_sub(1),
            KeyCode::Enter => action = rows.get(sel).map(|r| r.2.clone()),
            KeyCode::Char('n') => action = Some(WorkAct::Add),
            KeyCode::Char('p') if key == crate::workspace::HOME => {
                if let Some((_, _, WorkAct::Project(project))) = rows.get(sel) { app.open_prs(project, t); return; }
            }
            KeyCode::Char('p') => action = Some(WorkAct::Pulls),
            KeyCode::Char('r' | 'R') if k.modifiers.contains(KeyModifiers::CONTROL) => action = Some(WorkAct::Refresh),
            KeyCode::Char('R') => action = Some(WorkAct::Research),
            KeyCode::Char('H') => action = Some(WorkAct::Project(crate::workspace::HOME.into())),
            // on Home, the per-world keys act on the selected project
            KeyCode::Char(c @ ('t' | 'b')) if key == crate::workspace::HOME => {
                if let Some((_, _, WorkAct::Project(project))) = rows.get(sel) { app.work_action(if c == 't' { WorkAct::Task } else { WorkAct::Terminal }, project, client, l, t); return; }
            }
            KeyCode::Char('t') => action = Some(WorkAct::Task),
            KeyCode::Char('e') if key == crate::workspace::HOME => {
                if let Some((_, _, WorkAct::Project(project))) = rows.get(sel) { app.work_action(WorkAct::Launch, project, client, l, t); return; }
            }
            KeyCode::Char('e') => action = Some(WorkAct::Launch),
            KeyCode::Char('V') => action = Some(WorkAct::Root),
            KeyCode::Char('r') if key == crate::workspace::HOME => action = Some(WorkAct::Root),
            KeyCode::Char('b') => action = Some(WorkAct::Terminal),
            KeyCode::Char('a') if key != crate::workspace::HOME => action = Some(WorkAct::Anomalies),
            KeyCode::Char('x') | KeyCode::Delete => match rows.get(sel).map(|r| &r.2) {
                Some(WorkAct::Agent(id)) => { app.workspace_return = Some(key.clone()); app.mode = Mode::Confirm { id: *id }; return; }
                Some(WorkAct::Project(p)) if key == crate::workspace::HOME => app.remove_source(false, p, t),
                _ => {}
            },
            _ => {}
        },
        Event::Mouse(m) => match m.kind {
            MouseEventKind::ScrollUp => sel = sel.saturating_sub(1),
            MouseEventKind::ScrollDown => sel = (sel + 1).min(rows.len().saturating_sub(1)),
            MouseEventKind::Up(MouseButton::Left) if m.column > 0 && (m.column as i32) < layout.width - 1 => {
                if let Some(&(at, _, _)) = layout.items.iter().find(|(_, y, h)| (m.row as i32) >= *y && (m.row as i32) < y + h) {
                    if at == sel { action = rows.get(at).map(|r| r.2.clone()); }
                    sel = at;
                }
            }
            _ => {}
        },
        _ => {}
    }
    app.mode = Mode::Workspace { key: key.clone(), sel };
    if let Some(a) = action { app.work_action(a, &key, client, l, t); }
}

fn handle(
    app: &mut App,
    w: &World,
    l: &Lay,
    client: &Client,
    sound: Option<&Sound>,
    ev: Event,
    t: f32,
    drag: &mut Option<((u16, u16), (f32, f32), bool)>,
) -> bool {
    if matches!(app.mode, Mode::Research) {
        if app.research.input(&ev) { app.mode = Mode::Galaxy; } return false;
    }
    if matches!(app.mode, Mode::Workspace { .. } | Mode::Root(_) | Mode::Folders { .. }) {
        workspace_input(app, w, l, client, &ev, t); return false;
    }
    if matches!(app.mode, Mode::Planet(_)) {
        planet_input(app, l, client, &ev, t);
        return false;
    }

    // ── comms: you're talking to the agent directly
    if let Mode::Comms(id) = app.mode {
        match ev {
            Event::Key(k) if k.kind != KeyEventKind::Release => {
                let page = (l.rows - 4).max(1) as isize;
                if is_leave(&k) {
                    app.close_comms(client, w);
                } else if k.modifiers.contains(KeyModifiers::SHIFT) && k.code == KeyCode::PageUp {
                    app.scroll_by(page, client);
                } else if k.modifiers.contains(KeyModifiers::SHIFT) && k.code == KeyCode::PageDown {
                    app.scroll_by(-page, client);
                } else if let Some(s) = key_bytes(&k) {
                    app.pick = None;
                    app.scroll_by(-(app.scroll as isize), client);
                    client.send(Cmd::Input(id, s));
                }
            }
            Event::Mouse(me) if matches!(me.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown) => {
                let up = me.kind == MouseEventKind::ScrollUp;
                let (mouse, sgr, alt) = app.screen.as_ref().map_or((false, false, false), |(_, s)| (s.mouse, s.sgr, s.alt));
                // inside the box: 1-based terminal coordinates for the agent
                let (x, y) = ((me.column as i32).max(1), (me.row as i32 - 1).max(1));
                if mouse && app.scroll == 0 {
                    // the agent handles the wheel itself
                    let b = if up { 64 } else { 65 };
                    let seq = if sgr {
                        format!("\x1b[<{b};{x};{y}M")
                    } else {
                        let enc = |v: i32| char::from_u32((32 + v).min(255) as u32).unwrap_or(' ');
                        format!("\x1b[M{}{}{}", enc(b), enc(x), enc(y))
                    };
                    client.send(Cmd::Input(id, seq));
                } else if !alt {
                    // our own history; a full-screen app without mouse support has none, and
                    // arrow keys would page through its prompt history, so it gets nothing
                    app.scroll_by(if up { 3 } else { -3 }, client);
                }
            }
            Event::Mouse(me) => app.select(me, l, t),
            Event::Paste(p) => {
                app.pick = None;
                app.scroll_by(-(app.scroll as isize), client);
                client.send(Cmd::Input(id, format!("\x1b[200~{p}\x1b[201~")));
            }
            _ => {}
        }
        return false;
    }

    if let Mode::Anomalies { id, typing } = app.mode {
        anomaly_input(app, w, l, &ev, id, typing, t);
        return false;
    }
    if let Event::Paste(pasted) = &ev {
        if let Mode::Brief { text, attachments, sending: false, .. } = &mut app.mode {
            if let Err(e) = paste_brief(text, attachments, pasted, &screenshots::directory()) {
                app.toast(e, t);
            }
        }
        return false;
    }
    if matches!(app.mode, Mode::Commander) {
        commander_input(app, w, l, client, &ev);
        return false;
    }
    if let Mode::Situation { id, typing } = app.mode {
        situation_input(app, w, l, client, &ev, id, typing, t);
        return false;
    }
    if let Mode::Trade { sel } = app.mode {
        let rows = app.trade_visible_rows(w);
        let max = rows.len().saturating_sub(1);
        let mut selected = sel.min(max);
        let mut activate = false;
        match &ev {
            Event::Key(k) if k.kind != KeyEventKind::Release => match k.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    app.trade_world = None;
                    app.mode = app.trade_return.take().map_or(Mode::Galaxy, |key| Mode::Workspace { key, sel: 0 }); return false;
                }
                KeyCode::Up | KeyCode::Char('k') => selected = selected.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => selected = (selected + 1).min(max),
                KeyCode::Home | KeyCode::Char('g') => selected = 0,
                KeyCode::End | KeyCode::Char('G') => selected = max,
                KeyCode::PageUp => selected = selected.saturating_sub((l.rows - 10).max(1) as usize),
                KeyCode::PageDown => selected = (selected + (l.rows - 10).max(1) as usize).min(max),
                KeyCode::Enter => activate = true,
                KeyCode::Tab | KeyCode::Char('v') => {
                    app.trade_view = app.trade_view.next();
                    selected = 0;
                }
                KeyCode::Char('t') => {
                    app.trade_mission(w, selected);
                    return false;
                }
                _ => {}
            },
            Event::Mouse(me) => match me.kind {
                MouseEventKind::ScrollUp => selected = selected.saturating_sub(1),
                MouseEventKind::ScrollDown => selected = (selected + 1).min(max),
                MouseEventKind::Up(MouseButton::Left) => {
                    if let Some(row) = draw::trade_hit(l, rows.len(), selected, me.column as i32, me.row as i32) {
                        activate = row == selected;
                        selected = row;
                    }
                }
                _ => {}
            },
            _ => {}
        }
        app.mode = Mode::Trade { sel: selected };
        if activate { app.open_trade_row(w, selected, client, t); }
        return false;
    }
    // a click on the mission composer's options picks them
    if let Event::Mouse(me) = &ev
        && me.kind == MouseEventKind::Down(MouseButton::Left)
        && let Mode::Brief { planet, text, attachments, launch, sending: false, .. } = &mut app.mode
    {
        let ships = brief_ships(&app.agents, planet);
        match draw::brief_hit(l, text, attachments.len(), ships.len(), me.column as i32, me.row as i32) {
            Some(draw::BriefHit::Launch) => *launch = true,
            Some(draw::BriefHit::Queue) => {
                *launch = false;
            }
            None => return false,
        }
        return false;
    }
    let Event::Key(k) = ev else {
        if let Event::Mouse(me) = ev
            && !matches!(app.mode, Mode::Brief { .. })
        {
            mouse(app, w, l, client, me, drag, t);
        }
        return false;
    };
    if k.kind == KeyEventKind::Release {
        return false;
    }
    let nk = app.kinds.len().max(1);

    // ── dialogs
    match &mut app.mode {
        Mode::Help => {
            app.mode = Mode::Galaxy;
            return false;
        }
        Mode::Confirm { id } => {
            let id = *id;
            if matches!(k.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                client.send(Cmd::Kill(id));
                if let Some(a) = app.agent(id) {
                    let (msg, cwd) = (format!("✖ decommissioned {} on {}", a.kind, base_name(&a.cwd)), a.cwd.clone());
                    app.say(Ev::Agent, msg, v3(1.0, 0.5, 0.35)).on(&cwd).by(id);
                }
            }
            app.mode = if let Some(key) = app.workspace_return.take() {
                let sel = app.work_rows(w, &key).iter().position(|r| matches!(r.2, WorkAct::Agent(a) if a == id)).unwrap_or(0);
                Mode::Workspace { key, sel }
            } else { Mode::Galaxy };
            return false;
        }
        Mode::Ship { id, sel } => {
            let (id, mut s) = (*id, *sel);
            let acts = app.ship_acts(id);
            let pick = match k.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    app.mode = Mode::Galaxy;
                    None
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    s = s.saturating_sub(1);
                    None
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    s = (s + 1).min(acts.len().saturating_sub(1));
                    None
                }
                KeyCode::Char(d @ '1'..='9') => acts.get(d as usize - '1' as usize).copied(),
                KeyCode::Enter | KeyCode::Char('c') => acts.get(s).copied(),
                KeyCode::Char('t') => Some(ShipAct::Mission),
                KeyCode::Char('x') => Some(ShipAct::Decommission),
                KeyCode::Char('P') if acts.contains(&ShipAct::Priority) => Some(ShipAct::Priority),
                _ => None,
            };
            if let Mode::Ship { sel, .. } = &mut app.mode {
                *sel = s;
            }
            if let Some(a) = pick {
                app.ship_act(id, a, client, l, t);
            }
            return false;
        }
        Mode::Actions { planet, sel } => {
            let (planet, mut s) = (planet.clone(), *sel);
            let acts: Vec<Act> = app.needs(&planet).into_iter().filter_map(|n| n.act).collect();
            let pick = match k.code {
                KeyCode::Esc | KeyCode::Char('r') => {
                    app.mode = Mode::Galaxy;
                    None
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    s = s.saturating_sub(1);
                    None
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    s = (s + 1).min(acts.len().saturating_sub(1));
                    None
                }
                KeyCode::Char(d @ '1'..='9') => acts.get(d as usize - '1' as usize).cloned(),
                KeyCode::Enter => acts.get(s).cloned(),
                _ => None,
            };
            if let Mode::Actions { sel, .. } = &mut app.mode {
                *sel = s;
            }
            if let Some(a) = pick {
                app.act(&planet, a, client, l, t);
            }
            return false;
        }
        Mode::Build { planet, sel } => {
            let (planet, mut s) = (planet.clone(), *sel);
            let pick = match k.code {
                KeyCode::Esc | KeyCode::Char('B') => {
                    app.mode = Mode::Galaxy;
                    None
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    s = s.saturating_sub(1);
                    None
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    s = (s + 1).min(KINDS.len() - 1);
                    None
                }
                KeyCode::Char(d @ '1'..='9') => KINDS.get(d as usize - '1' as usize).copied(),
                KeyCode::Enter => KINDS.get(s).copied(),
                _ => None,
            };
            if let Mode::Build { sel, .. } = &mut app.mode {
                *sel = s;
            }
            if let Some(kind) = pick {
                app.construct(&planet, kind);
            }
            return false;
        }
        Mode::Log { world, sel, open, from_home } => {
            let from_home = *from_home;
            let (world, mut s) = (world.clone(), *sel);
            let mut open = std::mem::take(open);
            let log: Vec<(u32, Option<u32>)> = app.mission_log(&world).iter().map(|(_, m)| (m.id, m.agent)).collect();
            match k.code {
                KeyCode::Esc | KeyCode::Char('L') | KeyCode::Char('q') => app.mode = if let Some(id) = from_home {
                    let key = crate::workspace::HOME.to_string();
                    let sel = app.work_rows(w, &key).iter().position(|r| matches!(r.2, WorkAct::Finished { id: mid, .. } if mid == id)).unwrap_or(0);
                    Mode::Workspace { key, sel }
                } else { Mode::Galaxy },
                KeyCode::Up | KeyCode::Char('k') => s = s.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => s = (s + 1).min(log.len().saturating_sub(1)),
                KeyCode::Home | KeyCode::Char('g') => s = 0,
                KeyCode::End | KeyCode::Char('G') => s = log.len().saturating_sub(1),
                // strike it: a queued mission is called off, a finished one leaves the log
                KeyCode::Char('x') | KeyCode::Delete => {
                    if let Some((id, _)) = log.get(s) {
                        client.send(Cmd::Scrub(*id));
                        app.missions.retain(|m| m.id != *id);
                        app.briefing.rows.retain(|m| m.id != *id);
                        s = s.saturating_sub(1);
                    }
                }
                KeyCode::Enter => {
                    if let Some(&(_, Some(aid))) = log.get(s)
                        && app.agent(aid).is_some()
                    {
                        app.sel = Some(Sel::Agent(aid));
                        app.open_comms(aid, client, l);
                    }
                }
                // expand / collapse: one mission, or all of them
                KeyCode::Char(' ') => {
                    if let Some((id, _)) = log.get(s)
                        && !open.remove(id)
                    {
                        open.insert(*id);
                    }
                }
                KeyCode::Right | KeyCode::Char('l') => open.extend(log.get(s).map(|m| m.0)),
                KeyCode::Left | KeyCode::Char('h') => {
                    if let Some((id, _)) = log.get(s) {
                        open.remove(id);
                    }
                }
                KeyCode::Char('e') => {
                    if open.len() < log.len() {
                        open.extend(log.iter().map(|m| m.0));
                    } else {
                        open.clear();
                    }
                }
                // regroup, keeping the same mission selected
                KeyCode::Char('s') | KeyCode::Tab => {
                    app.log_sort = app.log_sort.next();
                    let id = log.get(s).map(|m| m.0);
                    s = app.mission_log(&world).iter().position(|(_, m)| Some(m.id) == id).unwrap_or(0);
                }
                _ => {}
            }
            if let Mode::Log { sel, open: o, .. } = &mut app.mode {
                *sel = s;
                *o = open;
            }
            return false;
        }
        Mode::Brief { planet, text, kind, launch, attachments, sending, .. } => {
            if *sending { return false; }
            match k.code {
                KeyCode::Esc => {
                    screenshots::discard(attachments);
                    app.mode = app.workspace_return.take().map_or_else(|| app.anomaly_return.take().map_or_else(|| app.planet_return.take().map_or(Mode::Galaxy, Mode::Planet), |id| Mode::Anomalies { id, typing: false }), |key| Mode::Workspace { key, sel: 0 });
                }
                KeyCode::Char('v') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                    let result = if attachments.len() >= screenshots::MAX_ATTACHMENTS {
                        Err("Attach up to 8 screenshots per mission".into())
                    } else { screenshots::clipboard_content(&screenshots::directory()) };
                    match result {
                        Ok(screenshots::Clipboard::Image(image)) => attachments.push(image),
                        Ok(screenshots::Clipboard::Text(value)) => text.paste_lines(&value),
                        Err(e) => app.toast(e, t),
                    }
                }
                KeyCode::Char('x') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                    if let Some(image) = attachments.pop() { screenshots::discard(&[image]); }
                }
                KeyCode::Char('o') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                    if let Some(paths) = screenshots::dropped_paths(&text.s) {
                        match attach_paths(attachments, &paths, &screenshots::directory()) {
                            Ok(()) => *text = Line::default(),
                            Err(e) => app.toast(e, t),
                        }
                    } else { app.toast("Type an image file path, then Ctrl+O to attach it", t); }
                }
                // a new line: Shift/Alt+Enter, or Ctrl+J where the terminal can't tell those apart
                KeyCode::Enter if k.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => text.paste_lines("\n"),
                KeyCode::Char('j') if k.modifiers.contains(KeyModifiers::CONTROL) => text.paste_lines("\n"),
                // ↑↓ move through the lines; past the first or last they pick the species
                KeyCode::Up | KeyCode::Down => {
                    let up = k.code == KeyCode::Up;
                    if !text.vertical(up) {
                        *kind = if up { (*kind + nk - 1) % nk } else { (*kind + 1) % nk };
                        app.route.touched = true;
                    }
                }
                KeyCode::Tab | KeyCode::BackTab => { *launch = !*launch; }
                KeyCode::Enter if !text.s.trim().is_empty() || !attachments.is_empty() => {
                    let prompt = if text.s.trim().is_empty() { "Review the attached screenshots." } else { text.s.trim() };
                    app.route.record(&app.kinds[*kind]);
                    let cmd = Cmd::Mission { cwd: planet.clone(), text: prompt.to_string(), kind: app.kinds[*kind].clone(), launch: *launch, attachments: attachments.clone(), draft: true, role: String::new(), to: None, campaign: None, spec: ShipSpec::default() };
                    *sending = true;
                    client.send(cmd);
                }
                _ => {
                    text.key(&k);
                }
            }
            return false;
        }
        Mode::Deploy { planet, kind } => {
            match k.code {
                KeyCode::Esc => app.mode = app.workspace_return.take().map_or(Mode::Galaxy, |key| Mode::Workspace { key, sel: 0 }),
                KeyCode::Up | KeyCode::Left | KeyCode::Char('k') | KeyCode::Char('h') => *kind = (*kind + nk - 1) % nk,
                KeyCode::Down | KeyCode::Right | KeyCode::Tab | KeyCode::Char('j') | KeyCode::Char('l') => *kind = (*kind + 1) % nk,
                KeyCode::Enter => {
                    let (p, kd) = (planet.clone(), app.kinds[*kind].clone());
                    app.spawn(&kd, Path::new(&p), client, t);
                }
                _ => {}
            }
            return false;
        }
        Mode::Colonize(c) => {
            match k.code {
                KeyCode::Esc => app.mode = Mode::Galaxy,
                KeyCode::Up => c.kind = (c.kind + nk - 1) % nk,
                KeyCode::Down => c.kind = (c.kind + 1) % nk,
                KeyCode::Tab | KeyCode::BackTab => {
                    if !c.comps.is_empty() {
                        if k.code == KeyCode::BackTab {
                            c.comp_i = if c.comp_i == 0 { c.comps.len() - 1 } else { (c.comp_i + c.comps.len() - 2) % c.comps.len() };
                        }
                        let pick = c.comps[c.comp_i % c.comps.len()].clone();
                        c.comp_i += 1;
                        if c.comps.len() == 1 {
                            c.path.set(pick);
                            c.comps = complete(&c.path.s);
                            c.comp_i = 0;
                        } else {
                            c.path.set(pick);
                        }
                        c.mkdir = false;
                    }
                }
                KeyCode::Enter => {
                    let path = expand(c.path.s.trim());
                    if path.is_dir() {
                        app.add_folder(&path, t);
                    } else if path.exists() {
                        app.toast("✖ that's a file, not a folder", t);
                    } else if !c.mkdir {
                        c.mkdir = true;
                    } else {
                        match std::fs::create_dir_all(&path) {
                            Ok(()) => {
                                app.say(Ev::World, format!("◆ charted new world {}", tilde(&path.to_string_lossy())), v3(0.6, 0.9, 1.0)).on(&path.to_string_lossy());
                                app.add_folder(&path, t);
                            }
                            Err(e) => app.toast(format!("✖ {e}"), t),
                        }
                    }
                }
                _ => {
                    if c.path.key(&k) {
                        c.comps = complete(&c.path.s);
                        c.comp_i = 0;
                        c.mkdir = false;
                    }
                }
            }
            return false;
        }
        Mode::Workspace { .. } | Mode::Root(_) | Mode::Folders { .. } | Mode::Research | Mode::Galaxy | Mode::Planet(_) | Mode::Anomalies { .. } | Mode::Commander | Mode::Comms(_) | Mode::Trade { .. } | Mode::Situation { .. } => {}
    }

    if app.sel_planet().as_deref() == Some(crate::workspace::HOME) && matches!(k.code, KeyCode::Char('e' | 't' | 'b' | 'B' | 'L' | 'r' | 'x')) {
        app.mode = Mode::Workspace { key: crate::workspace::HOME.into(), sel: 0 }; return false;
    }
    // ── galaxy
    let rows = app.rows(w);
    let cur = app.sel.as_ref().and_then(|s| rows.iter().position(|r| r == s));
    let pick = |app: &mut App, i: usize| {
        if let Some(s) = rows.get(i) {
            app.sel = Some(s.clone());
            app.glide_to_sel(w);
        }
    };
    let pan = 60.0 / app.cam.z;
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    match k.code {
        KeyCode::Char('q') => return true,
        KeyCode::Char('R') => app.open_research(),
        KeyCode::Char('C') => app.open_commander(w),
        KeyCode::Char('i') => if let Some(Sel::Agent(id)) = app.sel { app.mode = Mode::Ship { id, sel: 0 }; },
        KeyCode::Char('A') => app.open_anomalies(),

        KeyCode::Char('H') => app.mode = Mode::Workspace { key: crate::workspace::HOME.into(), sel: 0 },
        KeyCode::Char('V') => app.mode = Mode::Folders { sel: 0 },
        KeyCode::Char('p') => if let Some(key) = app.sel_planet() { app.open_prs(&key, t); },
        KeyCode::Delete => if let Some(Sel::Planet(key)) = app.sel.clone() { app.remove_source(false, &key, t); },

        KeyCode::Char('c') if ctrl => return true,
        KeyCode::Esc => { app.sel = None; app.sector_focus = None; },
        KeyCode::Down | KeyCode::Char('j') => pick(app, cur.map_or(0, |c| (c + 1).min(rows.len().saturating_sub(1)))),
        KeyCode::Up | KeyCode::Char('k') => pick(app, cur.map_or(0, |c| c.saturating_sub(1))),
        KeyCode::Home | KeyCode::Char('g') => pick(app, 0),
        KeyCode::End | KeyCode::Char('G') => pick(app, rows.len().saturating_sub(1)),
        // comms: the transmission on screen first, so Enter keeps landing on whatever is selected
        KeyCode::Char('c') => match app.transmission().map(|a| a.id).or(match app.sel { Some(Sel::Agent(id)) if app.agent(id).is_some() => Some(id), _ => None }) {
            Some(id) => { app.sel = Some(Sel::Agent(id)); app.open_comms(id, client, l); }
            None => app.toast("select a ship to open comms", t),
        },
        KeyCode::Enter | KeyCode::Char(' ') => app.activate(w, l, client),
        KeyCode::Tab => {
            let alerts: Vec<u32> = rows
                .iter()
                .filter_map(|r| match r {
                    Sel::Agent(id) if app.agent(*id).is_some_and(|a| a.status.needs_you()) => Some(*id),
                    _ => None,
                })
                .collect();
            if alerts.is_empty() {
                app.toast("all quiet across the empire ✓", t);
            } else {
                let at = match app.sel {
                    Some(Sel::Agent(id)) => alerts.iter().position(|&a| a == id).map_or(0, |p| (p + 1) % alerts.len()),
                    _ => 0,
                };
                app.sel = Some(Sel::Agent(alerts[at]));
                app.glide_to_sel(w);
                app.cam.tz = app.cam.tz.max(1.6);
            }
        }
        KeyCode::Char(d @ '1'..='9') if app.transmission().is_some() => {
            let a = app.transmission().unwrap();
            let (id, kind, planet, cwd) = (a.id, a.kind.clone(), base_name(&a.cwd), a.cwd.clone());
            let opts = a.ask.as_ref().map(|q| q.options.clone()).unwrap_or_default();
            if let Some(o) = opts.get(d as usize - '1' as usize) {
                client.send(Cmd::Answer(id, o.key.clone()));
                app.say(Ev::Mission, format!("➤ {kind} on {planet}: {}", o.label), v3(0.6, 0.85, 1.0)).on(&cwd).by(id);
                app.toast(format!("orders sent: {}", o.label), t);
            }
        }
        KeyCode::Char('n') => app.work_action(WorkAct::Add, crate::workspace::HOME, client, l, t),
        KeyCode::Char('r') => match app.sel_planet() {
            Some(p) if app.needs(&p).iter().any(|n| n.act.is_some()) => app.mode = Mode::Actions { planet: p, sel: 0 },
            Some(p) => app.toast(format!("{} needs nothing from you right now ✓", base_name(&p)), t),
            None => app.toast("select a world to see what it needs", t),
        },
        KeyCode::Char('B') => match app.sel_planet() {
            Some(p) => app.mode = Mode::Build { planet: p, sel: 0 },
            None => app.toast("select a world to see its structures and build more", t),
        },
        KeyCode::Char('L') => match app.sel_planet() {
            // a station's log is its world's, so the family's work reads together
            Some(p) => app.mode = Mode::Log { world: app.moon_host(&p).unwrap_or(p), sel: 0, open: HashSet::new(), from_home: None },
            None => app.toast("select a world to see its mission log", t),
        },
        KeyCode::Char('S') => app.mode = Mode::Situation { id: app.log.front().map_or(0, |e| e.id), typing: false },
        KeyCode::Char('t') if app.sel_planet().as_deref() == Some(crate::workspace::HOME) => app.mode = Mode::Workspace { key: crate::workspace::HOME.into(), sel: 0 },
        KeyCode::Char('t') => match app.sel_planet() {
            Some(planet) => {
                // queue it if someone's there to take it, otherwise send a ship
                let crewed = app.has_agent(&planet);
                app.mode = Mode::Brief { planet, text: Line::default(), kind: 0, launch: !crewed, attachments: Vec::new(), sending: false };
            }
            None => app.toast("select a world to give it a mission", t),
        },
        // a fresh shell on the selected world, opened as soon as it's up
        KeyCode::Char('b') => match app.sel_planet() {
            Some(p) => app.spawn("shell", Path::new(&p), client, t),
            None => app.toast("select a world to open a terminal there", t),
        },
        KeyCode::Char('T') => {
            // strike finished missions on the selected world from the log
            if let Some(p) = app.sel_planet() {
                for m in app.missions.iter().filter(|m| m.cwd == p && m.state == "done") {
                    client.send(Cmd::Scrub(m.id));
                }
            }
        }
        KeyCode::Char('e') if app.sel_planet().as_deref() == Some(crate::workspace::HOME) => app.mode = Mode::Workspace { key: crate::workspace::HOME.into(), sel: 0 },
        KeyCode::Char('e') => match app.sel_planet() {
            Some(planet) => app.mode = Mode::Deploy { planet, kind: 0 },
            None => app.toast("select a planet first, or press n to colonize a new one", t),
        },
        KeyCode::Char('x') => match app.sel.clone() {
            Some(Sel::Agent(id)) if app.agent(id).is_some() => app.mode = Mode::Confirm { id },
            Some(Sel::Planet(key)) => app.remove_source(false, &key, t),
            _ => app.toast("select a ship to decommission or a planet to remove", t),
        },
        KeyCode::Char('w') => app.cam.ty -= pan,
        KeyCode::Char('s') => app.cam.ty += pan,
        KeyCode::Char('a') | KeyCode::Left => app.cam.tx -= pan,
        KeyCode::Char('d') | KeyCode::Right => app.cam.tx += pan,
        KeyCode::Char('+') | KeyCode::Char('=') => {
            app.cam.tz = (app.cam.tz * KEY_ZOOM).min(6.0);
            if app.cam.tz >= 3.0 && let Some(Sel::Planet(k)) = app.sel.clone() {
                app.mode = Mode::Workspace { key: k, sel: 0 };
            }
        }
        KeyCode::Char('-') | KeyCode::Char('_') => app.cam.tz = (app.cam.tz / KEY_ZOOM).max(MIN_ZOOM),
        KeyCode::Char('z') => app.fit(w, l),
        KeyCode::Char('f') => {
            if matches!(app.sel, Some(Sel::Sector(_, _))) {
                app.activate(w, l, client);
            } else if let Some(Sel::Planet(k)) = app.sel.clone() {
                app.mode = Mode::Workspace { key: k, sel: 0 };
            } else {
                app.glide_to_sel(w);
                app.cam.tz = 2.4;
            }
        }
        KeyCode::Char('o') => {
            app.panel = !app.panel;
            app.bg_key = (0, 0, 0);
        }
        KeyCode::Char('M') => {
            if let Some(s) = sound {
                let muted = !s.music_muted.fetch_xor(true, Relaxed);
                app.toast(if muted { "music muted" } else { "music on" }, t);
            }
        }
        KeyCode::Char('m') => {
            if let Some(s) = sound {
                let muted = !s.muted.fetch_xor(true, Relaxed);
                app.toast(if muted { "comms chatter muted" } else { "comms chatter on" }, t);
            }
        }
        KeyCode::Char('?') => app.mode = Mode::Help,
        _ => {}
    }
    false
}

/// Keys and clicks in the situation log view.
#[allow(clippy::too_many_arguments)]
fn situation_input(app: &mut App, w: &World, l: &Lay, client: &Client, ev: &Event, id: u64, mut typing: bool, t: f32) {
    let ids: Vec<u64> = app.situation().iter().map(|e| e.id).collect();
    let max = ids.len().saturating_sub(1);
    let at = ids.iter().position(|&i| i == id).unwrap_or(0);
    let mut sel = at;
    let page = (l.rows - 20).max(1) as usize;
    let (mut go, mut comms) = (false, false);
    match ev {
        Event::Key(k) if k.kind == KeyEventKind::Release => {}
        // the search line takes every key until it's done
        Event::Key(k) if typing => match k.code {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Down | KeyCode::Up | KeyCode::Tab => typing = false,
            KeyCode::Backspace => {
                app.sit.query.pop();
            }
            KeyCode::Char(c) => app.sit.query.push(c),
            _ => {}
        },
        Event::Key(k) => match k.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('S') => {
                app.mode = Mode::Galaxy;
                return;
            }
            KeyCode::Up | KeyCode::Char('k') => sel = sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => sel = (sel + 1).min(max),
            KeyCode::Home | KeyCode::Char('g') => sel = 0,
            KeyCode::End | KeyCode::Char('G') => sel = max,
            KeyCode::PageUp => sel = sel.saturating_sub(page),
            KeyCode::PageDown => sel = (sel + page).min(max),
            KeyCode::Char('/') => typing = true,
            // one kind of news: by number, or cycling through them
            KeyCode::Char('0') => app.sit.kind = None,
            KeyCode::Char(d @ '1'..='7') => {
                let k = Ev::ALL[d as usize - '1' as usize];
                app.sit.kind = (app.sit.kind != Some(k)).then_some(k);
            }
            KeyCode::Char('f') | KeyCode::Tab | KeyCode::BackTab => {
                let i = app.sit.kind.and_then(|k| Ev::ALL.iter().position(|&e| e == k)).map_or(0, |i| i + 1);
                let n = Ev::ALL.len() + 1;
                let i = if k.code == KeyCode::BackTab { (i + n - 1) % n } else { (i + 1) % n };
                app.sit.kind = i.checked_sub(1).map(|i| Ev::ALL[i]);
            }
            // just the selected entry's world (and its stations), or every world again
            KeyCode::Char('w') => {
                if app.sit.world.take().is_none() {
                    let world = app.log.iter().find(|e| e.id == id).and_then(|e| e.world.clone());
                    match world {
                        Some(p) => app.sit.world = Some(app.moon_host(&p).unwrap_or(p)),
                        None => app.toast("this entry isn't about a world", t),
                    }
                }
            }
            KeyCode::Backspace => app.sit = SitFilter::default(),
            KeyCode::Enter => go = true,
            KeyCode::Char('c') => comms = true,
            _ => {}
        },
        Event::Mouse(me) => match me.kind {
            MouseEventKind::ScrollUp => sel = sel.saturating_sub(1),
            MouseEventKind::ScrollDown => sel = (sel + 1).min(max),
            MouseEventKind::Up(MouseButton::Left) => match draw::situation_hit(app, l, at, me.column as i32, me.row as i32) {
                Some(draw::SitHit::Row(i)) => {
                    go = i == sel;
                    sel = i;
                }
                Some(draw::SitHit::Kind(k)) => app.sit.kind = k,
                None => {}
            },
            _ => {}
        },
        _ => {}
    }
    // a changed filter keeps the same entry if it's still shown
    let list: Vec<u64> = app.situation().iter().map(|e| e.id).collect();
    let id = if list != ids { list.iter().copied().find(|&i| i == id).or(list.first().copied()) } else { ids.get(sel).copied() };
    let id = id.unwrap_or(0);
    app.mode = Mode::Situation { id, typing };
    let Some(e) = app.log.iter().find(|e| e.id == id) else { return };
    let (agent, world) = (e.agent.filter(|&a| app.agent(a).is_some()), e.world.clone().filter(|p| w.planet(p).is_some()));
    if comms {
        match agent {
            Some(a) => {
                app.sel = Some(Sel::Agent(a));
                app.open_comms(a, client, l);
            }
            None => app.toast("no agent to talk to here: it has left", t),
        }
    } else if go {
        app.sel = match (agent, world) {
            (Some(a), _) => Some(Sel::Agent(a)),
            (None, Some(p)) => Some(Sel::Planet(p)),
            _ => return app.toast("nothing to go to: its world and agent are gone", t),
        };
        app.mode = Mode::Galaxy;
        app.glide_to_sel(w);
    }
}

fn mouse(app: &mut App, w: &World, l: &Lay, client: &Client, me: event::MouseEvent, drag: &mut Option<((u16, u16), (f32, f32), bool)>, t: f32) {
    let (mc, mr) = (me.column, me.row);
    let px = (mc as f32 * 2.0 + 1.0, mr as f32 * 4.0 + 2.0);
    let in_panel = l.pw > 0 && mc as i32 >= l.cols - l.pw;
    match me.kind {
        MouseEventKind::ScrollUp if !in_panel => {
            let hit = pick_at(app, w, l, px);
            app.zoom_at(l, WHEEL_ZOOM, px);
            if app.cam.z >= 3.0 && let Some(Sel::Planet(k)) = hit {
                app.sel = Some(Sel::Planet(k.clone()));
                app.mode = Mode::Workspace { key: k, sel: 0 };
            }
        }
        MouseEventKind::ScrollDown if !in_panel => app.zoom_at(l, 1.0 / WHEEL_ZOOM, px),
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => draw::panel_scroll(app, w, l, mr as i32, if me.kind == MouseEventKind::ScrollUp { -3 } else { 3 }),
        MouseEventKind::Down(MouseButton::Left) => *drag = Some(((mc, mr), (app.cam.x, app.cam.y), false)),
        MouseEventKind::Drag(MouseButton::Left) => {
            if let Some(((c0, r0), (x0, y0), moved)) = drag.as_mut() {
                let (dx, dy) = ((mc as f32 - *c0 as f32) * 2.0, (mr as f32 - *r0 as f32) * 4.0);
                if dx.abs() + dy.abs() > 2.0 {
                    *moved = true;
                }
                if *moved && !in_panel {
                    app.cam.x = *x0 - dx / app.cam.z;
                    app.cam.y = *y0 - dy / app.cam.z;
                    (app.cam.tx, app.cam.ty) = (app.cam.x, app.cam.y);
                }
            }
        }
        MouseEventKind::Up(MouseButton::Left) if matches!(app.mode, Mode::Ship { .. }) => {
            drag.take();
            let Mode::Ship { id, .. } = app.mode else { return };
            match draw::ship_hit(app, id, l, mc as i32, mr as i32) {
                Some(Some(i)) => {
                    if let Some(&a) = app.ship_acts(id).get(i) {
                        app.ship_act(id, a, client, l, t);
                    }
                }
                Some(None) => {}
                None => app.mode = Mode::Galaxy,
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            let was_drag = drag.take().is_some_and(|d| d.2);
            if was_drag {
                return;
            }
            if let Some(key) = draw::pr_marker_hit(app, w, l, mc as i32, mr as i32, t) {
                app.sel = Some(Sel::Planet(key.clone())); app.open_prs(&key, t); return;
            }
            if mr as i32 == l.rows - 1 && (mc as usize) < draw::commander_button(app, w).chars().count() {
                app.open_commander(w);
                return;
            }
            if in_panel && let Some(id) = draw::panel_log_hit(app, w, l, mr as i32) {
                // show it even if the view's filters would hide it
                if !app.situation().iter().any(|e| e.id == id) {
                    app.sit = SitFilter::default();
                }
                app.mode = Mode::Situation { id, typing: false };
                return;
            }
            let hit = if in_panel { draw::panel_hit(app, w, l, mr as i32) } else { pick_at(app, w, l, px) };
            if let Some(h) = hit {
                if h == Sel::Research { app.open_research(); return; }
                if h == Sel::GitHub {
                    app.sel = Some(h);
                    app.open_station();
                    return;
                }
                if app.sel.as_ref() == Some(&h) {
                    app.activate(w, l, client);
                } else {
                    app.sel = Some(h);
                    if !in_panel {
                        return;
                    }
                    app.glide_to_sel(w);
                }
            }
        }
        _ => {}
    }
}

/// Pick visible objects and labels at the current map scale; ships lead in close-up.
fn pick_at(app: &App, w: &World, l: &Lay, (px, py): (f32, f32)) -> Option<Sel> {
    let z = app.cam.z;
    let (rx, ry) = l.to_screen(&app.cam, research_pos(w));
    let research_label = px >= rx-12.0 && px < rx+24.0 && py >= ry+16.0 && py < ry+20.0;
    let dist = |p: (f32, f32)| {
        let (sx, sy) = l.to_screen(&app.cam, p);
        ((sx - px).powi(2) + (sy - py).powi(2)).sqrt()
    };
    let nearest = |c: Vec<(f32, f32, Sel)>| c.into_iter().filter(|(d, r, _)| d < r).min_by(|a, b| a.0.total_cmp(&b.0)).map(|c| c.2);
    if z < OVERVIEW_ZOOM && !app.sector_map() {
        // Only the visible system and station markers are targets at this scale.
        let mut nodes: Vec<_> = w.systems.iter().map(|s| (dist(s.wpos), 8.0, Sel::Sys(s.key.clone()))).collect();
        nodes.push((dist(research_pos(w)), 12.0, Sel::Research));
        if let Some(p) = w.station { nodes.push((dist(p), 8.0, Sel::GitHub)); }
        return nearest(nodes).or_else(|| research_label.then_some(Sel::Research)).or_else(|| draw::overview_labels(app, w, l).into_iter().find_map(|label| {
            let width = label.lines.iter().map(|(s, _)| s.chars().count()).max().unwrap_or(0) as f32;
            (px >= label.col as f32 * 2.0 && px < (label.col as f32 + width) * 2.0
                && py >= label.row as f32 * 4.0 && py < (label.row as f32 + label.lines.len() as f32) * 4.0).then_some(label.target)
        }));
    }
    if app.sector_map() {
        let mut nodes: Vec<_> = w.planets.iter().filter(|p| p.host.is_none()).map(|p| (dist(p.wpos), 5.0, Sel::Planet(p.key.clone()))).collect();
        nodes.extend(w.systems.iter().map(|s| (dist(s.wpos), 5.0, Sel::Sys(s.key.clone()))));
        nodes.push((dist(research_pos(w)), 12.0, Sel::Research));
        if let Some(p) = w.station { nodes.push((dist(p), 8.0, Sel::GitHub)); }
        return nearest(nodes).or_else(|| research_label.then_some(Sel::Research)).or_else(|| draw::sector_labels(app, w, l).into_iter().find_map(|label| {
            let width = label.lines.iter().map(|(s, _)| s.chars().count()).max().unwrap_or(0) as f32;
            (px >= label.col as f32 * 2.0 && px < (label.col as f32 + width) * 2.0
                && py >= label.row as f32 * 4.0 && py < (label.row as f32 + label.lines.len() as f32) * 4.0).then_some(label.target)
        })).or_else(|| {
            let p = ((px - l.vw * 0.5) / z + app.cam.x, (py - l.vy0 - l.vh * 0.5) / z + app.cam.y);
            app.sector_regions(w).into_iter().find(|r| r.contains(p)).map(|r| Sel::Sector(r.id, r.system))
        });
    }
    let ships = app.agents.iter().filter(|a| a.dying.is_none()).map(|a| (dist(a.wpos), 6.0 * z.clamp(0.7, 2.2), Sel::Agent(a.id))).collect();
    let planets = w.planets.iter().map(|p| (dist(p.wpos), (p.r * z).max(4.0) + 3.0, Sel::Planet(p.key.clone()))).collect();
    let stars = w.systems.iter().map(|s| (dist(s.wpos), (9.0 * z).max(4.0) + 4.0, Sel::Sys(s.key.clone()))).collect();
    nearest(ships).or_else(|| nearest(planets)).or_else(|| nearest(stars)).or_else(|| {
        let station = w.station?;
        let (c, r, label) = draw::station_label(app, w, l)?;
        let label_hit = px >= c as f32 * 2.0 && px < (c + label.chars().count() as i32) as f32 * 2.0
            && py >= r as f32 * 4.0 && py < (r + 1) as f32 * 4.0;
        (dist(station) < (13.0 * z).max(5.0) * 2.2 + 3.0 || label_hit).then_some(Sel::GitHub)
    }).or_else(|| (dist(research_pos(w)) < 12.0 || research_label).then_some(Sel::Research))
}

#[cfg(test)]
mod screenshot_tests {
    use super::*;

    #[test]
    fn mission_paste_keeps_text_and_imports_dropped_images() {
        let dir = std::env::temp_dir().join(format!("empire-mission-paste-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("screen shot.png");
        std::fs::write(&source, b"\x89PNG\r\n\x1a\nfixture").unwrap();
        let mut text = Line::default();
        text.set("Fix æ layout".into());
        text.cur = 5;
        let mut images = Vec::new();
        paste_brief(&mut text, &mut images, "new\r\n", &dir.join("stored")).unwrap();
        assert_eq!(text.s, "Fix ænew\n layout");
        paste_brief(&mut text, &mut images, &format!("'{}'", source.display()), &dir.join("stored")).unwrap();
        assert_eq!(images.len(), 1);
        assert_eq!(text.s, "Fix ænew\n layout");
        assert_ne!(images[0].path, source.to_str().unwrap());
        let original = images.clone();
        assert!(paste_brief(&mut text, &mut images, "/missing/shot.png", &dir).is_err());
        assert_eq!(images, original);
        screenshots::discard(&images);
        assert!(!Path::new(&images[0].path).exists());
        assert!(source.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn mission_composer_keeps_controls_visible_with_eight_images() {
        let mut app = App::new();
        let attachments = (0..8).map(|i| Attachment { name: format!("screen-{i}.png"), path: format!("/saved/{i}.png") }).collect();
        let mut text = Line::default();
        text.set("Fix the spacing".into());
        app.mode = Mode::Brief { planet: "/world".into(), text, kind: 0, launch: false, attachments, sending: false };
        let world = World { systems: vec![], planets: vec![], lanes: vec![], station: None };
        let mut fb = Fb::new(80, 24);
        let layout = Lay::new(&fb, false);
        crate::draw::frame(&mut fb, &mut app, &world, &layout, 1.0, None);
        let rows: Vec<String> = fb.txt.chunks(fb.cols).map(|row| row.iter().map(|c| c.map_or(' ', |c| c.ch)).collect()).collect();
        assert!(rows.iter().any(|r| r.contains("8 total")));
        assert!(rows.iter().any(|r| r.contains("screen-7.png")));
        assert!(rows.iter().any(|r| r.contains("Next available agent")));
        assert!(rows.iter().any(|r| r.contains("Ctrl+V") && r.contains("Ctrl+X")));
        assert!(rows.iter().any(|r| r.contains("Enter send")));
    }
}

#[cfg(test)]
mod top_bar_tests {
    use super::*;

    #[test]
    fn status_bar_keeps_connection_and_complete_fleet_counts_when_narrow() {
        let mut app = App::new();
        for id in 1..=16 {
            let mut a = ship_card_tests::ship(id, false);
            a.cwd = format!("/fleet/system{}/world{id}", id % 4);
            a.status = if id == 1 { Status::Blocked } else { Status::Idle };
            app.agents.push(a);
        }
        app.mode = Mode::Comms(1);
        app.survey.limits = vec![
            survey::Limit { who: "claude", window: "wk".into(), used: 50.0, resets: Some(survey::now() + 86400) },
            survey::Limit { who: "codex", window: "wk".into(), used: 52.0, resets: Some(survey::now() + 86400) },
        ];
        let w = app.world(1.0, 0.0);
        for online in [true, false] {
            app.online = online;
            for cols in 40..=220 {
                let mut fb = Fb::new(cols, 12); let l = Lay::new(&fb, false);
                draw::frame(&mut fb, &mut app, &w, &l, 1.0, None);
                let row: String = fb.txt[..cols].iter().map(|c| c.map_or(' ', |c| c.ch)).collect();
                assert!(row.contains(if online { "●" } else { "○" }), "connection lost at {cols}: {row}");
                assert!(row.contains("16 agents"), "fleet count lost at {cols}: {row}");
                assert!(row.contains(&format!("{}1", Status::Blocked.glyph(1.0))), "attention lost at {cols}: {row}");
                assert!(row.contains(&format!("  {} ", if online { "●" } else { "○" })), "connection needs breathing room: {row}");
                if cols >= 80 {
                    assert!(row.contains("CLAUDE") && row.contains("50%") && row.contains("CODEX") && row.contains("52%"), "usage lost at {cols}: {row}");
                }
                if cols == 220 { assert!(row.contains(&format!("{} systems", w.systems.len())) && row.contains(&format!("{} worlds", w.planets.len())) && row.contains("▰") && row.contains("↻"), "wide detail lost: {row}"); }
                if online && [40, 60, 80, 120, 220].contains(&cols) { println!("{cols}: {row}"); }
            }
        }
    }

    #[test]
    fn status_bar_handles_missing_usage_and_compacts_multiple_windows() {
        let mut app = App::new(); app.mode = Mode::Comms(0); app.cam.z = 0.7;
        let w = app.world(1.0, 0.0);
        for cols in 20..=100 {
            let mut fb = Fb::new(cols, 12); let l = Lay::new(&fb, false);
            draw::frame(&mut fb, &mut app, &w, &l, 1.0, None);
            let row: String = fb.txt[..cols].iter().map(|c| c.map_or(' ', |c| c.ch)).collect();
            assert!(if cols < 100 { row.ends_with("○ offline ") } else { row.contains("○ daemon") }, "offline status lost at {cols}: {row}");
            assert!(!row.contains('%'));
        }
        app.cam.z = 1.0;
        app.survey.limits = vec![
            survey::Limit { who: "claude", window: "5h".into(), used: 95.0, resets: None },
            survey::Limit { who: "claude", window: "wk".into(), used: 20.0, resets: None },
            survey::Limit { who: "codex", window: "wk".into(), used: 52.0, resets: None },
        ];
        let mut fb = Fb::new(80, 12); let l = Lay::new(&fb, false);
        draw::frame(&mut fb, &mut app, &w, &l, 1.0, None);
        let row: String = fb.txt[..80].iter().map(|c| c.map_or(' ', |c| c.ch)).collect();
        assert!(row.contains("CLAUDE 5h 95%") && row.contains("CODEX wk 52%"), "tightest allowances must survive: {row}");
        assert!(!row.contains("20%"), "compact usage should show the tightest window: {row}");
    }
}

#[cfg(test)]
mod overview_tests {
    use super::*;

    #[test]
    fn middle_zoom_reveals_sectors_and_does_not_pick_hidden_ships() {
        let (mut app, w, l) = fixture();
        let id = app.sectors.create("Orion").unwrap();
        app.sectors.toggle(id, "/empire/api").unwrap();
        app.sectors.toggle(id, "/empire/web").unwrap();
        app.cam.z = 0.7;
        (app.cam.x, app.cam.y) = w.systems[0].wpos;
        let mut fb = Fb::new(100, 36);
        draw::frame(&mut fb, &mut app, &w, &l, 4.0, None);
        let text: String = fb.txt.iter().map(|c| c.map_or(' ', |c| c.ch)).collect();
        assert!(text.contains("ORION"), "sector names must appear without opening or focusing a sector");
        app.agents[0].wpos = w.planets[0].wpos;
        let point = l.to_screen(&app.cam, app.agents[0].wpos);
        assert_eq!(pick_at(&app, &w, &l, point), Some(Sel::Planet(w.planets[0].key.clone())));
    }

    #[test]
    fn sector_labels_select_local_region_and_enter_reveals_its_worlds() {
        let (mut app, w, l) = fixture();
        let id = app.sectors.create("Orion").unwrap();
        for p in ["/empire/api", "/empire/web"] { app.sectors.toggle(id, p).unwrap(); }
        app.cam.z = 0.7;
        (app.cam.x, app.cam.y) = w.systems[0].wpos;
        let target = Sel::Sector(id, "/empire".into());
        let labels = draw::sector_labels(&app, &w, &l);
        let label = labels.iter().find(|p| p.target == target).unwrap();
        assert_eq!(pick_at(&app, &w, &l, (label.col as f32 * 2.0 + 1.0, label.row as f32 * 4.0 + 2.0)), Some(target.clone()));
        assert!(app.rows(&w).contains(&target));
        app.agents[2].ask = Some(Ask { question: "Allow this?".into(), options: vec![crate::proto::Choice { key: "y".into(), label: "Yes".into() }], ..Default::default() });
        app.sel = Some(target);
        let center = app.sector_regions(&w)[0].center();
        handle(&mut app, &w, &l, &Client::isolated(), None, Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)), 4.0, &mut None);
        assert!(matches!(app.mode, Mode::Galaxy));
        assert_eq!((app.cam.tx, app.cam.ty), center);
        assert!(app.cam.tz > SECTOR_ZOOM);
        assert_eq!(app.sector_focus, Some(id));
    }

    #[test]
    fn sector_regions_are_local_and_moons_share_the_host_marker() {
        let (mut app, _, _) = fixture();
        let mut other = ship_card_tests::ship(4, false);
        other.cwd = "/elsewhere/runtime".into();
        app.agents.push(other);
        let id = app.sectors.create("Orion").unwrap();
        for p in ["/empire/api", "/elsewhere/runtime"] { app.sectors.toggle(id, p).unwrap(); }
        let w = app.world(4.0, 0.0);
        let regions = app.sector_regions(&w);
        assert_eq!(regions.len(), 2);
        assert_ne!(regions[0].system, regions[1].system);
        for r in &regions {
            assert_eq!(r.id, id);
            assert_eq!(r.worlds.len(), 1);
            let p = &w.planets[r.worlds[0]];
            assert!(p.host.is_none());
            assert!(r.contains(p.wpos));
            assert!(!r.contains((r.bounds.2 + 1.0, r.bounds.3 + 1.0)));
        }
        let shared = app.sectors.create("Shared").unwrap();
        app.sectors.toggle(shared, "/empire/api").unwrap();
        assert_eq!(app.sector_regions(&w).iter().filter(|r| r.system == "/empire").count(), 2);
    }

    #[test]
    fn system_enter_visits_sector_layer_before_planetary_detail() {
        let (mut app, w, l) = fixture();
        let id = app.sectors.create("Orion").unwrap();
        app.sectors.toggle(id, "/empire/api").unwrap();
        app.sel = Some(Sel::Sys("/empire".into()));
        app.activate(&w, &l, &Client::isolated());
        app.cam.z = app.cam.tz;
        assert!(app.sector_map());
        app.activate(&w, &l, &Client::isolated());
        app.cam.z = app.cam.tz;
        assert!(!app.sector_map());
        assert!(app.cam.z >= SECTOR_ZOOM);
    }

    fn fixture() -> (App, World, Lay) {
        let mut app = App::new();
        app.history.clear();
        app.online = true;
        for (id, cwd, status) in [(1, "/empire/api", Status::Working), (2, "/empire/web", Status::Done), (3, "/moons/patch", Status::Blocked)] {
            let mut a = ship_card_tests::ship(id, false);
            a.cwd = cwd.into();
            a.status = status;
            app.agents.push(a);
        }
        app.survey.worlds.insert("/moons/patch".into(), survey::World { host: Some("/empire/api".into()), ..Default::default() });
        let mut w = app.world(4.0, 0.0);
        w.systems.retain(|s| s.key != parent(crate::workspace::HOME));
        w.lanes.clear();
        w.systems[0].wpos = (0.0, 0.0);
        app.cam.z = 0.2;
        let l = Lay::new(&Fb::new(100, 36), false);
        (app, w, l)
    }

    #[test]
    fn overview_zoom_reaches_beyond_the_old_limit_and_keeps_the_cursor_anchored() {
        let (mut app, w, l) = fixture();
        app.cam.z = 0.12;
        app.cam.tz = 0.12;
        let at = (30.0, 40.0);
        let before = l.to_world(&app.cam, at);
        app.zoom_at(&l, 0.01, at);
        assert!((app.cam.z - 0.02).abs() < 0.00001);
        let after = l.to_world(&app.cam, at);
        assert!((before.0 - after.0).abs() < 0.001 && (before.1 - after.1).abs() < 0.001);
        app.cam.tz = 0.12;
        for _ in 0..40 {
            handle(&mut app, &w, &l, &Client::isolated(), None, Event::Key(KeyEvent::new(KeyCode::Char('-'), KeyModifiers::NONE)), 4.0, &mut None);
        }
        assert!((app.cam.tz - 0.02).abs() < 0.00001);
    }

    #[test]
    fn fit_can_frame_a_galaxy_wider_than_the_old_zoom_limit() {
        let (mut app, mut w, l) = fixture();
        w.station = Some((2000.0, 0.0));
        app.fit(&w, &l);
        assert!(app.cam.tz < 0.12 && app.cam.tz >= 0.02);
        app.cam.x = app.cam.tx;
        app.cam.y = app.cam.ty;
        app.cam.z = app.cam.tz;
        for point in [w.systems[0].wpos, w.station.unwrap()] {
            let (x, y) = l.to_screen(&app.cam, point);
            assert!(x >= 0.0 && x < l.vw && y >= 0.0 && y < l.vh);
        }
    }

    #[test]
    fn distant_system_can_be_picked_without_hitting_its_hidden_ships() {
        let (mut app, w, l) = fixture();
        app.agents[0].wpos = w.systems[0].wpos;
        let point = l.to_screen(&app.cam, w.systems[0].wpos);
        assert_eq!(pick_at(&app, &w, &l, point), Some(Sel::Sys("/empire".into())));
        app.cam.z = 1.0;
        let point = l.to_screen(&app.cam, app.agents[0].wpos);
        assert_eq!(pick_at(&app, &w, &l, point), Some(Sel::Agent(1)));
    }

    #[test]
    fn enter_on_a_distant_system_zooms_even_when_an_agent_is_asking() {
        let (mut app, w, l) = fixture();
        app.agents[2].ask = Some(Ask { question: "Allow this?".into(), options: vec![crate::proto::Choice { key: "y".into(), label: "Yes".into() }], ..Default::default() });
        app.sel = Some(Sel::Sys("/empire".into()));
        handle(&mut app, &w, &l, &Client::isolated(), None, Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)), 4.0, &mut None);
        assert!(matches!(app.mode, Mode::Galaxy));
        assert!(app.cam.tz >= 0.5);
    }

    #[test]
    fn overview_shows_world_and_ship_totals_including_attention_on_moons() {
        let (mut app, w, l) = fixture();
        let mut fb = Fb::new(100, 36);
        draw::frame(&mut fb, &mut app, &w, &l, 4.0, None);
        let text = fb.txt.chunks(fb.cols).map(|r| r.iter().map(|c| c.map_or(' ', |c| c.ch)).collect::<String>()).collect::<Vec<_>>().join("\n");
        assert!(text.contains("2 worlds · 3 ships"));
        assert!(text.contains("1 waiting"));
        assert!(text.contains("1 finished"));
    }

    #[test]
    fn entering_a_large_system_always_reveals_its_worlds() {
        let (mut app, mut w, l) = fixture();
        w.systems[0].orbits.push(600.0);
        app.sel = Some(Sel::Sys(w.systems[0].key.clone()));
        app.activate(&w, &l, &Client::isolated());
        assert!(app.cam.tz >= 0.5, "enter must leave the distant overview");
    }

    #[test]
    fn distant_labels_are_clickable_and_do_not_cover_each_other() {
        let (mut app, mut w, l) = fixture();
        for i in 1..8 {
            w.systems.push(System { key: format!("/system{i}"), name: format!("system {i}"), wpos: (i as f32 * 60.0 - 240.0, (i % 3) as f32 * 80.0 - 80.0), planets: vec![], orbits: vec![], star: s3(0.8) });
        }
        w.station = Some((260.0, 80.0));
        app.sel = Some(Sel::Agent(3)); // the blocked agent is on a moon
        let labels = draw::overview_labels(&app, &w, &l);
        assert!(!labels.is_empty());
        assert_eq!(labels[0].target, Sel::Sys("/empire".into()));
        for (i, label) in labels.iter().enumerate() {
            let width = label.lines.iter().map(|(s, _)| s.chars().count() as i32).max().unwrap();
            let point = (label.col as f32 * 2.0 + 1.0, label.row as f32 * 4.0 + 2.0);
            assert_eq!(pick_at(&app, &w, &l, point), Some(label.target.clone()));
            assert!(label.col >= 0 && label.col + width <= l.cols - l.pw);
            for other in labels.iter().skip(i + 1) {
                let ow = other.lines.iter().map(|(s, _)| s.chars().count() as i32).max().unwrap();
                assert!(label.col + width <= other.col || other.col + ow <= label.col
                    || label.row + label.lines.len() as i32 <= other.row || other.row + other.lines.len() as i32 <= label.row);
            }
        }
    }

    fn screen_text(fb: &Fb) -> String {
        fb.txt.chunks(fb.cols).map(|r| r.iter().map(|c| c.map_or(' ', |c| c.ch)).collect::<String>()).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn worktrees_read_as_stations_not_moons_in_labels_and_cards() {
        let (mut app, w, l) = fixture();
        let station = w.planets.iter().find(|p| p.key == "/moons/patch").expect("the worktree is charted");
        assert!(station.host.is_some());
        app.cam.z = 1.0;
        app.sel = Some(Sel::Planet("/moons/patch".into()));
        let mut fb = Fb::new(140, 44);
        let l2 = Lay::new(&fb, false);
        draw::frame(&mut fb, &mut app, &w, &l2, 4.0, None);
        let text = screen_text(&fb);
        assert!(text.contains("▣"), "stations carry the ▣ glyph");
        assert!(text.contains("station of api"), "the card names the host world");
        assert!(!text.contains('☾') && !text.replace("/moons/", "").to_lowercase().contains("moon"), "no moon wording (the fixture path is /moons/patch)");
        let _ = l;
    }

    #[test]
    fn a_worktree_is_drawn_as_a_station_not_a_sphere() {
        let (mut app, mut w, _) = fixture();
        app.cam.z = 1.0;
        let render = |w: &World, app: &mut App| { let mut fb = Fb::new(140, 44); let l = Lay::new(&fb, false); draw::frame(&mut fb, app, w, &l, 4.0, None); fb.px };
        let with_station = render(&w, &mut app);
        let i = w.planets.iter().position(|p| p.key == "/moons/patch").unwrap();
        w.planets[i].host = None;
        assert_ne!(with_station, render(&w, &mut app), "a host-less planet of the same place draws as a sphere");
    }

    #[test]
    fn an_uncrewed_worktree_is_reported_as_an_uncrewed_station_and_saved_moon_findings_still_filter() {
        let (mut app, _, _) = fixture();
        app.loaded = true;
        app.agents.retain(|a| a.cwd != "/moons/patch");
        app.survey.worlds.get_mut("/moons/patch").unwrap().checked = Some(20);
        app.refresh_anomalies();
        let f = app.anomalies.findings.iter().find(|f| f.key == "uncrewed").expect("an uncrewed finding");
        assert_eq!(f.title, "Uncrewed station: worktree has no ship");
        assert_eq!(f.kind, "Moon", "the stored kind is unchanged so anomalies.json keeps loading and filtering");
        assert_eq!(crate::anomaly::kind_label(&f.kind), "Station");
        assert_eq!(crate::anomaly::kind_label("CI"), "CI");
        app.anomaly_filter.kind = 3;
        assert_eq!(crate::anomaly::kind_label(crate::anomaly::KINDS[app.anomaly_filter.kind]), "Station");
        assert_eq!(app.anomaly_rows().len(), 1);
    }

    #[test]
    fn distant_graphics_do_not_accumulate_ship_effects_but_close_graphics_keep_them() {
        let (mut app, w, l) = fixture();
        for zoom in [MIN_ZOOM, 0.12, 0.3, 1.0] {
            app.cam.z = zoom;
            app.fx.clear();
            let mut before = Fb::new(100, 36);
            draw::frame(&mut before, &mut app, &w, &l, 4.0, None);
            app.fx.push(Fx::Ring { x: 0.0, y: 0.0, t0: 3.5, col: s3(1.0), speed: 40.0, dur: 2.0 });
            let mut after = Fb::new(100, 36);
            draw::frame(&mut after, &mut app, &w, &l, 4.0, None);
            if zoom < 0.45 { assert_eq!(before.px, after.px); }
            else { assert_ne!(before.px, after.px); }
        }
    }
}

#[cfg(test)]
mod station_tests {
    use super::*;

    #[test]
    fn planet_pr_marker_counts_unique_prs_and_distinguishes_attention_from_stale_data() {
        let (mut app, world) = fixture();
        let p = &world.planets[0];
        let label = |app: &App| app.pr_signal(p).map(|s| s.label());
        assert_eq!(label(&app).as_deref(), Some("◇ PR 1"));
        assert!(app.pr_signal(&world.planets[2]).is_none(), "local folders have no marker");
        assert!(app.pr_signal(&world.planets[3]).is_none(), "worktree stations share the planet's marker");
        app.survey.worlds.get_mut("/alpha").unwrap().others = vec![survey::Pr { number: 7, ..Default::default() }, survey::Pr { number: 9, asks_you: true, draft: true, ..Default::default() }];
        assert_eq!(label(&app).as_deref(), Some("◇ PR 2"), "drafts count but do not request attention");
        app.survey.worlds.get_mut("/alpha").unwrap().others[1].draft = false;
        assert_eq!(label(&app).as_deref(), Some("◇ PR 2 ↗"));
        app.survey.worlds.get_mut("/alpha").unwrap().prs[0].ci = "fail";
        assert_eq!(label(&app).as_deref(), Some("◇ PR 2 !"));
        assert_eq!(app.trade_rows(&world).iter().filter(|r| r.path == "/alpha" && r.pr.is_some()).count(), 2);
        app.survey.worlds.get_mut("/alpha").unwrap().prs_error = Some("offline".into());
        assert_eq!(label(&app).as_deref(), Some("◇ PR 2 ?"));
        let s = app.survey.worlds.get_mut("/alpha").unwrap();
        s.prs_error = None; s.prs_checked = Some(survey::now() - 500);
        assert_eq!(label(&app).as_deref(), Some("◇ PR 2 ?"));
        let s = app.survey.worlds.get_mut("/alpha").unwrap();
        s.prs.clear(); s.others.clear(); s.prs_checked = None;
        assert_eq!(label(&app).as_deref(), Some("◇ PR ?"));
        app.survey.worlds.get_mut("/alpha").unwrap().prs_checked = Some(survey::now());
        assert!(label(&app).is_none(), "the marker disappears when no PRs remain");
    }

    #[test]
    fn planet_pr_marker_stays_visible_on_quiet_outliner_rows_and_opens_the_matching_repo() {
        let (mut app, mut world) = fixture();
        world.systems.push(System { key: "/".into(), name: "test".into(), wpos: (0.0, 0.0), planets: vec![0, 1, 2], orbits: vec![], star: s3(0.5) });
        world.planets[0].moons.push(3); world.planets[0].dormant = true;
        world.planets[0].name = "alpha-with-a-very-long-project-name".into();
        let client = Client::isolated();
        for cols in [90, 120, 180] {
            app.mode = Mode::Galaxy; app.sel = None;
            let mut fb = Fb::new(cols, 40); let l = Lay::new(&fb, true);
            draw::frame(&mut fb, &mut app, &world, &l, 1.0, None);
            let lines: Vec<String> = fb.txt.chunks(fb.cols).map(|r| r[(l.cols - l.pw) as usize..].iter().map(|c| c.map_or(' ', |c| c.ch)).collect()).collect();
            assert_eq!(lines.iter().filter(|s| s.contains("◇ PR")).count(), 2, "no duplicate on the worktree row");
            let (row, line) = lines.iter().enumerate().find(|(_, s)| s.contains("alpha") && s.contains("◇ PR 1")).expect("quiet planets keep their PR marker even on a narrow outliner");
            let col = l.cols - l.pw + line.chars().position(|c| c == '◇').unwrap() as i32;
            mouse(&mut app, &world, &l, &client, event::MouseEvent { kind: MouseEventKind::Up(MouseButton::Left), column: col as u16, row: row as u16, modifiers: KeyModifiers::NONE }, &mut None, 1.0);
            assert!(matches!(app.mode, Mode::Trade { .. }));
            assert!(app.trade_visible_rows(&world).iter().all(|r| r.path == "/alpha"));
        }
    }

    #[test]
    fn planet_pr_marker_keeps_scope_through_tabs_missions_and_workspace_return() {
        let (mut app, world) = fixture();
        app.survey.worlds.get_mut("/alpha").unwrap().others = vec![survey::Pr { number: 9, asks_you: true, title: "Review alpha".into(), ..Default::default() }];
        app.survey.worlds.get_mut("/moon").unwrap().host = Some("/alpha".into());
        let l = Lay::new(&Fb::new(100, 32), false); let client = Client::isolated();
        let press = |app: &mut App, key| handle(app, &world, &l, &client, None, Event::Key(KeyEvent::new(key, KeyModifiers::NONE)), 1.0, &mut None);
        app.mode = Mode::Workspace { key: "/moon".into(), sel: 0 };
        press(&mut app, KeyCode::Char('p'));
        assert_eq!(app.trade_world.as_deref(), Some("/alpha"));
        press(&mut app, KeyCode::Tab);
        let rows = app.trade_visible_rows(&world);
        assert_eq!(rows.len(), 2); assert_eq!(rows[1].pr.as_ref().unwrap().number, 9);
        press(&mut app, KeyCode::Down); press(&mut app, KeyCode::Char('t'));
        assert!(matches!(&app.mode, Mode::Brief { planet, text, .. } if planet == "/alpha" && text.s.starts_with("Review PR #9")));
        app.mode = Mode::Workspace { key: "/moon".into(), sel: 0 };
        press(&mut app, KeyCode::Char('p')); press(&mut app, KeyCode::Esc);
        assert!(matches!(&app.mode, Mode::Workspace { key, .. } if key == "/moon"));
        assert!(app.trade_world.is_none());
    }

    #[test]
    fn planet_pr_marker_opens_only_its_repository_and_returns_to_the_global_station() {
        let (mut app, world) = fixture();
        let mut fb = Fb::new(100, 32); let l = Lay::new(&fb, false); let client = Client::isolated();
        app.sel = Some(Sel::Planet("/alpha".into()));
        handle(&mut app, &world, &l, &client, None, Event::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE)), 1.0, &mut None);
        assert!(matches!(app.mode, Mode::Trade { .. }));
        draw::frame(&mut fb, &mut app, &world, &l, 1.0, None);
        let text: String = fb.txt.iter().map(|c| c.map_or(' ', |c| c.ch)).collect();
        assert!(text.contains("Fix /alpha") && !text.contains("Fix /beta"));
        handle(&mut app, &world, &l, &client, None, Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)), 1.0, &mut None);
        app.sel = Some(Sel::GitHub); app.activate(&world, &l, &client);
        draw::frame(&mut fb, &mut app, &world, &l, 2.0, None);
        let text: String = fb.txt.iter().map(|c| c.map_or(' ', |c| c.ch)).collect();
        assert!(text.contains("Fix /alpha") && text.contains("Fix /beta"));
    }

    #[test]
    fn planet_pr_marker_is_visible_and_clickable_beside_the_map_label() {
        let (mut app, mut world) = fixture();
        app.cam.z = 1.0; app.cam.x = 0.0; app.cam.y = 0.0;
        for (i, p) in world.planets.iter_mut().enumerate() { p.wpos = if i == 0 { (0.0, 0.0) } else { (2000.0, 2000.0) }; }
        app.survey.worlds.get_mut("/alpha").unwrap().others = vec![survey::Pr { number: 9, asks_you: true, ..Default::default() }];
        let mut fb = Fb::new(100, 32); let l = Lay::new(&fb, false); let client = Client::isolated();
        draw::frame(&mut fb, &mut app, &world, &l, 1.0, None);
        let lines: Vec<String> = fb.txt.chunks(fb.cols).map(|r| r.iter().map(|c| c.map_or(' ', |c| c.ch)).collect()).collect();
        let (row, line) = lines.iter().enumerate().find(|(_, s)| s.contains("alpha") && s.contains("◇ PR 2 ↗")).expect("a planet must carry its PR count and review signal");
        let col = line.chars().position(|c| c == '◇').unwrap();
        mouse(&mut app, &world, &l, &client, event::MouseEvent { kind: MouseEventKind::Up(MouseButton::Left), column: col as u16, row: row as u16, modifiers: KeyModifiers::NONE }, &mut None, 1.0);
        assert!(matches!(app.mode, Mode::Trade { .. }));
        draw::frame(&mut fb, &mut app, &world, &l, 1.0, None);
        let text: String = fb.txt.iter().map(|c| c.map_or(' ', |c| c.ch)).collect();
        assert!(text.contains("Fix /alpha") && !text.contains("Fix /beta"));
    }

    fn fixture() -> (App, World) {
        let mut app = App::new();
        let mut world = World { systems: vec![], planets: vec![], lanes: vec![], station: Some((0.0, 0.0)) };
        for (key, github, ci, host) in [("/alpha", true, "pass", None), ("/beta", true, "fail", None), ("/local", false, "none", None), ("/moon", true, "fail", Some(0))] {
            world.planets.push(Planet { key: key.into(), name: base_name(key), agents: vec![], terrain: 0, seed: 0.5, wpos: (80.0, 70.0), r: 10.0, host, moons: vec![], level: 0, dormant: false, fog: 0.0, last_seen: 0 });
            app.survey.worlds.insert(key.into(), survey::World { github, prs: vec![survey::Pr { number: 7, title: format!("Fix {key}"), ci, ..Default::default() }], prs_checked: Some(survey::now()), ..Default::default() });
        }
        app.survey.worlds.insert("/forgotten".into(), survey::World { github: true, ..Default::default() });
        (app, world)
    }

    #[test]
    fn station_shows_only_galaxy_projects_and_prioritizes_failed_prs() {
        let (app, world) = fixture();
        let rows = app.trade_rows(&world);
        let projects: Vec<_> = rows.iter().filter(|r| r.pr.is_none()).map(|r| r.path.as_str()).collect();
        assert_eq!(projects, ["/beta", "/alpha"]);
        assert_eq!(rows[1].pr.as_ref().unwrap().ci, "fail");
        assert_eq!(rows.len(), 4);
    }

    #[test]
    fn views_split_your_prs_from_reviews_asked_of_you() {
        let (mut app, world) = fixture();
        let pr = |number, asks_you| survey::Pr { number, title: format!("Theirs {number}"), ci: "pass", author: "ana".into(), asks_you, draft: false };
        app.survey.worlds.get_mut("/alpha").unwrap().others = vec![pr(20, false), pr(21, true)];
        let numbers = |app: &App| -> Vec<u32> { app.trade_rows(&world).iter().filter(|r| r.path == "/alpha").filter_map(|r| r.pr.as_ref().map(|p| p.number)).collect() };
        // all: yours, then the one waiting on your review, then the rest
        assert_eq!(numbers(&app), [7, 21, 20]);
        app.trade_view = TradeView::Review;
        assert_eq!(numbers(&app), [21]);
        app.trade_view = TradeView::Mine;
        assert_eq!(numbers(&app), [7]);
        // a project with a review waiting on you outranks a quiet one
        app.trade_view = TradeView::All;
        let projects: Vec<_> = app.trade_rows(&world).iter().filter(|r| r.pr.is_none()).map(|r| r.path.clone()).collect();
        assert_eq!(projects, ["/beta", "/alpha"]);
    }

    #[test]
    fn t_on_a_pr_opens_a_fitting_mission_for_its_world() {
        let (mut app, world) = fixture();
        app.survey.worlds.get_mut("/alpha").unwrap().others = vec![survey::Pr { number: 21, title: "Theirs".into(), ci: "pass", author: "ana".into(), asks_you: true, draft: false }];
        let rows = app.trade_rows(&world);
        let brief = |app: &mut App, number: u32| {
            let i = rows.iter().position(|r| r.pr.as_ref().is_some_and(|p| p.number == number) && r.path == "/alpha").unwrap();
            app.trade_mission(&world, i);
            match &app.mode {
                Mode::Brief { planet, text, launch, .. } => (planet.clone(), text.s.clone(), *launch),
                _ => panic!("no composer"),
            }
        };
        let (planet, text, launch) = brief(&mut app, 21);
        assert_eq!(planet, "/alpha");
        assert!(text.starts_with("Review PR #21") && text.contains("@ana") && text.contains("Don't post"));
        assert!(launch, "no one is on /alpha, so a ship is sent");
        let (_, text, _) = brief(&mut app, 7);
        assert!(text.starts_with("Address the review feedback on my PR #7"));
        let failing = survey::Pr { number: 9, title: "Broken".into(), ci: "fail", ..Default::default() };
        assert!(pr_brief(&failing, true).starts_with("Fix the failing checks on my PR #9"));
        // a project row opens a blank composer
        let p = rows.iter().position(|r| r.pr.is_none() && r.path == "/alpha").unwrap();
        app.trade_mission(&world, p);
        assert!(matches!(&app.mode, Mode::Brief { text, .. } if text.s.is_empty()));
    }

    #[test]
    fn station_label_click_and_keyboard_activation_open_the_overview() {
        let (mut app, world) = fixture();
        let fb = Fb::new(120, 40);
        let l = Lay::new(&fb, false);
        let client = Client::isolated();
        let (col, row, _) = draw::station_label(&app, &world, &l).unwrap();
        assert_eq!(pick_at(&app, &world, &l, (col as f32 * 2.0 + 1.0, row as f32 * 4.0 + 2.0)), Some(Sel::GitHub));
        mouse(&mut app, &world, &l, &client, event::MouseEvent { kind: MouseEventKind::Up(MouseButton::Left), column: col as u16, row: row as u16, modifiers: KeyModifiers::NONE }, &mut None, 1.0);
        assert!(matches!(app.mode, Mode::Trade { sel: 0 }));
        app.mode = Mode::Galaxy;
        assert!(app.rows(&world).contains(&Sel::GitHub));
        app.sel = Some(Sel::GitHub);
        app.activate(&world, &l, &client);
        assert!(matches!(app.mode, Mode::Trade { sel: 0 }));
        app.open_trade_row(&world, 0, &client, 0.0);
        assert_eq!(app.sel, Some(Sel::Planet("/beta".into())));
        assert!(matches!(app.mode, Mode::Galaxy));
    }

    #[test]
    fn overview_displays_ci_and_distinguishes_failed_fetch_from_empty_prs() {
        let (mut app, world) = fixture();
        app.survey.worlds.get_mut("/beta").unwrap().prs_error = Some("GitHub refresh failed".into());
        app.mode = Mode::Trade { sel: 0 };
        let mut fb = Fb::new(100, 30);
        let l = Lay::new(&fb, false);
        draw::frame(&mut fb, &mut app, &world, &l, 1.0, None);
        let rendered: String = fb.txt.iter().map(|c| c.map_or(' ', |c| c.ch)).collect();
        assert!(rendered.contains("2 projects · 2 PRs"));
        assert!(rendered.contains("PRs unavailable"));
        assert!(rendered.contains("GitHub refresh failed"));
        assert!(rendered.contains("failing"));
        assert!(rendered.contains("passing"));
    }

    #[test]
    fn station_overview_scrolls_to_last_row_and_hits_the_visible_row() {
        let (mut app, world) = fixture();
        app.survey.worlds.get_mut("/beta").unwrap().prs = (1..=40).map(|number| survey::Pr { number, title: format!("Change {number}"), ci: "fail", ..Default::default() }).collect();
        app.mode = Mode::Trade { sel: 0 };
        let mut fb = Fb::new(80, 24);
        let l = Lay::new(&fb, false);
        let client = Client::isolated();
        handle(&mut app, &world, &l, &client, None, Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE)), 1.0, &mut None);
        let last = app.trade_rows(&world).len() - 1;
        assert!(matches!(app.mode, Mode::Trade { sel } if sel == last));
        draw::frame(&mut fb, &mut app, &world, &l, 1.0, None);
        let row = fb.txt.chunks(fb.cols).position(|r| r.iter().map(|c| c.map_or(' ', |c| c.ch)).collect::<String>().contains("Fix /alpha")).unwrap();
        assert_eq!(draw::trade_hit(&l, last + 1, last, 6, row as i32), Some(last));
        handle(&mut app, &world, &l, &client, None, Event::Key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)), 1.0, &mut None);
        assert!(matches!(app.mode, Mode::Trade { sel: 0 }));
        handle(&mut app, &world, &l, &client, None, Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)), 1.0, &mut None);
        assert!(matches!(app.mode, Mode::Galaxy));
    }

    #[test]
    fn github_station_body_is_a_pick_target_at_every_zoom() {
        let mut app = App::new();
        let fb = Fb::new(120, 40);
        let l = Lay::new(&fb, false);
        let world = World { systems: vec![], planets: vec![], lanes: vec![], station: Some((25.0, -10.0)) };
        for zoom in [MIN_ZOOM, 0.12, 1.0, 6.0] {
            app.cam.z = zoom;
            let point = l.to_screen(&app.cam, world.station.unwrap());
            assert_eq!(pick_at(&app, &world, &l, point), Some(Sel::GitHub), "station is not clickable at zoom {zoom}");
        }
    }
}

#[cfg(test)]
mod ship_card_tests {
    use super::*;

    pub fn ship(id: u32, war: bool) -> Agent {
        Agent {
            id,
            kind: "claude".into(),
            cwd: "/home/me/world".into(),
            title: "fixing the outliner".into(),
            status: Status::Working,
            since: 0.0,
            born: 0.0,
            dying: None,
            seed: 0.5,
            last_ping: 0.0,
            busy_at: 0.0,
            turns: 3,
            pulse: None,
            report: Default::default(),
            ask: None,
            war: if war { vec![crate::proto::War { rival: 9, files: vec!["src/a.rs".into()] }] } else { vec![] },
            overlap: vec![],
            role: Role::None,
            design: String::new(),
            spec: ShipSpec::default(),
            refit: None,
            wpos: (0.0, 0.0),
            front: true,
            run: Vec::new(),
            outcome: None,
        }
    }

    fn screen(app: &mut App) -> (Lay, Vec<String>) {
        let world = World { systems: vec![], planets: vec![], lanes: vec![], station: None };
        let mut fb = Fb::new(100, 30);
        let l = Lay::new(&fb, false);
        crate::draw::frame(&mut fb, app, &world, &l, 1.0, None);
        (l, fb.txt.chunks(fb.cols).map(|row| row.iter().map(|c| c.map_or(' ', |c| c.ch)).collect()).collect())
    }

    #[test]
    fn priority_is_offered_only_in_a_border_conflict() {
        let mut app = App::new();
        app.agents = vec![ship(1, false), ship(2, true)];
        assert_eq!(app.ship_acts(1), vec![ShipAct::Comms, ShipAct::Mission, ShipAct::Decommission]);
        assert_eq!(app.ship_acts(2), vec![ShipAct::Comms, ShipAct::Mission, ShipAct::Priority, ShipAct::Decommission]);
        assert!(app.ship_acts(7).is_empty());
    }

    #[test]
    fn card_shows_the_ship_and_clicks_land_on_its_menu() {
        let mut app = App::new();
        app.agents = vec![ship(1, false)];
        app.mode = Mode::Ship { id: 1, sel: 0 };
        let (l, rows) = screen(&mut app);
        assert!(rows.iter().any(|r| r.contains("CLAUDE · WORLD")));
        assert!(rows.iter().any(|r| r.contains("fixing the outliner")));
        let comms = rows.iter().position(|r| r.contains("open comms")).unwrap() as i32;
        let col = rows[comms as usize].chars().position(|c| c == 'o').unwrap() as i32;
        assert_eq!(crate::draw::ship_hit(&app, 1, &l, col, comms), Some(Some(0)));
        assert_eq!(crate::draw::ship_hit(&app, 1, &l, col, comms + 2), Some(Some(2)));
        assert_eq!(crate::draw::ship_hit(&app, 1, &l, col, comms - 2), Some(None));
        assert_eq!(crate::draw::ship_hit(&app, 1, &l, 0, 0), None);
    }
}

#[cfg(test)]
mod commander_tests {
    use super::*;

    fn fixture() -> (App, World, Lay) {
        let mut app = App::new();
        app.history.clear();
        app.online = true;
        for (id, cwd, status) in [(1, "/alpha/api", Status::Blocked), (2, "/beta/web", Status::Done), (3, "/beta/worker", Status::Working)] {
            let mut a = ship_card_tests::ship(id, false);
            a.cwd = cwd.into();
            a.status = status;
            a.title = format!("task for ship {id}");
            app.agents.push(a);
        }
        app.agents[0].ask = Some(Ask { question: "May I run the migration?".into(), context: vec!["Database changes need approval".into()], options: vec![], detail: vec![], risk: None });
        app.sel = Some(Sel::Sys("/beta".into()));
        let world = app.world(0.0, 0.0);
        let l = Lay::new(&Fb::new(120, 40), false);
        (app, world, l)
    }

    fn key(app: &mut App, w: &World, l: &Lay, code: KeyCode) {
        handle(app, w, l, &Client::isolated(), None, Event::Key(KeyEvent::new(code, KeyModifiers::NONE)), 1.0, &mut None);
    }

    fn rendered(app: &mut App, w: &World) -> String {
        let mut fb = Fb::new(120, 40);
        let l = Lay::new(&fb, false);
        draw::frame(&mut fb, app, w, &l, 1.0, None);
        fb.txt.chunks(fb.cols).map(|row| row.iter().map(|c| c.map_or(' ', |c| c.ch)).collect::<String>()).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn the_approval_prompt_shows_advisor_risk_badge_and_nothing_answers_for_you() {
        let (mut app, w, _l) = fixture();
        let ask = app.agents[0].ask.as_mut().unwrap();
        ask.options = vec![crate::proto::Choice { key: "1".into(), label: "Yes, proceed".into() }];
        ask.risk = Some(crate::proto::RiskView { label: "destructive_or_irreversible".into(), probability: 0.91, level: crate::proto::RiskLevel::NeedsYou, outside: Some(0.8), reason: String::new() });
        let screen = rendered(&mut app, &w);
        assert!(screen.contains("INCOMING TRANSMISSION"));
        assert!(screen.contains("needs you · destructive or irreversible · 91%"), "{screen}");
        // the badge is advice: the agent is still blocked on you
        assert_eq!(app.agents[0].status, Status::Blocked);
        app.agents[0].ask.as_mut().unwrap().risk = None;
        assert!(!rendered(&mut app, &w).contains("Advisor's advice"), "no risk, no badge");
    }

    #[test]
    fn commander_opens_across_systems_and_returns_after_comms() {
        let (mut app, w, l) = fixture();
        key(&mut app, &w, &l, KeyCode::Char('C'));
        let screen = rendered(&mut app, &w);
        assert!(screen.contains("COMMANDER"));
        assert!(screen.contains("May I run the migration?"));
        assert!(screen.contains("task for ship 2"));
        key(&mut app, &w, &l, KeyCode::Enter);
        assert!(matches!(app.mode, Mode::Comms(1)));
        key(&mut app, &w, &l, KeyCode::F(12));
        assert!(rendered(&mut app, &w).contains("COMMANDER"));
    }

    #[test]
    fn commander_empty_state_reflects_resolved_work() {
        let (mut app, w, l) = fixture();
        key(&mut app, &w, &l, KeyCode::Char('C'));
        app.agents[0].status = Status::Working;
        app.agents[1].status = Status::Idle;
        assert!(rendered(&mut app, &w).contains("Nothing needs your attention"));
    }

    #[test]
    fn attention_prioritizes_requests_without_duplicate_moon_prs_or_routine_work() {
        let (mut app, _, _) = fixture();
        app.agents[2].war = vec![War { rival: 8, files: vec!["src/main.rs".into()] }];
        app.survey.worlds.insert("/alpha/api".into(), survey::World {
            github: true, dirty: 7, ahead: 2,
            prs: vec![survey::Pr { number: 7, title: "Broken checks".into(), ci: "fail", ..Default::default() }],
            others: vec![survey::Pr { number: 8, title: "Please review".into(), asks_you: true, ..Default::default() }],
            ..Default::default()
        });
        let mut moon = ship_card_tests::ship(4, false);
        moon.cwd = "/moons/api".into();
        app.agents.push(moon);
        let mut survey = app.survey.worlds["/alpha/api"].clone();
        survey.host = Some("/alpha/api".into());
        app.survey.worlds.insert("/moons/api".into(), survey);
        app.survey.worlds.insert("/unmapped".into(), app.survey.worlds["/alpha/api"].clone());
        let w = app.world(0.0, 0.0);
        let rows = app.attention(&w);
        assert_eq!(rows.iter().map(|r| r.kind).collect::<Vec<_>>(), ["Input", "Conflict", "CI failed", "Review", "Finished"]);
        assert!(rows.iter().filter(|r| matches!(r.target, AttentionTarget::Pr(_))).all(|r| r.world == "/alpha/api"));
        app.agents[0].dying = Some(0.0);
        assert!(!app.attention(&w).iter().any(|r| r.id == "agent:1"));
    }

    #[test]
    fn selection_stays_on_the_same_request_when_alerts_arrive() {
        let (mut app, w, l) = fixture();
        key(&mut app, &w, &l, KeyCode::Char('C'));
        key(&mut app, &w, &l, KeyCode::Down);
        let mut newcomer = ship_card_tests::ship(9, false);
        newcomer.cwd = "/aaa/new".into();
        newcomer.status = Status::Blocked;
        app.agents.push(newcomer);
        assert_eq!(app.attention(&w)[app.attention_selection(&app.attention(&w))].id, "agent:2");
        key(&mut app, &w, &l, KeyCode::Enter);
        assert!(matches!(app.mode, Mode::Comms(2)));
    }

    #[test]
    fn commander_lists_unstaffed_missions_and_prepares_pr_work_without_sending_it() {
        let (mut app, w, l) = fixture();
        app.agents[2].status = Status::Exited;
        app.missions.push(Mission { cwd: "/beta/worker".into(), text: "Build the service".into(), state: "queued".into(), ..Default::default() });
        assert!(app.attention(&w).iter().any(|r| r.kind == "Unstaffed"));
        app.survey.worlds.insert("/alpha/api".into(), survey::World {
            others: vec![survey::Pr { number: 42, asks_you: true, title: "Review authentication".into(), ..Default::default() }],
            ..Default::default()
        });
        key(&mut app, &w, &l, KeyCode::Char('C'));
        key(&mut app, &w, &l, KeyCode::Down);
        key(&mut app, &w, &l, KeyCode::Char('t'));
        assert!(matches!(&app.mode, Mode::Brief { planet, text, sending: false, .. } if planet == "/alpha/api" && text.s.contains("42") && text.s.contains("review")));
    }

    #[test]
    fn long_queue_scrolls_and_mouse_hit_matches_the_visible_request() {
        let (mut app, w, _) = fixture();
        for id in 10..40 {
            let mut a = ship_card_tests::ship(id, false);
            a.status = Status::Blocked;
            a.title = format!("Request number {id}");
            app.agents.push(a);
        }
        let mut fb = Fb::new(80, 24);
        let l = Lay::new(&fb, false);
        key(&mut app, &w, &l, KeyCode::Char('C'));
        key(&mut app, &w, &l, KeyCode::End);
        draw::frame(&mut fb, &mut app, &w, &l, 1.0, None);
        let items = app.attention(&w);
        let sel = items.len() - 1;
        let text: Vec<String> = fb.txt.chunks(fb.cols).map(|r| r.iter().map(|c| c.map_or(' ', |c| c.ch)).collect()).collect();
        let row = text.iter().position(|r| r.contains("task for ship 2")).unwrap();
        assert_eq!(draw::commander_hit(&l, items.len(), sel, 20, row as i32), Some(sel));
        assert!(text.iter().any(|r| r.contains("Esc galaxy")));
        assert_eq!(draw::commander_hit(&l, items.len(), sel, 20, l.rows - 4), None);
    }

    #[test]
    fn long_question_details_scroll_to_the_end_and_back() {
        let (mut app, w, l) = fixture();
        app.agents[0].ask.as_mut().unwrap().context = (0..40).map(|i| format!("context line {i}")).collect();
        key(&mut app, &w, &l, KeyCode::Char('C'));
        for _ in 0..20 { key(&mut app, &w, &l, KeyCode::PageDown); rendered(&mut app, &w); }
        assert!(rendered(&mut app, &w).contains("context line 39"));
        for _ in 0..20 { key(&mut app, &w, &l, KeyCode::PageUp); }
        assert!(rendered(&mut app, &w).contains("context line 0"));
    }
}

#[cfg(test)]
mod mission_log_tests {
    use super::*;

    #[test]
    fn a_worlds_log_shows_only_its_own_missions() {
        let mut app = App::new();
        let m = |id, cwd: &str| Mission { id, cwd: cwd.into(), text: format!("job {id}"), state: "queued".into(), ..Mission::default() };
        app.missions = vec![m(1, "/a"), m(2, "/b"), m(3, "/a")];
        let ids: Vec<u32> = app.mission_log("/a").iter().map(|(_, m)| m.id).collect();
        assert_eq!(ids, vec![1, 3]);
        assert!(app.mission_log("/c").is_empty());
    }
}

#[cfg(test)]
mod situation_tests {
    use super::*;

    fn key(app: &mut App, w: &World, l: &Lay, c: KeyCode) {
        let ev = Event::Key(KeyEvent::new(c, KeyModifiers::NONE));
        situation_input(app, w, l, &Client::isolated(), &ev, match app.mode { Mode::Situation { id, .. } => id, _ => 0 }, matches!(app.mode, Mode::Situation { typing: true, .. }), 0.0);
    }

    fn shown(app: &App) -> Vec<String> {
        app.situation().iter().map(|e| e.msg.clone()).collect()
    }

    #[test]
    fn the_situation_log_filters_by_kind_world_and_text() {
        let mut app = App::new();
        app.say(Ev::Alert, "claude awaits orders".into(), DIM_LOG).on("/a").by(1);
        app.say(Ev::Mission, "mission to b".into(), DIM_LOG).on("/b");
        app.say(Ev::Error, "uplink lost".into(), DIM_LOG);
        assert_eq!(shown(&app), ["uplink lost", "mission to b", "claude awaits orders"]);
        app.sit.kind = Some(Ev::Alert);
        assert_eq!(shown(&app), ["claude awaits orders"]);
        app.sit = SitFilter { world: Some("/b".into()), ..SitFilter::default() };
        assert_eq!(shown(&app), ["mission to b"]);
        app.sit = SitFilter { query: "UPLINK".into(), ..SitFilter::default() };
        assert_eq!(shown(&app), ["uplink lost"]);
    }

    #[test]
    fn keys_filter_search_and_keep_the_selected_entry() {
        let mut app = App::new();
        let world = World { systems: vec![], planets: vec![], lanes: vec![], station: None };
        let l = Lay::new(&Fb::new(120, 40), false);
        app.say(Ev::Alert, "first alert".into(), DIM_LOG).on("/a");
        app.say(Ev::Mission, "a mission".into(), DIM_LOG).on("/a");
        app.say(Ev::Alert, "second alert".into(), DIM_LOG).on("/b");
        app.mode = Mode::Situation { id: app.log[0].id, typing: false };
        key(&mut app, &world, &l, KeyCode::Down);
        key(&mut app, &world, &l, KeyCode::Down);
        // the selected alert survives filtering to alerts only
        key(&mut app, &world, &l, KeyCode::Char('1'));
        assert_eq!(app.sit.kind, Some(Ev::Alert));
        assert!(matches!(app.mode, Mode::Situation { id, .. } if app.log.iter().find(|e| e.id == id).unwrap().msg == "first alert"));
        // w narrows to its world
        key(&mut app, &world, &l, KeyCode::Char('w'));
        assert_eq!(shown(&app), ["first alert"]);
        key(&mut app, &world, &l, KeyCode::Backspace);
        key(&mut app, &world, &l, KeyCode::Char('/'));
        for c in "miss".chars() {
            key(&mut app, &world, &l, KeyCode::Char(c));
        }
        assert_eq!(shown(&app), ["a mission"]);
        key(&mut app, &world, &l, KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Situation { typing: false, .. }));
        key(&mut app, &world, &l, KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Galaxy));
    }

    #[test]
    fn the_view_renders_entries_and_details() {
        let mut app = App::new();
        let world = World { systems: vec![], planets: vec![], lanes: vec![], station: None };
        app.say(Ev::Alert, "codex on alpha awaits orders".into(), DIM_LOG).on("/alpha").by(9);
        app.mode = Mode::Situation { id: app.log[0].id, typing: false };
        let mut fb = Fb::new(120, 40);
        let l = Lay::new(&fb, false);
        draw::frame(&mut fb, &mut app, &world, &l, 1.0, None);
        let rendered: String = fb.txt.iter().map(|c| c.map_or(' ', |c| c.ch)).collect();
        assert!(rendered.contains("SITUATION LOG · 1 of 1 entries"));
        assert!(rendered.contains("1 alerts 1"));
        assert!(rendered.contains("codex on alpha awaits orders"));
        assert!(rendered.contains("#9 · has left"));
    }
}

#[cfg(test)]
mod multiline_tests {
    use super::*;

    #[test]
    fn task_species_arrows_match_vertical_keys() {
        let mut app = App::new();
        app.kinds = vec!["claude".into(), "codex".into()];
        let w = World { systems: vec![], planets: vec![], lanes: vec![], station: None };
        for cols in [40, 80, 140] {
            let mut fb = Fb::new(cols, 30);
            let l = Lay::new(&fb, false);
            app.mode = Mode::Brief { planet: "/world".into(), text: Line::default(), kind: 0, launch: true, attachments: vec![], sending: false };
            handle(&mut app, &w, &l, &Client::isolated(), None, Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)), 1.0, &mut None);
            draw::frame(&mut fb, &mut app, &w, &l, 1.0, None);
            let rows: Vec<String> = fb.txt.chunks(cols).map(|r| r.iter().map(|c| c.map_or(' ', |c| c.ch)).collect()).collect();
            let row = rows.iter().find(|r| r.contains("species")).unwrap();
            assert!(row.contains("↑ codex ↓"), "{cols} cols: |{row}|");
        }
    }

    #[test]
    fn agent_enter_preserves_newline_shortcuts() {
        for (code, mods, bytes) in [
            (KeyCode::Enter, KeyModifiers::NONE, "\r"),
            (KeyCode::Enter, KeyModifiers::SHIFT, "\x1b[13;2u"),
            (KeyCode::Enter, KeyModifiers::SHIFT | KeyModifiers::ALT, "\x1b[13;4u"),
            (KeyCode::Enter, KeyModifiers::SHIFT | KeyModifiers::CONTROL, "\x1b[13;6u"),
            (KeyCode::Enter, KeyModifiers::ALT, "\x1b\r"),
            (KeyCode::Char('j'), KeyModifiers::CONTROL, "\n"),
        ] {
            assert_eq!(key_bytes(&KeyEvent::new(code, mods)).as_deref(), Some(bytes));
        }
    }

    #[test]
    fn mission_text_moves_between_lines_keeping_the_column() {
        let mut text = Line::default();
        text.paste_lines("first line\r\nab\n\tthird");
        assert_eq!(text.s, "first line\nab\n    third");
        text.cur = 8; // "first li|ne"
        assert!(!text.vertical(true));
        assert!(text.vertical(false));
        assert_eq!(text.cur, 13); // clamped to the end of "ab"
        assert!(text.vertical(false));
        assert_eq!(text.cur, 16); // column 2 of "    third"
        assert!(!text.vertical(false));
    }

    #[test]
    fn wrapped_text_places_the_cursor_after_breaks_and_wraps() {
        let pos = draw::layout("abcd\nef", 3);
        assert_eq!(pos, vec![(0, 0), (0, 1), (0, 2), (1, 0), (1, 1), (2, 0), (2, 1), (2, 2)]);
    }
}

#[cfg(test)]
mod path_menu_tests {
    use super::*;

    #[test]
    fn completion_cycles_beyond_eight_results_and_can_go_backwards() {
        let dir = std::env::temp_dir().join(format!("empire-completion-cycle-{}", std::process::id()));
        for i in 0..12 { std::fs::create_dir_all(dir.join(format!("Project{i:02}"))).unwrap(); }
        let mut path = Line::default();
        path.set(format!("{}/pjt", dir.display()));
        let comps = complete(&path.s);
        let mut app = App::new();
        app.mode = Mode::Colonize(Colonize { path, comps, comp_i: 0, kind: 0, mkdir: false });
        let world = World { systems: vec![], planets: vec![], lanes: vec![], station: None };
        let mut fb = Fb::new(100, 30);
        let l = Lay::new(&fb, false);
        let client = Client::isolated();
        for _ in 0..12 { handle(&mut app, &world, &l, &client, None, Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)), 1.0, &mut None); }
        assert!(matches!(&app.mode, Mode::Colonize(c) if c.path.s.ends_with("Project11/")));
        draw::frame(&mut fb, &mut app, &world, &l, 1.0, None);
        let rows: Vec<String> = fb.txt.chunks(fb.cols).map(|r| r.iter().map(|c| c.map_or(' ', |c| c.ch)).collect()).collect();
        assert!(rows.iter().filter(|r| r.contains("Project11")).count() >= 2, "selected completion must remain visible below the input");
        handle(&mut app, &world, &l, &client, None, Event::Key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)), 1.0, &mut None);
        assert!(matches!(&app.mode, Mode::Colonize(c) if c.path.s.ends_with("Project10/")));
        assert!(fuzzy_score("øp", "ØnskeProsjekt").is_some());
        assert!(fuzzy_score("zz", "project").is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn completion_matches_case_insensitively_and_ranks_gaps_after_prefixes() {
        let dir = std::env::temp_dir().join(format!("empire-fuzzy-{}", std::process::id()));
        for name in ["Docs", "Documents", "my-docs", "downloads", ".docs"] { std::fs::create_dir_all(dir.join(name)).unwrap(); }
        let got = complete(&format!("{}/dOCS", dir.display()));
        let names: Vec<_> = got.iter().map(|s| Path::new(s).file_name().unwrap().to_str().unwrap()).collect();
        assert_eq!(names, ["Docs", "my-docs", "Documents"]);
        assert!(complete(&format!("{}/dwn", dir.display())).iter().any(|s| s.ends_with("downloads/")));
        assert!(complete(&format!("{}/.DOC", dir.display())).iter().any(|s| s.ends_with(".docs/")));
        assert!(complete(&format!("{}/zzz", dir.display())).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn modified_backspace_removes_a_path_segment_and_preserves_the_tail() {
        for modifier in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
            let mut line = Line::default();
            line.set("code/somethi".into());
            assert!(line.key(&KeyEvent::new(KeyCode::Backspace, modifier)));
            assert_eq!(line.s, "code/");
            line.set("~/code/æøå/tail".into());
            line.cur = "~/code/æøå".chars().count();
            line.key(&KeyEvent::new(KeyCode::Backspace, modifier));
            assert_eq!(line.s, "~/code//tail");
            assert_eq!(line.cur, 7);
            line.set("code/folder/".into());
            line.key(&KeyEvent::new(KeyCode::Backspace, modifier));
            assert_eq!(line.s, "code/");
        }
        let mut line = Line::default();
        line.set("code/somethi".into());
        line.key(&KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(line.s, "code/someth");
    }
}

#[cfg(test)]
mod structure_tests {
    use super::*;

    #[test]
    fn landing_takes_precedence_over_transmissions_and_focus_enters_the_planet() {
        let mut app = App::new();
        let mut ship = ship_card_tests::ship(1, false);
        ship.status = Status::Blocked;
        ship.ask = Some(Ask { question: "Allow this?".into(), ..Default::default() });
        app.agents.push(ship);
        app.sel = Some(Sel::Planet("/uninhabited/world".into()));
        let world = World { systems: vec![], planets: vec![], lanes: vec![], station: None };
        let l = Lay::new(&Fb::new(100, 30), false);
        for key in [KeyCode::Enter, KeyCode::Char('f'), KeyCode::Char('+')] {
            app.mode = Mode::Galaxy;
            app.cam.tz = 2.9;
            handle(&mut app, &world, &l, &Client::isolated(), None, Event::Key(KeyEvent::new(key, KeyModifiers::NONE)), 1.0, &mut None);
            assert!(matches!(&app.mode, Mode::Workspace { key, .. } if key == "/uninhabited/world"));
        }
    }

    #[test]
    fn a_transmission_shows_the_whole_command_and_c_opens_its_comms() {
        let mut app = App::new();
        let mut ship = ship_card_tests::ship(1, false);
        ship.status = Status::Blocked;
        let cmd = "$ env EMPIRE_SOCK=/tmp/empire-city-check.sock XDG_STATE_HOME=/tmp/empire-city-check cargo run --release -- graphics --snapshot";
        ship.ask = Some(Ask {
            question: "Would you like to run the following command?".into(),
            context: vec!["• Hook failed".into()],
            detail: vec![cmd.into()],
            risk: None,
            options: vec![crate::proto::Choice { key: "1".into(), label: "Yes, proceed (y)".into() }],
        });
        app.agents.push(ship);
        let world = World { systems: vec![], planets: vec![], lanes: vec![], station: None };
        let mut fb = Fb::new(120, 40);
        let l = Lay::new(&fb, false);
        draw::frame(&mut fb, &mut app, &world, &l, 1.0, None);
        let text: String = fb.txt.chunks(fb.cols).map(|row| row.iter().map(|c| c.map_or(' ', |c| c.ch)).collect::<String>()).collect::<Vec<_>>().join("\n");
        assert!(text.contains("c comms"), "{text}");
        assert!(text.contains("--snapshot"), "the end of the command is on screen:\n{text}");
        app.sel = Some(Sel::Planet("/somewhere".into()));
        handle(&mut app, &world, &l, &Client::isolated(), None, Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE)), 1.0, &mut None);
        assert!(matches!(app.mode, Mode::Comms(_)));
        assert_eq!(app.sel, Some(Sel::Agent(1)));
    }

    #[test]
    fn planet_files_scroll_refresh_and_return_from_construction() {
        let dir = std::env::temp_dir().join(format!("empire-planet-view-{}", std::process::id()));
        for i in 0..12 {
            let p = dir.join(format!(".agents/skills/skill-{i:02}"));
            std::fs::create_dir_all(&p).unwrap();
            let text = (0..40).map(|n| format!("Skill {i}, line {n}\n")).collect::<String>();
            std::fs::write(p.join("SKILL.md"), text).unwrap();
        }
        let mut app = App::new();
        app.history.clear();
        let key = dir.to_string_lossy().to_string();
        app.history.insert(key.clone(), survey::now() as u64);
        app.sel = Some(Sel::Planet(key.clone()));
        let world = app.world(1.0, 0.0);
        let mut fb = Fb::new(100, 30);
        let l = Lay::new(&fb, true);
        let (client, commands) = Client::recording();
        let press = |app: &mut App, code| { handle(app, &world, &l, &client, None, Event::Key(KeyEvent::new(code, KeyModifiers::NONE)), 1.0, &mut None); };
        app.mode = Mode::Planet(PlanetView::new(key.clone()));
        press(&mut app, KeyCode::Char('3'));
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::End);
        assert!(matches!(&app.mode, Mode::Planet(v) if v.file == 11 && v.preview.contains("Skill 11, line 0")));
        press(&mut app, KeyCode::PageDown);
        assert!(matches!(&app.mode, Mode::Planet(v) if v.scroll > 0));
        draw::frame(&mut fb, &mut app, &world, &l, 1.0, None);
        let text: String = fb.txt.iter().map(|c| c.map_or(' ', |c| c.ch)).collect();
        assert!(text.contains("skill-11") && text.contains("Skill 11, line 20"));
        press(&mut app, KeyCode::Char('B'));
        assert!(matches!(&app.mode, Mode::Brief { text, .. } if text.s.starts_with("Renovate") && text.s.contains("skill-11")));
        press(&mut app, KeyCode::Esc);
        assert!(matches!(&app.mode, Mode::Planet(v) if v.file == 11 && v.sel == 2));
        std::fs::remove_file(dir.join(".agents/skills/skill-11/SKILL.md")).unwrap();
        handle(&mut app, &world, &l, &client, None, Event::Key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)), 1.0, &mut None);
        assert!(matches!(&app.mode, Mode::Planet(v) if v.files().len() == 11 && v.file == 0 && v.preview.contains("Skill 0, line 0")));
        // the same layout drives mouse targets, even when the galaxy outliner is enabled
        let g = draw::PlanetLayout::new(&l);
        let me = event::MouseEvent { kind: MouseEventKind::Up(MouseButton::Left), column: (g.split + 3) as u16, row: (g.y + 1) as u16, modifiers: KeyModifiers::NONE };
        handle(&mut app, &world, &l, &client, None, Event::Mouse(me), 1.0, &mut None);
        assert!(matches!(&app.mode, Mode::Planet(v) if v.file == 1 && v.preview.contains("Skill 1, line 0")));
        for (cols, rows) in [(80, 24), (48, 18), (30, 12)] {
            let mut small = Fb::new(cols, rows);
            draw::frame(&mut small, &mut app, &world, &Lay::new(&Fb::new(cols, rows), false), 1.0, None);
            let text: String = small.txt.iter().map(|c| c.map_or(' ', |c| c.ch)).collect();
            assert!(text.contains("Esc project"));
            if cols >= 48 { assert!(text.contains("BUILDINGS") && text.contains("SKILL.md")); }
        }
        press(&mut app, KeyCode::Esc);
        assert!(matches!(&app.mode, Mode::Workspace { key: p, .. } if p == &key));
        assert_eq!(app.sel, Some(Sel::Planet(key)));
        assert!(commands.try_iter().next().is_none(), "browsing and cancelling must never dispatch an order");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn planet_preview_reports_missing_files_and_limits_large_files() {
        let dir = std::env::temp_dir().join(format!("empire-planet-preview-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("AGENTS.md"), "x".repeat(70_000)).unwrap();
        let mut v = PlanetView::new(dir.to_string_lossy().into_owned());
        assert!(v.preview.ends_with("[Preview limited to 64 KiB]"));
        std::fs::remove_file(dir.join("AGENTS.md")).unwrap();
        v.read();
        assert!(v.preview.starts_with("Cannot read this file:"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn entering_a_world_opens_its_buildings_even_without_ships() {
        let mut app = App::new();
        app.sel = Some(Sel::Planet("/uninhabited/world".into()));
        let world = World { systems: vec![], planets: vec![], lanes: vec![], station: None };
        let mut fb = Fb::new(100, 30);
        let l = Lay::new(&fb, false);
        let client = Client::isolated();
        handle(&mut app, &world, &l, &client, None, Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)), 1.0, &mut None);
        draw::frame(&mut fb, &mut app, &world, &l, 1.0, None);
        let text: String = fb.txt.iter().map(|c| c.map_or(' ', |c| c.ch)).collect();
        assert!(text.contains("Give this planet a task") && text.contains("Open another terminal") && text.contains("RESOURCES") && text.contains("Add agent resources"));
    }

    #[test]
    fn b_shows_structures_and_drafts_a_construction_order_for_a_builder() {
        let mut app = App::new();
        let key = "/home/me/world".to_string();
        let charter = Built { kind: Kind::Charter, count: 1, files: vec!["AGENTS.md".into()] };
        app.survey.worlds.insert(key.clone(), survey::World { structures: vec![charter], ..Default::default() });
        app.sel = Some(Sel::Planet(key.clone()));
        let world = World { systems: vec![], planets: vec![], lanes: vec![], station: None };
        let mut fb = Fb::new(120, 40);
        let l = Lay::new(&fb, false);
        let client = Client::isolated();
        let key_ev = |c| Event::Key(KeyEvent::new(c, KeyModifiers::NONE));
        handle(&mut app, &world, &l, &client, None, key_ev(KeyCode::Char('B')), 1.0, &mut None);
        assert!(matches!(app.mode, Mode::Build { .. }));
        draw::frame(&mut fb, &mut app, &world, &l, 1.0, None);
        let text: String = fb.txt.chunks(fb.cols).map(|row| row.iter().map(|c| c.map_or(' ', |c| c.ch)).collect::<String>() + "\n").collect();
        assert!(text.contains("STRUCTURES") && text.contains("renovate") && text.contains("construct"));
        // the charter stands, so it's renovated; the archive is an empty plot, so it's built
        handle(&mut app, &world, &l, &client, None, key_ev(KeyCode::Char('1')), 1.0, &mut None);
        match &app.mode {
            Mode::Brief { text, launch, .. } => {
                assert!(text.s.starts_with("Renovate") && text.s.contains("AGENTS.md"));
                assert!(*launch);
            }
            _ => panic!("no composer"),
        }
        app.mode = Mode::Build { planet: key, sel: 0 };
        handle(&mut app, &world, &l, &client, None, key_ev(KeyCode::Down), 1.0, &mut None);
        handle(&mut app, &world, &l, &client, None, key_ev(KeyCode::Enter), 1.0, &mut None);
        assert!(matches!(&app.mode, Mode::Brief { text, .. } if text.s.starts_with("Write a CLAUDE.md")));
    }
}

#[cfg(test)]
mod panel_scroll_tests {
    use super::*;

    fn wheel(app: &mut App, w: &World, l: &Lay, row: u16, down: bool) {
        let kind = if down { MouseEventKind::ScrollDown } else { MouseEventKind::ScrollUp };
        let me = event::MouseEvent { kind, column: (l.cols - 5) as u16, row, modifiers: KeyModifiers::NONE };
        mouse(app, w, l, &Client::isolated(), me, &mut None, 0.0);
    }

    fn sys(i: usize) -> System {
        System { key: format!("/s{i}"), name: format!("s{i}"), wpos: (0.0, 0.0), planets: vec![], orbits: vec![], star: s3(0.8) }
    }

    #[test]
    fn the_wheel_scrolls_the_outliner_until_the_selection_moves() {
        let mut app = App::new();
        let w = World { systems: (0..60).map(sys).collect(), planets: vec![], lanes: vec![], station: None };
        let l = Lay::new(&Fb::new(120, 40), true);
        app.sel = Some(Sel::Sys("/s0".into()));
        assert_eq!(draw::panel_hit(&app, &w, &l, 3), Some(Sel::Sys("/s0".into())));
        wheel(&mut app, &w, &l, 5, true);
        wheel(&mut app, &w, &l, 5, true);
        assert_eq!(draw::panel_hit(&app, &w, &l, 3), Some(Sel::Sys("/s6".into())));
        wheel(&mut app, &w, &l, 5, false);
        assert_eq!(draw::panel_hit(&app, &w, &l, 3), Some(Sel::Sys("/s3".into())));
        // scrolling never runs past either end
        for _ in 0..40 { wheel(&mut app, &w, &l, 5, true); }
        assert_eq!(draw::panel_hit(&app, &w, &l, 3).is_some(), true);
        assert_eq!(draw::panel_hit(&app, &w, &l, 2), None);
        // a new selection is brought back into view
        app.sel = Some(Sel::Sys("/s1".into()));
        assert_eq!(draw::panel_hit(&app, &w, &l, 3), Some(Sel::Sys("/s1".into())));
    }

    #[test]
    fn the_wheel_scrolls_the_side_panel_situation_log() {
        let mut app = App::new();
        let w = World { systems: vec![], planets: vec![], lanes: vec![], station: None };
        for i in 0..30 { app.say(Ev::Mission, format!("entry {i}"), DIM_LOG); }
        let mut fb = Fb::new(120, 40);
        let l = Lay::new(&fb, true);
        let last = (l.rows - 3) as u16;
        let msg = |app: &App, row| draw::panel_log_hit(app, &w, &l, row).and_then(|id| app.log.iter().find(|e| e.id == id)).map(|e| e.msg.clone());
        let top = last as i32 - (msg(&app, last as i32).map(|m| 29 - m[6..].parse::<i32>().unwrap()).unwrap());
        assert_eq!(msg(&app, top).as_deref(), Some("entry 29"));
        wheel(&mut app, &w, &l, last, true);
        assert_eq!(msg(&app, top).as_deref(), Some("entry 26"));
        draw::frame(&mut fb, &mut app, &w, &l, 1.0, None);
        let rendered: String = fb.txt.iter().map(|c| c.map_or(' ', |c| c.ch)).collect();
        assert!(rendered.contains("entry 26") && !rendered.contains("entry 27"));
        for _ in 0..20 { wheel(&mut app, &w, &l, last, false); }
        assert_eq!(msg(&app, top).as_deref(), Some("entry 29"));
    }
}

#[cfg(test)]
mod anomaly_tests {
    use super::*;
    use crate::anomaly::{Book, Observation, State};

    fn fixture() -> (App, World, Lay) {
        let mut app = App::new();
        app.history.clear();
        app.online = true;
        app.loaded = true;
        let mut a = ship_card_tests::ship(1, false);
        a.cwd = "/alpha/api".into();
        app.agents = vec![a];
        app.survey.worlds.insert("/alpha/api".into(), survey::World { git: true, checked: Some(10), conflicts: vec!["src/login.rs".into()], ..Default::default() });
        app.refresh_anomalies();
        let w = app.world(0.0, 0.0);
        let l = Lay::new(&Fb::new(120, 40), false);
        (app, w, l)
    }

    fn key(app: &mut App, w: &World, l: &Lay, code: KeyCode) {
        handle(app, w, l, &Client::isolated(), None, Event::Key(KeyEvent::new(code, KeyModifiers::NONE)), 1.0, &mut None);
    }

    fn text(app: &mut App, w: &World, cols: usize, rows: usize) -> String {
        let mut fb = Fb::new(cols, rows);
        let l = Lay::new(&fb, false);
        draw::frame(&mut fb, app, w, &l, 1.0, None);
        fb.txt.chunks(cols).map(|row| row.iter().map(|c| c.map_or(' ', |c| c.ch)).collect::<String>()).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn browser_filters_and_dismissal_keep_the_evidence_and_history() {
        let (mut app, w, l) = fixture();
        key(&mut app, &w, &l, KeyCode::Char('A'));
        let screen = text(&mut app, &w, 120, 40);
        assert!(screen.contains("ANOMALIES"));
        assert!(screen.contains("src/login.rs"));
        assert!(screen.contains("System: /alpha"));
        key(&mut app, &w, &l, KeyCode::Char('/'));
        handle(&mut app, &w, &l, &Client::isolated(), None, Event::Paste("not found".into()), 1.0, &mut None);
        assert!(app.anomaly_rows().is_empty());
        key(&mut app, &w, &l, KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Anomalies { .. }));
        key(&mut app, &w, &l, KeyCode::Backspace);
        key(&mut app, &w, &l, KeyCode::Char('x'));
        app.refresh_anomalies();
        assert!(app.anomaly_rows().is_empty());
        assert_eq!(app.anomalies.findings[0].state, State::Dismissed);
        key(&mut app, &w, &l, KeyCode::Char('v'));
        assert_eq!(app.anomaly_rows().len(), 1);
        assert!(text(&mut app, &w, 120, 40).contains("Marked dismissed"));
        key(&mut app, &w, &l, KeyCode::Char('o'));
        assert_eq!(app.anomalies.findings[0].state, State::Open);
        assert!(text(&mut app, &w, 80, 24).contains("ANOMALIES"));
    }

    #[test]
    fn a_reports_severity_orders_the_attention_list_and_unscored_ones_rank_as_before() {
        let (mut app, w, _l) = fixture();
        for (i, title) in ["quiet note", "disk is full", "unscored"].iter().enumerate() {
            app.anomalies.observe(Observation { key: format!("report:{i}"), world: "/alpha/api".into(), host: "/alpha/api".into(), kind: "Report".into(),
                title: (*title).into(), evidence: "e".into(), at: 100, present: true });
        }
        let id = |app: &App, title: &str| app.anomalies.findings.iter().find(|f| f.title == title).unwrap().id;
        let (quiet, full) = (id(&app, "quiet note"), id(&app, "disk is full"));
        for f in &mut app.anomalies.findings {
            if f.id == quiet { f.severity = Some(0.2); }
            if f.id == full { f.severity = Some(2.8); }
        }
        let rows = app.attention(&w);
        let rank = |t: &str| rows.iter().find(|r| r.title == t).map(|r| r.rank).unwrap();
        assert_eq!((rank("disk is full"), rank("unscored"), rank("Unresolved merge conflicts"), rank("quiet note")), (2, 4, 4, 5));
        let order: Vec<&str> = rows.iter().filter(|r| r.kind == "Anomaly").map(|r| r.title.as_str()).collect();
        assert_eq!(order, ["disk is full", "Unresolved merge conflicts", "unscored", "quiet note"]);
    }

    #[test]
    fn long_anomaly_lists_mouse_selection_and_details_scroll() {
        let (mut app, w, l) = fixture();
        for i in 0..40 {
            app.anomalies.observe(Observation { key: format!("report:{i}"), world: "/alpha/api".into(), host: "/alpha/api".into(), kind: "Report".into(),
                title: format!("finding {i}"), evidence: (0..60).map(|n| format!("evidence line {n}\n")).collect(), at: 100 + i, present: true });
        }
        key(&mut app, &w, &l, KeyCode::Char('A'));
        key(&mut app, &w, &l, KeyCode::End);
        let screen = text(&mut app, &w, 120, 40);
        let row = screen.lines().position(|s| s.contains("open · Git · api · #1")).unwrap();
        assert_eq!(draw::anomaly_hit(&l, 41, 40, 5, row as i32), Some(40));
        key(&mut app, &w, &l, KeyCode::Home);
        for _ in 0..30 { key(&mut app, &w, &l, KeyCode::PageDown); }
        assert!(text(&mut app, &w, 120, 40).contains("evidence line 59"));
        key(&mut app, &w, &l, KeyCode::Char('d'));
        assert_eq!(app.anomalies.findings.last().unwrap().state, State::Deferred);
        assert!(!app.attention(&w).iter().any(|r| r.title == "finding 39"));
        assert!(app.attention(&w).iter().any(|r| r.title == "finding 38"));
    }

    #[test]
    fn stale_or_missing_surveys_do_not_resolve_findings() {
        let (mut app, _, _) = fixture();
        let s = app.survey.worlds.get_mut("/alpha/api").unwrap();
        s.prs_checked = Some(10);
        s.prs.push(survey::Pr { number: 42, ci: "fail", title: "Login".into(), ..Default::default() });
        app.refresh_anomalies();
        assert_eq!(app.anomalies.findings.len(), 2);
        let s = app.survey.worlds.get_mut("/alpha/api").unwrap();
        s.prs[0].ci = "pass";
        s.prs_checked = Some(20);
        s.prs_error = Some("offline".into());
        s.checked = None;
        s.conflicts.clear();
        app.refresh_anomalies();
        assert!(app.anomalies.findings.iter().all(|f| f.state == State::Open));
        app.survey.worlds.clear();
        app.refresh_anomalies();
        assert!(app.anomalies.findings.iter().all(|f| f.state == State::Open));
    }

    #[test]
    fn a_moons_anomaly_counts_once_in_its_host_system() {
        let (mut app, w, l) = fixture();
        app.survey.worlds.insert("/moons/api-fix".into(), survey::World { git: true, checked: Some(20), host: Some("/alpha/api".into()), branch: "fix".into(), ..Default::default() });
        app.refresh_anomalies();
        assert_eq!(app.anomaly_count("/alpha", true), 2);
        assert_eq!(app.anomaly_count("/alpha/api", false), 2);
        assert_eq!(app.anomaly_count("/moons/api-fix", false), 1);
        app.cam.z = 0.3;
        let labels = draw::overview_labels(&app, &w, &l);
        assert!(labels.iter().flat_map(|l| l.lines.iter()).any(|(s, _)| s.contains("2 anomalies")));
        app.anomaly_filter.system = Some("/alpha".into());
        assert_eq!(app.anomaly_rows().len(), 2);
        app.anomaly_filter.world = Some("/alpha/api".into());
        app.anomaly_filter.kind = 3;
        assert_eq!(app.anomaly_rows()[0].world, "/moons/api-fix");
        app.online = false;
        app.agents.clear();
        app.refresh_anomalies();
        assert_eq!(app.anomalies.findings.len(), 2);
    }

    #[test]
    fn investigation_is_a_planet_task_and_cancel_does_not_start_it() {
        let (mut app, w, l) = fixture();
        app.anomalies = Book::default();
        app.anomalies.observe(Observation { key: "report".into(), world: "/tmp".into(), host: "/tmp".into(), kind: "Report".into(), title: "Check fixture".into(), evidence: "Explicit report".into(), at: 10, present: true });
        key(&mut app, &w, &l, KeyCode::Char('A'));
        key(&mut app, &w, &l, KeyCode::Char('t'));
        assert!(matches!(&app.mode, Mode::Brief { launch: true, text, .. } if text.s.starts_with("[anomaly #1] ")));
        assert_eq!(app.anomalies.findings[0].state, State::Open);
        key(&mut app, &w, &l, KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Anomalies { id: 1, .. }));
        assert_eq!(app.anomalies.findings[0].state, State::Open);
        app.missions.push(Mission { id: 7, cwd: "/tmp".into(), text: "[anomaly #1] Investigate".into(), at: 20, state: "active".into(), ..Default::default() });
        app.survey.worlds.clear();
        app.refresh_anomalies();
        assert_eq!(app.anomalies.findings[0].state, State::Investigating);
        app.missions[0].state = "done".into();
        app.refresh_anomalies();
        app.refresh_anomalies();
        let f = &app.anomalies.findings[0];
        assert_eq!(f.missions, vec![7]);
        assert_eq!(f.state, State::Investigating, "a finished turn does not prove the anomaly resolved");
        assert_eq!(f.history.iter().filter(|e| e.note.contains("finished its turn")).count(), 1);
    }
}

#[cfg(test)]
mod workspace_tests {
    use super::*;

    #[test]
    fn a_new_registered_worktree_is_charted_without_a_ship_or_folder_refresh() {
        let mut app = App::new(); app.history.clear();
        app.projects = vec!["/world".into()];
        app.survey.worlds.insert("/world".into(), survey::World {
            worktrees: vec!["/world".into(), "/outside/new-worktree".into()], ..Default::default()
        });
        let w = app.world(1.0, 0.0);
        let station = w.planet("/outside/new-worktree").expect("new worktree should appear without Refresh projects");
        assert_eq!(w.planets[station.host.unwrap()].key, "/world");
        assert!(station.agents.is_empty());
        app.workspace.hidden.push("/outside/new-worktree".into());
        assert!(app.world(2.0, 0.0).planet("/outside/new-worktree").is_none());
        app.workspace.hidden.clear();
        app.survey.worlds.get_mut("/world").unwrap().worktrees.clear();
        assert!(app.world(3.0, 0.0).planet("/outside/new-worktree").is_none());
    }

    #[test]
    fn an_existing_ship_follows_its_worktree_without_losing_selection_or_comms() {
        let mut app = App::new();
        let mut v: AgentView = serde_json::from_value(serde_json::json!({
            "id": 1, "kind": "codex", "cwd": "/world", "title": "working", "status": "working", "age": 1.0
        })).unwrap();
        app.apply(vec![v.clone()], 1.0, &mut vec![]);
        app.sel = Some(Sel::Agent(1)); app.mode = Mode::Comms(1);
        v.cwd = "/outside/new-worktree".into();
        app.survey.worlds.insert(v.cwd.clone(), survey::World { host: Some("/world".into()), ..Default::default() });
        app.apply(vec![v.clone()], 2.0, &mut vec![]);
        assert_eq!(app.agent(1).unwrap().cwd, v.cwd);
        assert_eq!(app.agents.len(), 1);
        assert!(matches!(app.sel, Some(Sel::Agent(1))));
        assert!(matches!(app.mode, Mode::Comms(1)));
        let w = app.world(2.0, 0.0);
        let station = w.planet(&v.cwd).unwrap();
        assert!(station.host.is_some());
        assert_eq!(station.agents, vec![0]);
        assert!(w.planet("/world").unwrap().agents.is_empty());
        app.mode = Mode::Galaxy;
        let mut fb = Fb::new(160, 48); let l = Lay::new(&fb, true);
        draw::frame(&mut fb, &mut app, &w, &l, 2.0, None);
        let lines: Vec<String> = fb.txt.chunks(fb.cols).map(|r| r[(l.cols - l.pw) as usize..].iter().map(|c| c.map_or(' ', |c| c.ch)).collect()).collect();
        let row = lines.iter().position(|s| s.contains("▣") && s.contains("new-worktree")).expect("the outliner shows the station");
        assert!(lines[row + 1].contains("codex"), "the same ship is listed beneath its station");
    }

    #[test]
    fn shell_metadata_from_older_daemons_never_appears_in_the_ui() {
        let mut app = App::new();
        let mut v: AgentView = serde_json::from_value(serde_json::json!({
            "id": 1, "kind": "shell", "cwd": "/world", "title": "private-test-title",
            "task": "private-test-task", "output": "private-test-output", "status": "idle", "age": 1.0
        })).unwrap();
        app.apply(vec![v.clone()], 1.0, &mut vec![]);
        assert_eq!(app.agent(1).unwrap().title, "Terminal #1");
        assert!(!app.outputs.contains_key(&1));
        // a cached label and preview must also be replaced on the next update
        app.agents[0].title = "private-test-cached".into(); app.outputs.insert(1, "private-test-preview".into());
        v.task.clear(); v.title.clear(); v.output.clear();
        app.apply(vec![v], 2.0, &mut vec![]);
        assert_eq!(app.agent(1).unwrap().title, "Terminal #1");
        assert!(!app.outputs.contains_key(&1));
        let w = app.world(2.0, 0.0); let mut fb = Fb::new(140, 40); let l = Lay::new(&fb, true);
        for mode in [Mode::Galaxy, Mode::Workspace { key: "/world".into(), sel: 3 }, Mode::Ship { id: 1, sel: 0 }] {
            app.mode = mode; app.sel = Some(Sel::Agent(1));
            draw::frame(&mut fb, &mut app, &w, &l, 2.0, None);
            let text: String = fb.txt.iter().map(|c| c.map_or(' ', |c| c.ch)).collect();
            assert!(!text.contains("private-test"));
            assert!(text.contains("Terminal #1"));
        }
    }

    #[test]
    fn sector_roots_can_be_added_and_removed_without_replacing_other_sources() {
        let dir = std::env::temp_dir().join(format!("empire-manage-roots-{}", std::process::id()));
        for p in ["one/team/api/.git", "two/web/.git", "one/kept"] { std::fs::create_dir_all(dir.join(p)).unwrap(); }
        let first = dir.join("one").to_string_lossy().into_owned();
        let second = dir.join("two").to_string_lossy().into_owned();
        let api = dir.join("one/team/api").to_string_lossy().into_owned();
        let kept = dir.join("one/kept").to_string_lossy().into_owned();
        let web = dir.join("two/web").to_string_lossy().into_owned();
        let mut app = App::new(); app.history.clear();
        let w = app.world(1.0, 0.0); let l = Lay::new(&Fb::new(100, 30), false);
        let (client, commands) = Client::recording();
        press(&mut app, &w, &l, &client, KeyCode::Char('V'));
        for path in [&first, &second, &second] {
            press(&mut app, &w, &l, &client, KeyCode::Char('n'));
            handle(&mut app, &w, &l, &client, None, Event::Paste(path.clone()), 1.0, &mut None);
            press(&mut app, &w, &l, &client, KeyCode::Enter);
            assert!(matches!(app.mode, Mode::Folders { .. }));
        }
        assert_eq!(app.workspace.discovery_roots(), vec![first.as_str(), second.as_str()]);
        app.projects = app.discovering.take().unwrap().recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(app.projects, vec![api.clone(), web.clone()]);
        app.workspace.folders.push(kept.clone()); app.projects.push(kept.clone());
        app.history.insert(api.clone(), 1);
        app.mode = Mode::Folders { sel: 0 };
        press(&mut app, &w, &l, &client, KeyCode::Delete);
        assert_eq!(app.workspace.discovery_roots(), vec![second.as_str()]);
        assert_eq!(app.workspace.projects(), vec![kept.clone(), web]);
        assert!(app.world(2.0, 0.0).planet(&api).is_none());
        assert!(app.world(2.0, 0.0).planet(&kept).is_some());
        assert!(Path::new(&api).join(".git").exists());
        let saved = crate::state::edit::<crate::workspace::Config>(&dir.join("workspace.json"), |c| *c = app.workspace.clone()).unwrap();
        let back: crate::workspace::Config = serde_json::from_slice(&std::fs::read(dir.join("workspace.json")).unwrap()).unwrap();
        assert!(back == saved && back.hidden.contains(&api));
        assert!(commands.try_iter().next().is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn folder_manager_scrolls_and_clicks_the_rendered_sources() {
        let mut app = App::new(); app.history.clear();
        app.workspace.roots = (0..15).map(|i| format!("/work/sector-{i:02}")).collect();
        let w = app.world(1.0, 0.0); let client = Client::isolated();
        for (cols, rows) in [(120, 35), (80, 24), (36, 14)] {
            let mut fb = Fb::new(cols, rows); let l = Lay::new(&fb, false);
            app.mode = Mode::Folders { sel: 0 };
            press(&mut app, &w, &l, &client, KeyCode::End);
            draw::frame(&mut fb, &mut app, &w, &l, 1.0, None);
            let lines: Vec<String> = fb.txt.chunks(fb.cols).map(|r| r.iter().map(|c| c.map_or(' ', |c| c.ch)).collect()).collect();
            assert!(lines.iter().any(|s| s.contains("sector-14")));
            assert!(lines.iter().any(|s| s.contains("n sector · x remove")));
            let layout = draw::FoldersLayout::new(14, &l);
            handle(&mut app, &w, &l, &client, None, Event::Mouse(event::MouseEvent { kind: MouseEventKind::Up(MouseButton::Left), column: 5, row: 6, modifiers: KeyModifiers::NONE }), 1.0, &mut None);
            assert!(matches!(app.mode, Mode::Folders { sel } if sel == layout.start));
        }
    }

    #[test]
    fn removing_a_manual_world_keeps_its_files_and_sessions_but_hides_its_history() {
        let dir = std::env::temp_dir().join(format!("empire-remove-world-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap(); std::fs::write(dir.join("keep.txt"), "keep me").unwrap();
        let key = dir.to_string_lossy().into_owned();
        let mut app = App::new(); app.history.clear(); app.add_folder(&dir, 1.0); app.history.insert(key.clone(), 1);
        let mut ship = ship_card_tests::ship(1, false); ship.cwd = key.clone(); app.agents.push(ship);
        let w = app.world(1.0, 0.0); let l = Lay::new(&Fb::new(100, 30), false);
        let (client, commands) = Client::recording();
        let sel = app.work_rows(&w, crate::workspace::HOME).iter().position(|r| matches!(&r.2, WorkAct::Project(p) if p == &key)).unwrap();
        app.mode = Mode::Workspace { key: crate::workspace::HOME.into(), sel };
        press(&mut app, &w, &l, &client, KeyCode::Delete);
        assert!(!app.workspace.folders.contains(&key));
        assert!(commands.try_iter().next().is_none());
        assert!(app.world(2.0, 0.0).planet(&key).is_some(), "a session must stay reachable");
        app.agents.clear();
        assert!(app.world(3.0, 0.0).planet(&key).is_none(), "history must not resurrect a removed planet");
        assert_eq!(std::fs::read_to_string(dir.join("keep.txt")).unwrap(), "keep me");
        app.add_folder(&dir, 4.0);
        assert!(app.workspace.projects().contains(&key), "adding the folder again restores it");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn home_briefing_opens_the_selected_mission_without_a_ship() {
        let mut app = App::new();
        app.projects = vec!["/code/busy".into(), "/code/quiet".into()];
        let mut blocked = ship_card_tests::ship(88, false);
        blocked.cwd = "/code/busy".into(); blocked.status = Status::Blocked; app.agents.push(blocked);
        let w = app.world(1.0, 0.0);
        let key = crate::workspace::HOME;
        let (client, commands) = Client::recording();
        let now = survey::now() as u64;
        let done = |id, project: &str, text: &str| Mission { id, cwd: project.into(), text: text.into(), at: now - 200, done_at: Some(now - 120),
            state: "done".into(), agent: Some(42), ..Mission::default() };
        let selected = done(4, "/code/api", "Fix search\nCheck empty queries");
        app.missions = vec![Mission { state: "queued".into(), done_at: None, ..done(8, "/code/api", "Queued") },
            done(2, "/code/api", "Earlier work"), selected.clone(), done(7, "/removed", "Hidden project")];
        app.workspace.hidden.push("/removed".into());
        let dir = std::env::temp_dir().join(format!("empire-home-briefing-{}", std::process::id()));
        let path = dir.join("visit.json");
        crate::briefing::Briefing::default().observe(&path, &app.missions[..2]).unwrap();
        app.briefing.observe(&path, &app.missions).unwrap();
        let rows = app.work_rows(&w, key);
        let pos = rows.iter().position(|r| matches!(r.2, WorkAct::Finished { id: 4, .. })).unwrap();
        assert!(matches!(&rows[0].2, WorkAct::Project(p) if p == "/code/busy"));
        assert!(pos < rows.iter().position(|r| matches!(&r.2, WorkAct::Project(p) if p == "/code/quiet")).unwrap());
        assert!(!rows.iter().any(|r| r.0 == "Hidden project"));
        for cols in [40, 80, 140] {
            let mut fb = Fb::new(cols, 32); let l = Lay::new(&fb, false);
            app.mode = Mode::Workspace { key: key.into(), sel: pos };
            draw::frame(&mut fb, &mut app, &w, &l, 1.0, None);
            let lines: Vec<String> = fb.txt.chunks(cols).map(|row| row.iter().map(|c| c.map_or(' ', |tc| tc.ch)).collect()).collect();
            let row = lines.iter().position(|s| s.contains("Fix search")).unwrap();
            assert!(lines[row].contains("2m ago") && lines[row - 1].contains("/code/api") && lines[row - 2].contains("SINCE YOUR LAST VISIT"));
            assert_eq!(lines[30].trim(), "Enter mission log · Esc galaxy", "{cols} cols: |{}|", lines[30]);
            if cols == 80 {
                let click = Event::Mouse(event::MouseEvent { kind: MouseEventKind::Up(MouseButton::Left), column: 6, row: row as u16, modifiers: KeyModifiers::NONE });
                handle(&mut app, &w, &l, &client, None, click, 1.0, &mut None);
            } else { press(&mut app, &w, &l, &client, KeyCode::Enter); }
            let Mode::Log { world, sel, open, .. } = &app.mode else { panic!("expected mission log") };
            assert_eq!(app.mission_log(world)[*sel].1.id, 4);
            assert!(open.contains(&4));
            draw::frame(&mut fb, &mut app, &w, &l, 1.0, None);
            let text: String = fb.txt.iter().map(|c| c.map_or(' ', |tc| tc.ch)).collect();
            assert!(text.contains("Check empty queries"));
            if cols == 40 {
                let mut updated = app.missions.clone();
                updated.push(Mission { id: 9, state: "active".into(), ..app.missions[0].clone() });
                // these completions were already awarded on the previous visit
                app.prestige.counted.extend(updated.iter().filter(|m| m.state == "done").map(|m| format!("mission-{}-{}", m.id, m.at)));
                app.track(updated, &mut vec![]);
                let Mode::Log { world, sel, .. } = &app.mode else { unreachable!() };
                assert_eq!(app.mission_log(world)[*sel].1.id, 4);
            }
            press(&mut app, &w, &l, &client, KeyCode::Esc);
            assert!(matches!(&app.mode, Mode::Workspace { key: home, sel } if home == key && *sel == pos));
        }
        assert!(commands.try_iter().next().is_none(), "reading a mission never opens a ship");
        app.briefing.rows.clear();
        let mut fb = Fb::new(80, 32); let l = Lay::new(&fb, false);
        draw::frame(&mut fb, &mut app, &w, &l, 1.0, None);
        assert!(!fb.txt.iter().map(|c| c.map_or(' ', |tc| tc.ch)).collect::<String>().contains("SINCE YOUR LAST VISIT"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn home_groups_quiet_projects_and_mouse_opens_the_rendered_row() {
        let mut app = App::new(); app.history.clear(); app.workspace.root = "/code".into();
        app.projects = vec!["/code/team/zebra".into(), "/code/tools/alpha".into(), "/code/team/api".into(), "/code/tools/review".into()];
        let mut agent = ship_card_tests::ship(1, false); agent.cwd = "/code/tools/review".into(); agent.status = Status::Done;
        agent.title = "Test the settings form".into(); app.agents.push(agent);
        let w = app.world(1.0, 0.0);
        let home = crate::workspace::HOME;
        let projects: Vec<_> = app.work_rows(&w, home).into_iter().filter_map(|(_, _, a)| if let WorkAct::Project(p) = a { Some(p) } else { None }).collect();
        assert_eq!(projects, ["/code/tools/review", "/code/team/api", "/code/team/zebra", "/code/tools/alpha"]);
        for (cols, height) in [(120, 35), (80, 24), (36, 14)] {
            let mut fb = Fb::new(cols, height); let l = Lay::new(&fb, false);
            app.mode = Mode::Workspace { key: home.into(), sel: 0 };
            draw::frame(&mut fb, &mut app, &w, &l, 1.0, None);
            let lines: Vec<String> = fb.txt.chunks(fb.cols).map(|r| r.iter().map(|c| c.map_or(' ', |c| c.ch)).collect()).collect();
            assert!(lines.iter().any(|s| s.contains("NEEDS YOU")));
            assert!(!lines.iter().any(|s| s.contains("0 ships")));
            if height >= 24 {
                let row = lines.iter().position(|s| s.contains("zebra")).unwrap();
                for _ in 0..2 {
                    let click = Event::Mouse(event::MouseEvent { kind: MouseEventKind::Up(MouseButton::Left), column: 6, row: row as u16, modifiers: KeyModifiers::NONE });
                    handle(&mut app, &w, &l, &Client::isolated(), None, click, 1.0, &mut None);
                }
                assert!(matches!(&app.mode, Mode::Workspace { key, .. } if key == "/code/team/zebra"));
            }
            app.mode = Mode::Workspace { key: home.into(), sel: 0 };
            press(&mut app, &w, &l, &Client::isolated(), KeyCode::End);
            draw::frame(&mut fb, &mut app, &w, &l, 1.0, None);
            let text: String = fb.txt.iter().map(|c| c.map_or(' ', |c| c.ch)).collect();
            assert!(text.contains("Refresh projects"), "the final action remains reachable at {cols} columns");
        }
    }

    fn press(app: &mut App, w: &World, l: &Lay, client: &Client, code: KeyCode) {
        handle(app, w, l, client, None, Event::Key(KeyEvent::new(code, KeyModifiers::NONE)), 1.0, &mut None);
    }

    #[test]
    fn project_terminals_are_listed_reopened_and_closed_only_after_confirmation() {
        let mut app = App::new(); app.history.clear();
        for id in 1..=2 {
            let mut shell = ship_card_tests::ship(id, false); shell.cwd = "/world".into(); shell.kind = "shell".into();
            app.agents.push(shell);
        }
        let w = app.world(1.0, 0.0); let mut fb = Fb::new(120, 35); let l = Lay::new(&fb, false);
        let rows = app.work_rows(&w, "/world");
        let selected = rows.iter().position(|r| matches!(r.2, WorkAct::Agent(2))).expect("the second terminal must be listed");
        app.mode = Mode::Workspace { key: "/world".into(), sel: selected };
        draw::frame(&mut fb, &mut app, &w, &l, 1.0, None);
        let text: String = fb.txt.iter().map(|c| c.map_or(' ', |c| c.ch)).collect();
        assert!(text.contains("TERMINALS") && text.contains("Terminal #1") && text.contains("Terminal #2"));
        let (client, commands) = Client::recording();
        press(&mut app, &w, &l, &client, KeyCode::Enter);
        assert!(matches!(app.mode, Mode::Comms(2)));
        press(&mut app, &w, &l, &client, KeyCode::F(12));
        assert!(matches!(&app.mode, Mode::Workspace { key, sel } if key == "/world" && *sel == selected));
        press(&mut app, &w, &l, &client, KeyCode::Char('x'));
        assert!(matches!(app.mode, Mode::Confirm { id: 2 }));
        assert!(!commands.try_iter().any(|c| matches!(c, Cmd::Kill(_))));
        press(&mut app, &w, &l, &client, KeyCode::Esc);
        assert!(matches!(&app.mode, Mode::Workspace { key, sel } if key == "/world" && *sel == selected));
        press(&mut app, &w, &l, &client, KeyCode::Char('x'));
        press(&mut app, &w, &l, &client, KeyCode::Char('y'));
        assert!(commands.try_iter().any(|c| matches!(c, Cmd::Kill(2))));
        assert!(matches!(&app.mode, Mode::Workspace { key, .. } if key == "/world"));
    }

    #[test]
    fn b_opens_a_fresh_shell_on_the_selected_world_from_the_galaxy() {
        let mut app = App::new();
        app.agents.push(ship_card_tests::ship(1, false));
        let cwd = app.agents[0].cwd.clone();
        let w = app.world(1.0, 0.0);
        let l = Lay::new(&Fb::new(120, 35), false);
        let (client, commands) = Client::recording();
        for sel in [Sel::Planet("/world".into()), Sel::Agent(1)] {
            app.mode = Mode::Galaxy;
            app.sel = Some(sel);
            press(&mut app, &w, &l, &client, KeyCode::Char('b'));
            assert!(matches!(app.mode, Mode::Galaxy), "comms open once the shell is up");
        }
        let shells: Vec<String> = commands.try_iter().filter_map(|c| match c { Cmd::Spawn { kind, cwd } if kind == "shell" => Some(cwd), _ => None }).collect();
        assert_eq!(shells, vec!["/world".to_string(), cwd]);
        app.sel = None;
        press(&mut app, &w, &l, &client, KeyCode::Char('b'));
        assert!(commands.try_iter().next().is_none(), "no world, no shell");
    }

    #[test]
    fn b_is_a_new_terminal_and_x_removes_on_every_screen_that_offers_them() {
        let mut app = App::new();
        app.agents.push(ship_card_tests::ship(1, false));
        let w = app.world(1.0, 0.0);
        let l = Lay::new(&Fb::new(120, 35), false);
        let (client, commands) = Client::recording();
        let shells = |c: &std::sync::mpsc::Receiver<Cmd>| c.try_iter().filter_map(|c| match c { Cmd::Spawn { kind, cwd } if kind == "shell" => Some(cwd), _ => None }).collect::<Vec<_>>();
        // a project, its resources and Home (on the selected project) all open a shell in that world
        app.mode = Mode::Workspace { key: "/world".into(), sel: 0 };
        press(&mut app, &w, &l, &client, KeyCode::Char('b'));
        app.mode = Mode::Planet(PlanetView::new("/world".into()));
        press(&mut app, &w, &l, &client, KeyCode::Char('b'));
        assert!(app.planet_return.is_some(), "leaving the terminal comes back to the resources");
        let dir = std::env::temp_dir().join(format!("empire-home-shell-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let project = dir.to_string_lossy().into_owned();
        app.history.clear(); app.add_folder(&dir, 1.0);
        let hw = app.world(1.0, 0.0);
        let sel = app.work_rows(&hw, crate::workspace::HOME).iter().position(|r| matches!(&r.2, WorkAct::Project(p) if *p == project)).unwrap();
        app.mode = Mode::Workspace { key: crate::workspace::HOME.into(), sel };
        press(&mut app, &hw, &l, &client, KeyCode::Char('b'));
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(shells(&commands), vec!["/world".to_string(), "/world".to_string(), project]);
        // c with no transmission and no ship selected says so instead of opening something else
        app.mode = Mode::Galaxy;
        app.sel = Some(Sel::Planet("/world".into()));
        press(&mut app, &w, &l, &client, KeyCode::Char('c'));
        assert!(matches!(app.mode, Mode::Galaxy));
        press(&mut app, &w, &l, &client, KeyCode::Char('x'));
        assert!(app.workspace.hidden.iter().any(|p| p == "/world"), "x takes the planet off the map");
        app.sel = Some(Sel::Agent(1));
        press(&mut app, &w, &l, &client, KeyCode::Char('x'));
        assert!(matches!(app.mode, Mode::Confirm { id: 1 }));
    }

    #[test]
    fn galaxy_footer_keeps_the_open_action_help_and_leave_whole_at_every_width() {
        let mut app = App::new();
        app.agents.push(ship_card_tests::ship(1, false));
        let w = app.world(1.0, 0.0);
        let cases = [
            (Some(Sel::Planet("/world".into())), "Enter project"), (Some(Sel::Planet(crate::workspace::HOME.into())), "Enter home"),
            (Some(Sel::Agent(1)), "Enter terminal"), (Some(Sel::Research), "Enter research"), (Some(Sel::GitHub), "Enter pull requests"), (None, ""),
        ];
        for cols in [40, 80, 140] {
            for (sel, open) in &cases {
                app.mode = Mode::Galaxy;
                app.sel = sel.clone();
                let mut fb = Fb::new(cols, 30);
                let l = Lay::new(&fb, false);
                draw::frame(&mut fb, &mut app, &w, &l, 1.0, None);
                let row = (l.rows - 1) as usize;
                let foot: String = (0..fb.cols).map(|c| fb.txt[row * fb.cols + c].map_or(' ', |c| c.ch)).collect();
                let foot = foot.trim_end();
                let hints: Vec<&str> = foot.split(" · ").collect();
                for need in [*open, "? help", "q leave"].into_iter().filter(|h| !h.is_empty()) {
                    assert!(hints.contains(&need), "{cols} cols, {sel:?}: |{foot}|");
                }
                assert!(!foot.contains('…') && hints.iter().all(|h| !h.trim().is_empty()), "{cols} cols, {sel:?}: |{foot}|");
                if cols >= 80 { assert!(hints.contains(&"Tab next alert"), "{cols} cols, {sel:?}: |{foot}|"); }
                if cols == 140 && matches!(sel, Some(Sel::Planet(k)) if k == "/world") { assert!(hints.contains(&"b terminal"), "|{foot}|"); }
            }
        }
    }

    #[test]
    fn projects_offer_multiple_shells_and_route_tasks_only_to_agents() {
        let mut app = App::new();
        let key = "/world".to_string();
        let mut shell = ship_card_tests::ship(1, false); shell.kind = "shell".into(); shell.cwd = key.clone();
        app.agents.push(shell);
        let w = app.world(1.0, 0.0);
        let l = Lay::new(&Fb::new(120, 35), false);
        let (client, commands) = Client::recording();
        for _ in 0..3 {
            app.mode = Mode::Workspace { key: key.clone(), sel: 0 };
            press(&mut app, &w, &l, &client, KeyCode::Char('b'));
        }
        let launches = commands.try_iter().filter(|c| matches!(c, Cmd::Spawn { kind, cwd } if kind == "shell" && cwd == &key)).count();
        assert_eq!(launches, 3);
        app.mode = Mode::Workspace { key: key.clone(), sel: 0 };
        press(&mut app, &w, &l, &client, KeyCode::Char('t'));
        assert!(matches!(app.mode, Mode::Brief { launch: true, .. }), "a shell cannot take an agent task");
        app.act("/world", Act::Mission("Check CI".into()), &client, &l, 1.0);
        assert!(matches!(app.mode, Mode::Brief { launch: true, .. }), "a suggested planet action also needs a real agent");
        let mut agent = ship_card_tests::ship(2, false); agent.cwd = key.clone(); agent.status = Status::Working;
        app.agents.push(agent);
        app.mode = Mode::Workspace { key, sel: 0 };
        press(&mut app, &w, &l, &client, KeyCode::Char('t'));
        assert!(matches!(app.mode, Mode::Brief { launch: false, .. }));
        if let Mode::Brief { text, .. } = &mut app.mode { text.set("Fix the spacing".into()); }
        press(&mut app, &w, &l, &client, KeyCode::Enter);
        assert!(commands.try_iter().any(|c| matches!(c, Cmd::Mission { launch: false, to: None, role, campaign: None, spec, .. } if role.is_empty() && spec == ShipSpec::default())));
    }

    #[test]
    fn native_terminal_forwards_escape_and_returns_to_its_project_with_f12() {
        let mut app = App::new();
        app.agents.push(ship_card_tests::ship(1, false));
        let w = app.world(1.0, 0.0);
        let l = Lay::new(&Fb::new(100, 30), false);
        let (client, commands) = Client::recording();
        app.work_action(WorkAct::Agent(1), "/world", &client, &l, 1.0);
        assert!(matches!(app.mode, Mode::Comms(1)));
        press(&mut app, &w, &l, &client, KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Comms(1)));
        assert!(commands.try_iter().any(|c| matches!(c, Cmd::Input(1, s) if s == "\x1b")));
        press(&mut app, &w, &l, &client, KeyCode::F(12));
        assert!(matches!(&app.mode, Mode::Workspace { key, .. } if key == "/world"));
    }

    #[test]
    fn home_and_project_render_actions_and_real_handoff_output() {
        let mut app = App::new();
        let mut agent = ship_card_tests::ship(1, false); agent.cwd = "/world".into(); agent.status = Status::Done;
        app.agents.push(agent);
        app.outputs.insert(1, "Implemented the form.\nTest: open /settings and save your name.".into());
        let w = app.world(1.0, 0.0);
        assert!(w.planet(crate::workspace::HOME).is_some());
        for (cols, rows) in [(120, 35), (80, 24), (36, 14)] {
            let mut fb = Fb::new(cols, rows); let l = Lay::new(&fb, false);
            app.mode = Mode::Workspace { key: crate::workspace::HOME.into(), sel: 0 };
            draw::frame(&mut fb, &mut app, &w, &l, 1.0, None);
            let text: String = fb.txt.iter().map(|c| c.map_or(' ', |c| c.ch)).collect();
            assert!(text.contains("HOME"));
            if rows >= 24 { assert!(text.contains("Manage sectors and folders")); }
            app.mode = Mode::Workspace { key: "/world".into(), sel: 3 };
            draw::frame(&mut fb, &mut app, &w, &l, 1.0, None);
            let text: String = fb.txt.iter().map(|c| c.map_or(' ', |c| c.ch)).collect();
            assert!(text.contains("READY TO CHECK"));
            if cols >= 105 { assert!(text.contains("LATEST TERMINAL OUTPUT") && text.contains("/settings")); }
        }
    }

    #[test]
    fn home_never_becomes_a_process_directory() {
        let mut app = App::new(); app.workspace.root = "/projects".into();
        app.sel = Some(Sel::Planet(crate::workspace::HOME.into()));
        let w = app.world(1.0, 0.0); let l = Lay::new(&Fb::new(100, 30), false);
        let (client, commands) = Client::recording();
        for k in ['e', 't', 'B', 'L', 'r'] {
            app.mode = Mode::Galaxy; press(&mut app, &w, &l, &client, KeyCode::Char(k));
            assert!(matches!(&app.mode, Mode::Workspace { key, .. } if key == crate::workspace::HOME));
        }
        app.mode = Mode::Galaxy; press(&mut app, &w, &l, &client, KeyCode::Char('n'));
        assert!(matches!(&app.mode, Mode::Colonize(c) if c.path.s == "/projects/"));
        assert!(commands.try_iter().next().is_none());
    }

    #[test]
    fn manual_folders_are_persistent_projects_without_launching_an_agent() {
        let dir = std::env::temp_dir().join(format!("empire-manual-project-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut app = App::new(); app.add_folder(&dir, 1.0);
        let back: crate::workspace::Config = serde_json::from_str(&serde_json::to_string(&app.workspace).unwrap()).unwrap();
        assert_eq!(back.projects(), vec![dir.to_string_lossy().into_owned()]);
        assert!(app.agents.is_empty());
        let w = app.world(1.0, 0.0);
        assert!(w.planet(dir.to_str().unwrap()).is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod editor_tests {
    use super::*;
    use crate::proto::ScreenView;

    fn quit() -> ScreenView {
        ScreenView { cols: 80, rows: 24, cursor: (0, 0), hide_cursor: false, lines: vec![], scroll: 0, history: 0, mouse: false, sgr: false, alt: false, version: 9, exited: true }
    }

    #[test]
    fn an_empty_plot_lays_a_draft_and_opens_it_in_your_editor() {
        let dir = std::env::temp_dir().join(format!("empire-write-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let key = dir.to_string_lossy().into_owned();
        let mut app = App::new();
        let w = app.world(1.0, 0.0);
        let l = Lay::new(&Fb::new(120, 40), false);
        let (client, commands) = Client::recording();
        app.mode = Mode::Planet(PlanetView::new(key.clone()));
        handle(&mut app, &w, &l, &client, None, Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)), 1.0, &mut None);
        assert!(dir.join("AGENTS.md").is_file(), "Enter on the empty charter plot lays AGENTS.md");
        let Mode::Planet(v) = &app.mode else { panic!("stays on the world until the editor is up") };
        assert_eq!(v.path().as_deref(), Some("AGENTS.md"));
        // with an editor installed it's opened in the world; without one, you're told how to get one
        let edit = commands.try_iter().find_map(|c| if let Cmd::Edit { cwd, run } = c { Some((cwd, run)) } else { None });
        match edit {
            Some((cwd, run)) => assert!(cwd == key && run.len() >= 2 && run.last().map(String::as_str) == Some("AGENTS.md")),
            None => assert!(app.toast.as_ref().is_some_and(|(m, _)| m.contains("No editor"))),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resources_stand_in_the_workspace_and_open_straight_in_the_editor() {
        let key = "/home/me/world".to_string();
        let mut app = App::new();
        let skills = (0..10).map(|i| format!(".claude/skills/skill-{i}")).collect::<Vec<_>>();
        app.survey.worlds.entry(key.clone()).or_default().structures = vec![
            Built { kind: Kind::Charter, count: 1, files: vec!["AGENTS.md".into()] },
            Built { kind: Kind::Academy, count: 10, files: skills },
        ];
        let w = app.world(1.0, 0.0);
        let rows = app.work_rows(&w, &key);
        let edits: Vec<_> = rows.iter().filter_map(|r| if let WorkAct::Edit(_, f) = &r.2 { Some(f.as_str()) } else { None }).collect();
        assert_eq!(edits.len(), RESOURCE_ROWS, "a long list folds into one row");
        assert_eq!(edits[0], "AGENTS.md");
        assert_eq!(edits[1], ".claude/skills/skill-0/SKILL.md", "a skill opens its SKILL.md");
        assert!(rows.iter().any(|r| r.0 == "All resources · 3 more" && matches!(r.2, WorkAct::Files)));
        assert!(rows.iter().all(|r| !matches!(r.2, WorkAct::Edit(..)) || app.work_group(&key, &r.2) == "RESOURCES"));
        // shown on the project screen, under its own heading
        let mut fb = Fb::new(120, 50);
        let l = Lay::new(&fb, false);
        let sel = rows.iter().position(|r| matches!(r.2, WorkAct::Edit(..))).unwrap();
        app.mode = Mode::Workspace { key: key.clone(), sel };
        draw::frame(&mut fb, &mut app, &w, &l, 1.0, None);
        let text: String = fb.txt.iter().map(|c| c.map_or(' ', |c| c.ch)).collect();
        assert!(text.contains("RESOURCES") && text.contains("⌂ AGENTS.md") && text.contains("Enter edit in your editor"));
        // an editor already open on it is reused, and quitting it comes back to the same row
        let mut editor = ship_card_tests::ship(6, false);
        (editor.kind, editor.cwd, editor.status, editor.run) = ("shell".into(), key.clone(), Status::Idle, vec!["nvim".into(), "AGENTS.md".into()]);
        app.agents.push(editor);
        let (client, _) = Client::recording();
        let rows = app.work_rows(&w, &key);
        let sel = rows.iter().position(|r| matches!(&r.2, WorkAct::Edit(_, f) if f == "AGENTS.md")).unwrap();
        app.mode = Mode::Workspace { key: key.clone(), sel };
        handle(&mut app, &w, &l, &client, None, Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)), 1.0, &mut None);
        assert!(matches!(app.mode, Mode::Comms(6)));
        app.screen = Some((6, quit()));
        assert!(app.editor_quit());
        app.close_comms(&client, &w);
        assert!(matches!(&app.mode, Mode::Workspace { key: k, sel: s } if *k == key && *s == sel));
        assert_eq!(app.rescan, vec![key.clone()], "the survey looks at the world again");
    }

    #[test]
    fn an_open_editor_is_reused_and_quitting_it_returns_to_the_file() {
        let dir = std::env::temp_dir().join(format!("empire-reuse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("AGENTS.md"), "# old").unwrap();
        let key = dir.to_string_lossy().into_owned();
        let mut app = App::new();
        let mut editor = ship_card_tests::ship(5, false);
        (editor.kind, editor.cwd, editor.status, editor.run) = ("shell".into(), key.clone(), Status::Idle, vec!["nvim".into(), "AGENTS.md".into()]);
        app.agents.push(editor);
        let w = app.world(1.0, 0.0);
        let l = Lay::new(&Fb::new(120, 40), false);
        let (client, commands) = Client::recording();
        app.mode = Mode::Planet(PlanetView::new(key.clone()));
        handle(&mut app, &w, &l, &client, None, Event::Key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE)), 1.0, &mut None);
        assert!(matches!(app.mode, Mode::Comms(5)), "back into the editor already open on it");
        assert!(!commands.try_iter().any(|c| matches!(c, Cmd::Edit { .. })), "not a second editor on the same file");
        let mut fb = Fb::new(120, 40);
        draw::frame(&mut fb, &mut app, &w, &l, 1.0, None);
        assert!((0..fb.cols as i32).map(|x| fb.txt[1 * fb.cols + x as usize].map_or(' ', |c| c.ch)).collect::<String>().contains("WRITING AGENTS.md"));
        // the file changes in the editor, then the editor is quit
        std::fs::write(dir.join("AGENTS.md"), "# new").unwrap();
        assert!(!app.editor_quit());
        app.screen = Some((5, quit()));
        assert!(app.editor_quit());
        app.close_comms(&client, &w);
        let Mode::Planet(v) = &app.mode else { panic!("quitting the editor returns to the world's resources") };
        assert_eq!(v.preview, "# new", "the file is read again");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod outcome_tests {
    use super::*;
    use crate::proto::Outcome;

    fn done(label: &str, conf: f32) -> Agent {
        let mut a = ship_card_tests::ship(1, false);
        a.cwd = "/code/review".into();
        a.status = Status::Done;
        a.title = "Test the settings form".into();
        a.outcome = Some(Outcome { label: label.into(), conf });
        a
    }

    fn lines(app: &mut App, w: &World, mode: Mode) -> String {
        let mut fb = Fb::new(120, 36);
        let l = Lay::new(&fb, false);
        app.mode = mode;
        draw::frame(&mut fb, app, w, &l, 1.0, None);
        fb.txt.chunks(fb.cols).map(|r| r.iter().map(|c| c.map_or(' ', |c| c.ch)).collect::<String>()).collect::<Vec<_>>().join("\n")
    }

    fn home(a: Agent) -> String {
        let mut app = App::new();
        app.history.clear();
        app.workspace.root = "/code".into();
        app.projects = vec!["/code/review".into()];
        app.agents.push(a);
        let w = app.world(1.0, 0.0);
        lines(&mut app, &w, Mode::Workspace { key: crate::workspace::HOME.into(), sel: 0 })
    }

    #[test]
    fn home_says_when_a_finished_turn_looks_failed_or_half_done() {
        assert!(home(done("failed", 0.8)).contains("Looks failed"));
        assert!(home(done("partial", 0.4)).contains("Partly done"));
        assert!(home(done("needs_review", 0.9)).contains("Needs review"));
        for quiet in [done("completed", 0.99), done("failed", 0.39), done("whatever", 1.0)] {
            let text = home(quiet);
            assert!(text.contains("Ready to check") && !text.contains("Looks failed"), "{text}");
        }
        let mut none = done("failed", 1.0);
        none.outcome = None;
        assert!(home(none).contains("Ready to check"));
    }

    #[test]
    fn a_working_ship_carries_no_warning_even_if_an_old_outcome_lingers() {
        let mut a = done("failed", 0.9);
        a.status = Status::Working;
        assert!(!home(a).contains("Looks failed"));
    }

    #[test]
    fn the_need_label_names_the_doubt_and_never_shows_a_green_tick_for_it() {
        let mut app = App::new();
        app.agents.push(done("failed", 0.8));
        let need = &app.needs("/code/review")[0];
        assert!(need.label.contains("looks failed") && need.badge == "✖" && need.col == warn_color(true));
        app.agents[0].outcome = Some(Outcome { label: "partial".into(), conf: 0.6 });
        let need = &app.needs("/code/review")[0];
        assert!(need.label.contains("partly done") && need.badge == "◐" && need.col == warn_color(false));
        // looks fine, unsure, or unread: the line it has always had
        for o in [Some(Outcome { label: "completed".into(), conf: 0.9 }), Some(Outcome { label: "failed".into(), conf: 0.1 }), None] {
            app.agents[0].outcome = o;
            let need = &app.needs("/code/review")[0];
            assert_eq!((need.badge.as_str(), need.label.as_str()), ("✔", "claude finished (Test the settings form): take a look"));
        }
    }

    #[test]
    fn a_turn_that_looks_failed_ranks_above_the_ordinary_finished_ones() {
        let mut app = App::new();
        let mut plain = ship_card_tests::ship(2, false);
        plain.cwd = "/code/aaa".into();
        plain.status = Status::Done;
        app.agents = vec![plain, done("failed", 0.7)];
        let w = app.world(0.0, 0.0);
        let rows = app.attention(&w);
        let kinds: Vec<_> = rows.iter().filter(|r| r.id.starts_with("agent:")).map(|r| (r.id.as_str(), r.kind)).collect();
        assert_eq!(kinds, [("agent:1", "Failed?"), ("agent:2", "Finished")]);
        app.agents[1].outcome = Some(Outcome { label: "completed".into(), conf: 0.9 });
        assert!(app.attention(&w).iter().all(|r| r.kind != "Failed?"));
    }

    #[test]
    fn the_mission_log_flags_only_done_missions_that_look_off() {
        let mut app = App::new();
        app.history.clear();
        let m = |id, outcome: Option<Outcome>| Mission { id, cwd: "/code/review".into(), text: format!("job {id}"), state: "done".into(), at: 100, done_at: Some(160), outcome, ..Mission::default() };
        app.missions = vec![
            m(1, Some(Outcome { label: "failed".into(), conf: 0.9 })),
            m(2, Some(Outcome { label: "completed".into(), conf: 0.9 })),
            m(3, None),
            m(4, Some(Outcome { label: "partial".into(), conf: 0.2 })),
        ];
        let w = app.world(0.0, 0.0);
        let text = lines(&mut app, &w, Mode::Log { world: "/code/review".into(), sel: 0, open: HashSet::new(), from_home: None });
        let row = |n: u32| text.lines().find(|l| l.contains(&format!("job {n}"))).unwrap_or_else(|| panic!("job {n} missing in\n{text}")).to_string();
        assert!(row(1).contains("✖ looks failed"), "{}", row(1));
        for n in [2, 3, 4] {
            let r = row(n);
            assert!(!r.contains('✖') && !r.contains('◐') && !r.to_lowercase().contains("completed"), "{r}");
        }
        let open = HashSet::from([1, 4]);
        let text = lines(&mut app, &w, Mode::Log { world: "/code/review".into(), sel: 0, open, from_home: None });
        assert_eq!(text.matches("looks failed").count(), 2, "row and details: {text}");
        assert!(!text.contains("partly done"));
    }
}

#[cfg(test)]
mod overlap_tests {
    use super::*;
    use crate::proto::Overlap;

    fn fleet(p: f32) -> App {
        let mut app = App::new();
        app.history.clear();
        app.online = true;
        for (id, rival) in [(1, 2), (2, 1)] {
            let mut a = ship_card_tests::ship(id, false);
            a.cwd = "/code/web".into();
            a.status = Status::Working;
            a.title = format!("task of ship {id}");
            a.overlap = vec![Overlap { rival, p }];
            app.agents.push(a);
        }
        app
    }

    fn render(app: &mut App, mode: Mode) -> String {
        let w = app.world(0.0, 0.0);
        let mut fb = Fb::new(140, 50);
        let l = Lay::new(&fb, true);
        app.sel = Some(Sel::Planet("/code/web".into()));
        app.mode = mode;
        draw::frame(&mut fb, app, &w, &l, 1.0, None);
        fb.txt.chunks(fb.cols).map(|r| r.iter().map(|c| c.map_or(' ', |c| c.ch)).collect::<String>()).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn both_outliner_rows_wear_a_dim_badge_for_the_other_ship() {
        let mut app = fleet(0.8);
        let text = render(&mut app, Mode::Galaxy);
        let row = |id: u32| text.lines().find(|l| l.contains(&format!("task of ship {id}"))).unwrap_or_else(|| panic!("no row for {id}\n{text}")).to_string();
        assert!(row(1).contains("≈#2"), "{}", row(1));
        assert!(row(2).contains("≈#1"), "{}", row(2));
        assert!(!text.contains('⚔'), "an overlap is not a file conflict");
        let mut quiet = fleet(0.8);
        for a in &mut quiet.agents { a.overlap.clear(); }
        assert!(!render(&mut quiet, Mode::Galaxy).contains('≈'));
    }

    #[test]
    fn the_ship_card_gets_an_overlap_row_only_when_there_is_one() {
        let mut app = fleet(0.9);
        let text = render(&mut app, Mode::Ship { id: 1, sel: 0 });
        let row = text.lines().find(|l| l.contains("overlap")).unwrap_or_else(|| panic!("no overlap row\n{text}"));
        assert!(row.contains("≈ claude #2"), "{row}");
        // the card grows by a row, and its menu is still where the clicks land
        let l = Lay::new(&Fb::new(140, 50), false);
        let comms = text.lines().position(|r| r.contains("open comms")).unwrap() as i32;
        let col = text.lines().nth(comms as usize).unwrap().chars().position(|c| c == 'o').unwrap() as i32;
        assert_eq!(crate::draw::ship_hit(&app, 1, &l, col, comms), Some(Some(0)));
        app.agents[0].overlap.clear();
        assert!(!render(&mut app, Mode::Ship { id: 1, sel: 0 }).lines().any(|l| l.contains("overlap")));
    }

    #[test]
    fn a_red_conflict_keeps_its_own_row_beside_an_overlap() {
        let mut app = fleet(0.9);
        app.agents[0].war = vec![War { rival: 9, files: vec!["src/a.rs".into()] }];
        let w = app.world(0.0, 0.0);
        let mut fb = Fb::new(140, 50);
        let l = Lay::new(&fb, true);
        app.sel = Some(Sel::Agent(1));
        draw::frame(&mut fb, &mut app, &w, &l, 1.0, None);
        let text: String = fb.txt.chunks(fb.cols).map(|r| r.iter().map(|c| c.map_or(' ', |c| c.ch)).collect::<String>()).collect::<Vec<_>>().join("\n");
        assert!(text.contains("⚔ vs #9") && text.contains("≈ claude #2"), "{text}");
    }
}

#[cfg(test)]
mod research_tests {
    use super::*;
    #[test] fn research_is_an_independent_destination_at_every_zoom() {
        let mut app = App::new();
        let w = World { systems: vec![], planets: vec![], lanes: vec![], station: None };
        let l = Lay::new(&Fb::new(140, 48), true);
        assert_eq!(app.rows(&w), vec![Sel::Research]);
        app.sel = Some(Sel::Research); assert_eq!(app.sel_planet(), None);
        let pos = research_pos(&w); app.cam.x = pos.0; app.cam.y = pos.1;
        for z in [0.2, 0.8, 2.0] { app.cam.z = z; let screen = l.to_screen(&app.cam, pos); assert_eq!(pick_at(&app, &w, &l, screen), Some(Sel::Research)); }
        app.activate(&w, &l, &Client::isolated()); assert!(matches!(app.mode, Mode::Research));
        let mut fb = Fb::new(140, 48); draw::frame(&mut fb, &mut app, &w, &l, 0.0, None);
        let text: String = fb.txt.iter().map(|c| c.as_ref().map_or(' ', |c| c.ch)).collect();
        assert!(text.contains("RESEARCH STATION"));
    }
}

#[cfg(test)]
mod release_images {
    use super::*;

    /// Render fictional projects through the real UI, without a daemon or saved user state.
    #[test]
    #[ignore = "writes documentation captures; run explicitly with EMPIRE_CAPTURE_DIR"]
    fn capture_release_images() {
        let dir = PathBuf::from(std::env::var("EMPIRE_CAPTURE_DIR").expect("set EMPIRE_CAPTURE_DIR"));
        std::fs::create_dir_all(&dir).unwrap();
        let mut app = App::new();
        app.online = true; app.loaded = true; app.panel = false;
        app.kinds = vec!["claude".into(), "codex".into(), "grok".into()];
        app.projects = ["/demo/observatory", "/demo/star-chart", "/demo/flight-deck"].map(String::from).to_vec();
        for (i, (kind, status, title)) in [
            ("claude", Status::Working, "Build the observation timeline"),
            ("codex", Status::Done, "Chart labels are ready to review"),
            ("grok", Status::Working, "Test the launch checklist"),
        ].into_iter().enumerate() {
            let mut a = ship_card_tests::ship(i as u32 + 1, false);
            a.cwd = app.projects[i].clone(); a.kind = kind.into(); a.status = status; a.title = title.into();
            app.survey.worlds.insert(a.cwd.clone(), survey::World { git: true, branch: "main".into(), lang: "Rust".into(), ..Default::default() });
            app.agents.push(a);
        }
        let world = app.world(12.0, 0.0);
        let mut fb = Fb::new(140, 44);
        let l = Lay::new(&fb, false);
        app.sel = Some(Sel::Planet(app.projects[0].clone()));
        app.fit(&world, &l);
        let system = world.systems.iter().find(|s| s.name == "demo").unwrap();
        (app.cam.x, app.cam.y, app.cam.z) = (system.wpos.0, system.wpos.1, 0.75);
        app.sel = None;
        for name in ["galaxy", "workspace"] {
            if name == "workspace" { app.mode = Mode::Workspace { key: app.projects[0].clone(), sel: 0 }; }
            draw::frame(&mut fb, &mut app, &world, &l, 12.0, None);
            let mut file = std::fs::File::create(dir.join(format!("{name}.ansi"))).unwrap();
            Out::new(fb.cols * fb.rows).present(&fb, &mut file).unwrap();
        }
    }
}

#[cfg(test)]
mod pulse_tests {
    use super::*;
    use crate::proto::Pulse;

    fn working(label: &str, conf: f32) -> App {
        let mut app = App::new();
        app.history.clear();
        app.online = true;
        let mut a = ship_card_tests::ship(1, false);
        a.cwd = "/code/web".into();
        a.status = Status::Working;
        a.title = "task of ship 1".into();
        a.pulse = Some(Pulse { label: label.into(), conf });
        app.agents.push(a);
        app
    }

    fn render(app: &mut App, mode: Mode) -> String {
        let w = app.world(0.0, 0.0);
        let mut fb = Fb::new(140, 50);
        let l = Lay::new(&fb, true);
        app.sel = Some(Sel::Planet("/code/web".into()));
        app.mode = mode;
        draw::frame(&mut fb, app, &w, &l, 1.0, None);
        fb.txt.chunks(fb.cols).map(|r| r.iter().map(|c| c.map_or(' ', |c| c.ch)).collect::<String>()).collect::<Vec<_>>().join("\n")
    }

    fn outliner_row(text: &str) -> String {
        text.lines().find(|l| l.contains("task of ship 1")).unwrap_or_else(|| panic!("no row\n{text}")).to_string()
    }

    #[test]
    fn a_looping_or_erroring_ship_wears_an_amber_mark_in_the_outliner() {
        assert!(outliner_row(&render(&mut working("looping", 0.5), Mode::Galaxy)).contains('↻'));
        assert!(outliner_row(&render(&mut working("erroring", 0.9), Mode::Galaxy)).contains("✖?"));
    }

    #[test]
    fn nothing_else_shows_the_ship_looks_just_as_before() {
        for (label, conf) in [("progressing", 0.99), ("waiting_on_tool", 0.99), ("looping", 0.49), ("erroring", 0.1), ("healthy", 1.0), ("", 1.0)] {
            let mut app = working(label, conf);
            let text = render(&mut app, Mode::Galaxy);
            assert!(!text.contains('↻') && !text.contains("✖?"), "{label} {conf}: {}", outliner_row(&text));
            assert!(!render(&mut app, Mode::Ship { id: 1, sel: 0 }).lines().any(|l| l.contains("pulse")), "{label} {conf}");
        }
        // a stale reading on a ship that has stopped working
        let mut app = working("looping", 0.9);
        app.agents[0].status = Status::Idle;
        assert!(!outliner_row(&render(&mut app, Mode::Galaxy)).contains('↻'));
        assert!(!render(&mut app, Mode::Ship { id: 1, sel: 0 }).lines().any(|l| l.contains("pulse")));
    }

    #[test]
    fn pulse_and_overlap_share_the_card_without_moving_clicks() {
        let mut app = working("looping", 0.9);
        app.agents[0].overlap = vec![Overlap { rival: 2, p: 0.8 }];
        let text = render(&mut app, Mode::Galaxy);
        let row = outliner_row(&text);
        assert!(row.contains('↻') && row.contains("≈#2"), "{row}");
        let text = render(&mut app, Mode::Ship { id: 1, sel: 0 });
        assert!(text.contains("pulse") && text.contains("overlap"), "{text}");
        let l = Lay::new(&Fb::new(140, 50), false);
        let r = text.lines().position(|r| r.contains("open comms")).unwrap() as i32;
        let c = text.lines().nth(r as usize).unwrap().chars().position(|c| c == 'o').unwrap() as i32;
        assert_eq!(draw::ship_hit(&app, 1, &l, c, r), Some(Some(0)));
    }

    #[test]
    fn the_ship_card_gets_a_pulse_row_and_keeps_its_menu_in_place() {
        let mut app = working("looping", 0.72);
        let text = render(&mut app, Mode::Ship { id: 1, sel: 0 });
        let row = text.lines().find(|l| l.contains("pulse")).unwrap_or_else(|| panic!("no pulse row\n{text}"));
        assert!(row.contains("↻ looping") && row.contains("seems to repeat itself"), "{row}");
        let l = Lay::new(&Fb::new(140, 50), false);
        let comms = text.lines().position(|r| r.contains("open comms")).unwrap() as i32;
        let col = text.lines().nth(comms as usize).unwrap().chars().position(|c| c == 'o').unwrap() as i32;
        assert_eq!(crate::draw::ship_hit(&app, 1, &l, col, comms), Some(Some(0)));
        let mut erroring = working("erroring", 0.6);
        assert!(render(&mut erroring, Mode::Ship { id: 1, sel: 0 }).contains("✖? erroring"));
    }
}
