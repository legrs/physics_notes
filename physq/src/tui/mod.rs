#![allow(clippy::type_complexity)]
//! Interactive TUI (ratatui + crossterm, CLAUDE.md §3, §11).
//!
//! 2-tier UX (§6): every keystroke re-runs BM25 instantly; submit (Enter) or
//! a short typing debounce triggers the semantic ranking, RRF-fused when it
//! arrives. All heavy work (fetch, model load, query embedding) runs on
//! background tasks; the render loop only animates the spinner (§11).
//!
//! Beyond the core search loop, the UI supports: mouse wheel scrolling
//! (Results, Detail, and the `/help`/`/config` overlays) and click-to-select
//! on all panes (including the input line, which places the cursor), jumping
//! to a `related[]` item (by re-searching its question — see
//! `jump_to_related`), slash commands typed into the input box
//! (`/semantic small|large|max|none`, `/config`, `/help`, `/vim`, `/exit`),
//! and a `Tab`-focused keyboard path through Related so nothing here
//! requires a mouse. `/semantic none` (or launching with `--model none` /
//! `--bm25-only`) disables the semantic stage entirely: no model download,
//! BM25-only results.
//!
//! Two keybinding schemes (`Config::keys`, switchable live from `/config` or
//! `/vim`): the default `Normal` map, and a modal `Vim` map (`--vim`) with
//! INSERT/NORMAL/VISUAL modes over the input line, hjkl/gg/G/Ctrl-d-u-f-b
//! navigation, `dd` to clear the query, and Shift+HJKL pane focus (H/K/L
//! jump to Results / Input / Detail, J cycles through them — the focused
//! pane decides what j/k and the scroll keys act on, and gets a highlighted
//! border).

mod command;
mod vim;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use ratatui::Frame;
use ratatui::crossterm::cursor::SetCursorStyle;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::crossterm::terminal::{
    BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate,
};
use ratatui::crossterm::{execute, queue};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use crate::config::{Config, CustomWeights, KeyMode, ModelSel, ModelSize};
use crate::engine::{Engine, SemanticEngine, hybrid, hybrid_custom};
use crate::image::{ImageRef, extract_images, image_refs, resolve_image_url};
use crate::query::prepare_query;
use crate::semantic::SemanticError;
use crate::spinner;

use command::{ParsedCommand, parse_command};
use vim::{InsertAt, VimMode, next_word_start, prev_word_start};

const SEMANTIC_DEBOUNCE: Duration = Duration::from_millis(500);
const DETAIL_SCROLL_STEP: u16 = 5;
const MOUSE_SCROLL_STEP: u16 = 3;
/// How often the UI does a full (clear + rewrite-every-cell) repaint even when
/// nothing changed, so a screen the terminal scrolled/overwrote behind our back
/// self-heals within this long. The prime case is macOS Terminal.app rendering
/// an IME's in-progress (unconverted) composition string: it scrolls the
/// alternate screen per romaji keystroke and delivers **no events** until the
/// text is committed, so `force_redraw`-on-commit can't fire in time — only a
/// timer can. Kept flash-free by `full_repaint` (see there), so running it
/// continuously is invisible; the app already redraws at `spinner::FRAME_MS`
/// for the marquee, so this is a cheap upgrade of an occasional frame.
const HEAL_INTERVAL: Duration = Duration::from_millis(250);
/// Prompt rendered before the query in the input box; mouse-click cursor
/// placement subtracts its width, so keep the two in sync via this const.
const INPUT_PROMPT: &str = "» ";

/// Per-model descriptions, shown under `/config`'s Semantic status and on the
/// `/semantic` command-suggestion screen. Order matches the `/config` cycle.
const MODEL_DESCRIPTIONS: &[(&str, &str)] = &[
    ("small", "e5-small · 384d — fast, lower memory"),
    ("large", "e5-large · 1024d — slower, more accurate"),
    (
        "max",
        "ensemble of small + large, RRF-fused — most accurate, loads both",
    ),
    ("none", "semantic off — BM25-only, no model download"),
];

/// Status-bar marquee cadence: milliseconds per one-character scroll step.
const MARQUEE_STEP_MS: u128 = 200;
/// Gap rendered between marquee loop repetitions.
const MARQUEE_GAP: &str = "      ";

enum AppMsg {
    Progress(String),
    Data(Box<Result<Engine, String>>),
    SemanticUp {
        generation: u64,
    },
    SemanticDown {
        generation: u64,
        error: String,
        invariant: bool,
    },
    SemanticRanked {
        generation: u64,
        seq: u64,
        /// One ranked list per configured model (1 for a single model, 2 for
        /// the `max` ensemble); the UI thread RRF-fuses them with BM25.
        ranked: Vec<Vec<(u32, f64)>>,
    },
    SemanticQueryFailed {
        generation: u64,
        seq: u64,
        error: String,
        invariant: bool,
    },
}

struct SemReq {
    seq: u64,
    q: String,
}

#[derive(PartialEq)]
enum SemState {
    /// Data not loaded yet, worker not started.
    Off,
    Init,
    Ready,
    /// User (or a launch flag) turned semantic off; no worker running by
    /// choice, not by failure. Distinct from `Off`, which is just the
    /// transient pre-data-load state.
    Disabled,
    Failed {
        invariant: bool,
    },
}

#[derive(Clone, Copy, PartialEq)]
enum ResultsMode {
    Bm25,
    Hybrid,
}

/// Which pane keyboard navigation controls. `Tab` cycles through
/// `Results` → `Related` (if any) → `Image` (if any) → `Results`.
/// Anything that isn't a Related/Image-focus key (typing, Esc, …) switches back to `Results`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PaneFocus {
    Results,
    Related,
    Image,
}

/// The Vim keymap's pane focus (Shift+HJKL): decides which pane j/k, gg/G
/// and Ctrl-d/u/f/b act on, and which pane's border is highlighted. Input
/// editing commands (h/l/x/dd/i…) always target the input line regardless —
/// it's the only text buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusPane {
    Input,
    Results,
    Detail,
}

/// A full-body overlay that replaces Results+Detail. `Help` is a static
/// reference; `Config` is a small interactive settings form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Overlay {
    None,
    Help,
    Config,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConfigField {
    Model,
    Offline,
    /// Keybinding scheme (Normal / Vim); toggling applies instantly.
    Keybindings,
    /// `--debug` custom-mode weight rows; only present when the model is
    /// `custom`. Adjusted with ←/→ (see `App::config_fields`).
    WeightBm25,
    WeightSmall,
    WeightLarge,
}

struct App {
    cfg: Config,
    input: String,
    /// Cursor as a char offset into `input`.
    cursor: usize,
    data: Option<Engine>,
    data_error: Option<String>,
    sem_state: SemState,
    sem_error: Option<String>,
    sem_tx: Option<std_mpsc::Sender<SemReq>>,
    /// Handoff for a freshly-created request channel; `run_loop` picks this
    /// up and spawns a worker for it, whether from the initial load or a
    /// later `/semantic` switch.
    pending_sem_rx: Option<std_mpsc::Receiver<SemReq>>,
    /// Bumped every time a new semantic worker is spawned so stale messages
    /// from an abandoned (switched-away-from) worker can be dropped.
    sem_generation: u64,
    /// Latest fully-boosted BM25 list (what RRF consumes).
    bm25_results: Vec<(u32, f64)>,
    /// What the list shows (BM25 or RRF-merged).
    results: Vec<(u32, f64)>,
    results_mode: ResultsMode,
    selected: Option<usize>,
    /// Absolute row offset into the rendered Results text, independent of
    /// `selected` (mouse wheel moves this without touching selection).
    results_scroll: u16,
    /// True after a selection change (arrow/click/new query): the next draw
    /// clamps `results_scroll` to keep the selection visible. False after a
    /// wheel scroll, which is free to move away from the selection.
    scroll_follow_selection: bool,
    /// row → result index, rebuilt every draw; consumed by mouse clicks.
    results_row_targets: Vec<usize>,
    input_area: Rect,
    /// Horizontal scroll (display columns, always at a char boundary) of the
    /// query text inside the input box, so a query wider than the box —
    /// e.g. a long related question jumped to — keeps the cursor visible.
    input_hscroll: u16,
    list_area: Rect,
    detail_scroll: u16,
    /// row → corpus index of a clickable Related entry, rebuilt every draw.
    detail_row_targets: Vec<Option<u32>>,
    /// row → image URL for clickable Image entry, rebuilt every draw.
    image_row_targets: Vec<Option<String>>,
    detail_area: Rect,
    pane_focus: PaneFocus,
    related_selected: Option<usize>,
    /// True while a keyboard-driven Related selection should be kept visible:
    /// the next draw scrolls Detail so the selected entry is on screen. A
    /// wheel/Vim scroll clears it (free scrolling), moving the selection
    /// re-arms it — same pattern as `scroll_follow_selection`.
    detail_follow_related: bool,
    image_selected: Option<usize>,
    detail_follow_image: bool,
    /// Vim-keymap modal state (`cfg.keys == KeyMode::Vim` only).
    vim_mode: VimMode,
    /// A pending operator/prefix key awaiting its motion: 'd', 'c' or 'g'.
    vim_pending: Option<char>,
    /// The unnamed register: text captured by d/c/x/y, pasted with p/P.
    vim_register: String,
    /// VISUAL mode's fixed end of the selection (char offset into `input`).
    visual_anchor: usize,
    /// Which pane the Vim keymap's navigation targets (Shift+HJKL).
    vim_focus: FocusPane,
    overlay: Overlay,
    config_cursor: usize,
    /// Vertical scroll offset (rows) for the `/config` overlay body.
    config_scroll: u16,
    /// Vertical scroll offset (rows) for the `/help` overlay body.
    help_scroll: u16,
    command_error: Option<String>,
    /// Bumped on every input change; stale semantic responses are dropped.
    seq: u64,
    last_requested_seq: u64,
    last_input_at: Instant,
    force_semantic: bool,
    /// (seq, started) of the in-flight semantic request, for the spinner.
    pending_sem: Option<(u64, Instant)>,
    /// Current phase label + start, for slow steps (fetch, model load).
    phase: Option<(String, Instant)>,
    warnings: Vec<String>,
    q_lower: String,
    should_quit: bool,
    /// One-shot: the next `run_loop` pass does a full repaint instead of a
    /// diff draw. Set by Ctrl-L / `/redraw`, and automatically whenever
    /// IME-committed (non-ASCII) text arrives, for an *immediate* heal on
    /// commit (the periodic `HEAL_INTERVAL` repaint would otherwise heal it
    /// within a fraction of a second anyway — this just makes the common case
    /// instant). Terminals rendering an IME's composition can scroll the
    /// alternate screen behind ratatui's back, after which diff-drawing paints
    /// garbage until a full repaint resyncs the two.
    force_redraw: bool,
    /// Fixed epoch used to drive time-based UI animation (the status-bar
    /// marquee). Set once at construction.
    app_start: Instant,
    /// Snapshot of the last real (non-command) hybrid query, kept alive so the
    /// `--debug` custom weight editor can re-fuse it and show a live preview
    /// even after typing `/config` cleared the visible results.
    snap_query: String,
    snap_bm25: Vec<(u32, f64)>,
    snap_semantic: Vec<Vec<(u32, f64)>>,
}

impl App {
    fn new(cfg: Config) -> Self {
        Self {
            cfg,
            input: String::new(),
            cursor: 0,
            data: None,
            data_error: None,
            sem_state: SemState::Off,
            sem_error: None,
            sem_tx: None,
            pending_sem_rx: None,
            sem_generation: 0,
            bm25_results: Vec::new(),
            results: Vec::new(),
            results_mode: ResultsMode::Bm25,
            selected: None,
            results_scroll: 0,
            scroll_follow_selection: true,
            results_row_targets: Vec::new(),
            input_area: Rect::default(),
            input_hscroll: 0,
            list_area: Rect::default(),
            detail_scroll: 0,
            detail_row_targets: Vec::new(),
            image_row_targets: Vec::new(),
            detail_area: Rect::default(),
            pane_focus: PaneFocus::Results,
            related_selected: None,
            detail_follow_related: false,
            image_selected: None,
            detail_follow_image: false,
            vim_mode: VimMode::Insert,
            vim_pending: None,
            vim_register: String::new(),
            visual_anchor: 0,
            vim_focus: FocusPane::Input,
            overlay: Overlay::None,
            config_cursor: 0,
            config_scroll: 0,
            help_scroll: 0,
            command_error: None,
            seq: 0,
            last_requested_seq: 0,
            last_input_at: Instant::now(),
            force_semantic: false,
            pending_sem: None,
            phase: Some(("Starting…".to_string(), Instant::now())),
            warnings: Vec::new(),
            q_lower: String::new(),
            should_quit: false,
            force_redraw: false,
            app_start: Instant::now(),
            snap_query: String::new(),
            snap_bm25: Vec::new(),
            snap_semantic: Vec::new(),
        }
    }

    /// The config-screen fields in visual/navigation order. The custom-mode
    /// weight rows appear only under `--debug` when the model is `custom`.
    fn config_fields(&self) -> Vec<ConfigField> {
        let mut f = vec![
            ConfigField::Model,
            ConfigField::Offline,
            ConfigField::Keybindings,
        ];
        if self.cfg.debug && self.cfg.model == ModelSel::Custom {
            f.push(ConfigField::WeightBm25);
            f.push(ConfigField::WeightSmall);
            f.push(ConfigField::WeightLarge);
        }
        f
    }

    /// The currently focused config field (cursor clamped to the field list).
    fn focused_config_field(&self) -> ConfigField {
        let fields = self.config_fields();
        fields[self.config_cursor.min(fields.len() - 1)]
    }

    fn selected_doc(&self) -> Option<u32> {
        self.selected
            .and_then(|i| self.results.get(i))
            .map(|&(d, _)| d)
    }

    /// Whether the input is a command line rather than a search. Must agree
    /// with `parse_command`, which accepts `:` as well as `/` — otherwise a
    /// half-typed `:config` gets BM25/semantic-searched as a query.
    fn is_command_input(&self) -> bool {
        let t = self.input.trim_start();
        t.starts_with('/') || t.starts_with(':')
    }

    fn current_related_count(&self) -> usize {
        let Some(data) = &self.data else { return 0 };
        let Some(doc) = self.selected_doc() else {
            return 0;
        };
        data.corpus.records[doc as usize].related.len()
    }

    fn current_image_count(&self) -> usize {
        let Some(data) = &self.data else { return 0 };
        let Some(doc) = self.selected_doc() else {
            return 0;
        };
        let ans = &data.corpus.records[doc as usize].answer;
        extract_images(ans).len()
    }

    fn refresh_bm25(&mut self) {
        self.seq += 1;
        self.last_input_at = Instant::now();
        self.pending_sem = None;
        self.detail_scroll = 0;
        self.results_scroll = 0;
        self.scroll_follow_selection = true;
        self.pane_focus = PaneFocus::Results;
        self.related_selected = None;
        self.image_selected = None;
        self.detail_follow_related = false;
        self.detail_follow_image = false;
        self.command_error = None;
        self.q_lower = prepare_query(&self.input);

        let Some(data) = &self.data else {
            self.bm25_results.clear();
            self.results.clear();
            self.selected = None;
            return;
        };
        if self.is_command_input() || self.q_lower.is_empty() {
            self.bm25_results.clear();
            self.results.clear();
            self.selected = None;
            self.results_mode = ResultsMode::Bm25;
            return;
        }
        self.bm25_results = data.bm25(&self.q_lower);
        self.results = self.bm25_results.clone();
        self.results_mode = ResultsMode::Bm25;
        self.selected = if self.results.is_empty() {
            None
        } else {
            Some(0)
        };
    }

    fn maybe_request_semantic(&mut self) {
        if self.sem_state != SemState::Ready || self.q_lower.is_empty() || self.is_command_input() {
            return;
        }
        if self.seq <= self.last_requested_seq {
            return;
        }
        if !self.force_semantic && self.last_input_at.elapsed() < SEMANTIC_DEBOUNCE {
            return;
        }
        if let Some(tx) = &self.sem_tx
            && tx
                .send(SemReq {
                    seq: self.seq,
                    q: self.q_lower.clone(),
                })
                .is_ok()
        {
            self.last_requested_seq = self.seq;
            self.pending_sem = Some((self.seq, Instant::now()));
        }
        self.force_semantic = false;
    }

    fn handle_msg(&mut self, msg: AppMsg) {
        match msg {
            AppMsg::Progress(label) => {
                let started = self
                    .phase
                    .take()
                    .map(|(_, t)| t)
                    .unwrap_or_else(Instant::now);
                self.phase = Some((label, started));
            }
            AppMsg::Data(result) => match *result {
                Ok(bundle) => {
                    self.warnings.extend(bundle.warnings.iter().cloned());
                    self.data = Some(bundle);
                    if self.cfg.model.is_enabled() {
                        self.sem_state = SemState::Init;
                        self.phase = Some(("Loading semantic model…".to_string(), Instant::now()));
                        let (tx, rx) = std_mpsc::channel();
                        self.sem_tx = Some(tx);
                        self.pending_sem_rx = Some(rx);
                    } else {
                        self.sem_state = SemState::Disabled;
                        self.phase = None;
                    }
                    self.refresh_bm25();
                }
                Err(e) => {
                    self.phase = None;
                    self.data_error = Some(e);
                }
            },
            AppMsg::SemanticUp { generation } => {
                if generation != self.sem_generation {
                    return;
                }
                self.sem_state = SemState::Ready;
                self.phase = None;
            }
            AppMsg::SemanticDown {
                generation,
                error,
                invariant,
            } => {
                if generation != self.sem_generation {
                    return;
                }
                self.sem_state = SemState::Failed { invariant };
                self.sem_error = Some(error);
                self.phase = None;
            }
            AppMsg::SemanticRanked {
                generation,
                seq,
                ranked,
            } => {
                if generation != self.sem_generation {
                    return;
                }
                if let Some((pseq, _)) = self.pending_sem
                    && seq >= pseq
                {
                    self.pending_sem = None;
                }
                if seq == self.seq {
                    self.results = if self.cfg.model == ModelSel::Custom {
                        hybrid_custom(&self.bm25_results, &ranked, &self.cfg.weights)
                    } else {
                        hybrid(&self.bm25_results, &ranked, self.cfg.model.sizes())
                    };
                    self.results_mode = ResultsMode::Hybrid;
                    self.selected = if self.results.is_empty() {
                        None
                    } else {
                        Some(0)
                    };
                    self.detail_scroll = 0;
                    self.results_scroll = 0;
                    self.scroll_follow_selection = true;
                    // Snapshot this query so the /config weight editor can
                    // re-fuse it live even after the visible results are gone.
                    self.snap_query = self.q_lower.clone();
                    self.snap_bm25 = self.bm25_results.clone();
                    self.snap_semantic = ranked;
                }
            }
            AppMsg::SemanticQueryFailed {
                generation,
                seq,
                error,
                invariant,
            } => {
                if generation != self.sem_generation {
                    return;
                }
                if let Some((pseq, _)) = self.pending_sem
                    && seq >= pseq
                {
                    self.pending_sem = None;
                }
                self.sem_error = Some(error);
                if invariant {
                    self.sem_state = SemState::Failed { invariant: true };
                }
            }
        }
    }

    fn handle_key(&mut self, key: KeyEvent) {
        // Windows terminals emit Release events too; act only on Press/Repeat.
        if key.kind == KeyEventKind::Release {
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        if matches!(key.code, KeyCode::Char('c') | KeyCode::Char('q')) && ctrl {
            self.should_quit = true;
            return;
        }

        // Ctrl-L: force a full repaint, in every mode/overlay (terminal
        // convention, same as Vim's).
        if key.code == KeyCode::Char('l') && ctrl {
            self.force_redraw = true;
            return;
        }

        // IME-committed text arrives as non-ASCII chars. The terminal may
        // have scrolled the screen while it displayed the in-progress
        // composition, so repaint fully — on top of handling the key
        // normally below.
        if let KeyCode::Char(c) = key.code
            && !c.is_ascii()
        {
            self.force_redraw = true;
        }

        if self.overlay != Overlay::None {
            self.handle_overlay_key(key);
            return;
        }

        if self.cfg.keys == KeyMode::Vim {
            self.handle_vim_key(key);
            return;
        }

        if self.pane_focus == PaneFocus::Related && self.handle_related_focus_key(key) {
            return;
        }
        if self.pane_focus == PaneFocus::Image && self.handle_image_focus_key(key) {
            return;
        }

        match key.code {
            KeyCode::Esc => {
                // Esc only clears; it never quits (use Ctrl-C/Ctrl-Q or /exit).
                if !self.input.is_empty() {
                    self.input.clear();
                    self.cursor = 0;
                    self.refresh_bm25();
                }
            }
            KeyCode::Enter => self.submit_or_run_command(),
            KeyCode::Backspace => {
                if self.cursor > 0 {
                    let idx = byte_index(&self.input, self.cursor - 1);
                    self.input.remove(idx);
                    self.cursor -= 1;
                    self.refresh_bm25();
                }
            }
            KeyCode::Delete => {
                if self.cursor < self.input.chars().count() {
                    let idx = byte_index(&self.input, self.cursor);
                    self.input.remove(idx);
                    self.refresh_bm25();
                }
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.input.chars().count()),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.input.chars().count(),
            KeyCode::Up => self.move_selection(-1),
            KeyCode::Down => self.move_selection(1),
            KeyCode::Char('p') if ctrl => self.move_selection(-1),
            KeyCode::Char('n') if ctrl => self.move_selection(1),
            KeyCode::PageUp => {
                self.detail_scroll = self.detail_scroll.saturating_sub(DETAIL_SCROLL_STEP)
            }
            KeyCode::PageDown => {
                self.detail_scroll = self.detail_scroll.saturating_add(DETAIL_SCROLL_STEP)
            }
            KeyCode::Tab => self.toggle_related_focus(),
            KeyCode::Char(c) if !ctrl && !c.is_control() => {
                let idx = byte_index(&self.input, self.cursor);
                self.input.insert(idx, c);
                self.cursor += 1;
                self.refresh_bm25();
            }
            _ => {}
        }
    }

    // ── Vim keymap ──────────────────────────────────────────────────────
    // INSERT edits the query exactly like the Normal keymap; NORMAL turns
    // the home row into commands; VISUAL is a char-wise selection over the
    // input line. PgUp/PgDn are deliberately unbound here (replaced by
    // Ctrl-d/u/f/b); arrow keys keep their Vim-equivalent meanings.

    fn handle_vim_key(&mut self, key: KeyEvent) {
        if self.pane_focus == PaneFocus::Related && self.vim_related_key(key) {
            return;
        }
        if self.pane_focus == PaneFocus::Image && self.vim_image_key(key) {
            return;
        }
        match self.vim_mode {
            VimMode::Insert => self.vim_insert_key(key),
            VimMode::Normal => self.vim_normal_key(key),
            VimMode::Visual => self.vim_visual_key(key),
        }
    }

    /// Related-browse keys under the Vim keymap: j/k (or ↑↓) pick, Enter
    /// jumps, Esc/Tab return to Detail scrolling. Everything else exits the
    /// browse and falls through to the modal handler.
    fn vim_related_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc => {
                self.pane_focus = PaneFocus::Results;
                self.related_selected = None;
                true
            }
            KeyCode::Tab => {
                self.toggle_related_focus();
                true
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_related_selection(-1);
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_related_selection(1);
                true
            }
            KeyCode::Enter => {
                self.activate_related_selection();
                true
            }
            _ => {
                self.pane_focus = PaneFocus::Results;
                self.related_selected = None;
                false
            }
        }
    }

    fn vim_image_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc | KeyCode::Tab => {
                self.pane_focus = PaneFocus::Results;
                self.image_selected = None;
                self.detail_follow_image = false;
                true
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_image_selection(-1);
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_image_selection(1);
                true
            }
            KeyCode::Enter | KeyCode::Char('o') => {
                self.activate_image_selection();
                true
            }
            _ => {
                self.pane_focus = PaneFocus::Results;
                self.image_selected = None;
                self.detail_follow_image = false;
                false
            }
        }
    }

    fn vim_insert_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                self.vim_mode = VimMode::Normal;
                self.vim_pending = None;
            }
            KeyCode::Enter => self.submit_or_run_command(),
            KeyCode::Backspace => {
                if self.cursor > 0 {
                    let idx = byte_index(&self.input, self.cursor - 1);
                    self.input.remove(idx);
                    self.cursor -= 1;
                    self.refresh_bm25();
                }
            }
            KeyCode::Delete => {
                if self.cursor < self.input.chars().count() {
                    let idx = byte_index(&self.input, self.cursor);
                    self.input.remove(idx);
                    self.refresh_bm25();
                }
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.input.chars().count()),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.input.chars().count(),
            KeyCode::Up => self.move_selection(-1),
            KeyCode::Down => self.move_selection(1),
            KeyCode::Char('p') if ctrl => self.move_selection(-1),
            KeyCode::Char('n') if ctrl => self.move_selection(1),
            KeyCode::Tab => self.toggle_related_focus(),
            KeyCode::Char(c) if !ctrl && !c.is_control() => {
                let idx = byte_index(&self.input, self.cursor);
                self.input.insert(idx, c);
                self.cursor += 1;
                self.refresh_bm25();
            }
            _ => {}
        }
    }

    fn vim_normal_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if let Some(op) = self.vim_pending.take() {
            if key.code != KeyCode::Esc {
                self.vim_apply_operator(op, key);
            }
            return;
        }
        let len = self.input.chars().count();
        match key.code {
            // Viewport scrolling on the focused pane (replaces PgUp/PgDn).
            KeyCode::Char('d') if ctrl => self.vim_scroll(1, false),
            KeyCode::Char('u') if ctrl => self.vim_scroll(-1, false),
            KeyCode::Char('f') if ctrl => self.vim_scroll(1, true),
            KeyCode::Char('b') if ctrl => self.vim_scroll(-1, true),
            KeyCode::Char('p') if ctrl => self.move_selection(-1),
            KeyCode::Char('n') if ctrl => self.move_selection(1),
            // Shift + home row: pane focus (Input on top, Results | Detail).
            // H/K/L jump straight to a pane; J cycles through all three, so
            // every one of the four is a live focus key from anywhere.
            KeyCode::Char('H') => self.set_focus(FocusPane::Results),
            KeyCode::Char('L') => self.set_focus(FocusPane::Detail),
            KeyCode::Char('K') => self.set_focus(FocusPane::Input),
            KeyCode::Char('J') => self.cycle_focus(),
            // INSERT entries.
            KeyCode::Char('i') => self.enter_insert(InsertAt::Here),
            KeyCode::Char('a') => self.enter_insert(InsertAt::After),
            KeyCode::Char('I') => self.enter_insert(InsertAt::Start),
            KeyCode::Char('A') => self.enter_insert(InsertAt::End),
            // `/` starts a fresh search, `:` a fresh command line, mirroring
            // Vim's search prompt and command line. `parse_command` accepts
            // both prefixes, so `:q`, `:config`, … work like their `/` forms.
            KeyCode::Char('/') => {
                self.input.clear();
                self.cursor = 0;
                self.refresh_bm25();
                self.enter_insert(InsertAt::Here);
            }
            KeyCode::Char(':') => {
                self.input = ":".to_string();
                self.refresh_bm25();
                self.enter_insert(InsertAt::End);
            }
            KeyCode::Char('v') => {
                if len > 0 {
                    self.set_focus(FocusPane::Input);
                    self.cursor = self.cursor.min(len - 1);
                    self.visual_anchor = self.cursor;
                    self.vim_mode = VimMode::Visual;
                }
            }
            // Line motions / scrolling on the focused pane.
            KeyCode::Char('j') | KeyCode::Down => self.vim_line(1),
            KeyCode::Char('k') | KeyCode::Up => self.vim_line(-1),
            KeyCode::Char('g') => self.vim_pending = Some('g'),
            KeyCode::Char('G') => self.vim_goto(true),
            // Cursor motions on the input line.
            KeyCode::Char('h') | KeyCode::Left | KeyCode::Backspace => {
                self.cursor = self.cursor.saturating_sub(1)
            }
            KeyCode::Char('l') | KeyCode::Right => self.cursor = (self.cursor + 1).min(len),
            KeyCode::Char('0') | KeyCode::Char('^') | KeyCode::Home => self.cursor = 0,
            KeyCode::Char('$') | KeyCode::End => self.cursor = len,
            KeyCode::Char('w') => {
                let chars: Vec<char> = self.input.chars().collect();
                self.cursor = next_word_start(&chars, self.cursor);
            }
            KeyCode::Char('b') => {
                let chars: Vec<char> = self.input.chars().collect();
                self.cursor = prev_word_start(&chars, self.cursor);
            }
            // Editing.
            KeyCode::Char('x') | KeyCode::Delete => {
                if self.cursor < len {
                    self.vim_register = self.remove_char_range(self.cursor, self.cursor + 1);
                    self.refresh_bm25();
                }
            }
            KeyCode::Char('X') => {
                if self.cursor > 0 {
                    self.vim_register = self.remove_char_range(self.cursor - 1, self.cursor);
                    self.cursor -= 1;
                    self.refresh_bm25();
                }
            }
            KeyCode::Char('D') => {
                if self.cursor < len {
                    self.vim_register = self.remove_char_range(self.cursor, len);
                    self.refresh_bm25();
                }
            }
            KeyCode::Char('C') => {
                if self.cursor < len {
                    self.vim_register = self.remove_char_range(self.cursor, len);
                    self.refresh_bm25();
                }
                self.enter_insert(InsertAt::Here);
            }
            KeyCode::Char('d') => self.vim_pending = Some('d'),
            KeyCode::Char('c') => self.vim_pending = Some('c'),
            KeyCode::Char('p') => self.vim_paste(true),
            KeyCode::Char('P') => self.vim_paste(false),
            KeyCode::Enter => self.submit_or_run_command(),
            KeyCode::Tab => self.toggle_related_focus(),
            _ => {}
        }
    }

    /// Second key of a pending operator/prefix: `gg`, and `d`/`c` + motion
    /// (`dd`/`cc` = whole line, w/b/$/0/h/l ranges). `c` variants enter
    /// INSERT afterwards, like Vim's change operator.
    fn vim_apply_operator(&mut self, op: char, key: KeyEvent) {
        if op == 'g' {
            if key.code == KeyCode::Char('g') {
                self.vim_goto(false);
            }
            return;
        }
        let len = self.input.chars().count();
        let chars: Vec<char> = self.input.chars().collect();
        let range = match key.code {
            KeyCode::Char(m) if m == op => Some((0, len)), // dd / cc
            KeyCode::Char('w') => Some((self.cursor, next_word_start(&chars, self.cursor))),
            KeyCode::Char('b') => Some((prev_word_start(&chars, self.cursor), self.cursor)),
            KeyCode::Char('$') => Some((self.cursor, len)),
            KeyCode::Char('0') | KeyCode::Char('^') => Some((0, self.cursor)),
            KeyCode::Char('h') | KeyCode::Left => {
                Some((self.cursor.saturating_sub(1), self.cursor))
            }
            KeyCode::Char('l') | KeyCode::Right => Some((self.cursor, (self.cursor + 1).min(len))),
            _ => None,
        };
        if let Some((start, end)) = range
            && start < end
        {
            self.vim_register = self.remove_char_range(start, end);
            self.cursor = start;
            self.refresh_bm25();
        }
        if op == 'c' && range.is_some() {
            self.enter_insert(InsertAt::Here);
        }
    }

    fn vim_visual_key(&mut self, key: KeyEvent) {
        let len = self.input.chars().count();
        if len == 0 {
            self.vim_mode = VimMode::Normal;
            return;
        }
        let max = len - 1;
        match key.code {
            KeyCode::Esc | KeyCode::Char('v') => self.vim_mode = VimMode::Normal,
            KeyCode::Char('h') | KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Char('l') | KeyCode::Right => self.cursor = (self.cursor + 1).min(max),
            KeyCode::Char('0') | KeyCode::Char('^') | KeyCode::Home => self.cursor = 0,
            KeyCode::Char('$') | KeyCode::End => self.cursor = max,
            KeyCode::Char('w') => {
                let chars: Vec<char> = self.input.chars().collect();
                self.cursor = next_word_start(&chars, self.cursor).min(max);
            }
            KeyCode::Char('b') => {
                let chars: Vec<char> = self.input.chars().collect();
                self.cursor = prev_word_start(&chars, self.cursor);
            }
            KeyCode::Char('o') => std::mem::swap(&mut self.cursor, &mut self.visual_anchor),
            KeyCode::Char('d') | KeyCode::Char('x') => self.visual_delete(),
            KeyCode::Char('c') => {
                self.visual_delete();
                self.enter_insert(InsertAt::Here);
            }
            KeyCode::Char('y') => {
                let (start, end) = self.visual_range();
                let chars: Vec<char> = self.input.chars().collect();
                self.vim_register = chars[start..end].iter().collect();
                self.cursor = start;
                self.vim_mode = VimMode::Normal;
            }
            _ => {}
        }
    }

    /// The VISUAL selection as a half-open char range (both ends inclusive,
    /// Vim-style; cursor is clamped to the last char while in VISUAL).
    fn visual_range(&self) -> (usize, usize) {
        let a = self.visual_anchor.min(self.cursor);
        let b = self.visual_anchor.max(self.cursor);
        (a, (b + 1).min(self.input.chars().count()))
    }

    fn visual_delete(&mut self) {
        let (start, end) = self.visual_range();
        self.vim_register = self.remove_char_range(start, end);
        self.cursor = start;
        self.vim_mode = VimMode::Normal;
        self.refresh_bm25();
    }

    /// Remove `[start, end)` (char offsets) from the input, returning the
    /// removed text.
    fn remove_char_range(&mut self, start: usize, end: usize) -> String {
        let bs = byte_index(&self.input, start);
        let be = byte_index(&self.input, end);
        let removed = self.input[bs..be].to_string();
        self.input.replace_range(bs..be, "");
        removed
    }

    fn vim_paste(&mut self, after: bool) {
        if self.vim_register.is_empty() {
            return;
        }
        let len = self.input.chars().count();
        let at = if after {
            (self.cursor + 1).min(len)
        } else {
            self.cursor.min(len)
        };
        let idx = byte_index(&self.input, at);
        let register = self.vim_register.clone();
        self.input.insert_str(idx, &register);
        self.cursor = at + register.chars().count();
        self.refresh_bm25();
    }

    fn enter_insert(&mut self, at: InsertAt) {
        let len = self.input.chars().count();
        self.cursor = match at {
            InsertAt::Here => self.cursor.min(len),
            InsertAt::After => (self.cursor + 1).min(len),
            InsertAt::Start => 0,
            InsertAt::End => len,
        };
        self.vim_mode = VimMode::Insert;
        self.vim_focus = FocusPane::Input;
        if self.pane_focus == PaneFocus::Related {
            self.pane_focus = PaneFocus::Results;
            self.related_selected = None;
        }
        if self.pane_focus == PaneFocus::Image {
            self.pane_focus = PaneFocus::Results;
            self.image_selected = None;
            self.detail_follow_image = false;
        }
    }

    fn set_focus(&mut self, pane: FocusPane) {
        self.vim_focus = pane;
        if self.pane_focus == PaneFocus::Related {
            self.pane_focus = PaneFocus::Results;
            self.related_selected = None;
        }
        if self.pane_focus == PaneFocus::Image {
            self.pane_focus = PaneFocus::Results;
            self.image_selected = None;
            self.detail_follow_image = false;
        }
        // INSERT only makes sense while the input pane is focused.
        if pane != FocusPane::Input && self.vim_mode == VimMode::Insert {
            self.vim_mode = VimMode::Normal;
        }
    }

    /// Shift+J: focus the next pane, Input → Results → Detail → Input.
    fn cycle_focus(&mut self) {
        self.set_focus(match self.vim_focus {
            FocusPane::Input => FocusPane::Results,
            FocusPane::Results => FocusPane::Detail,
            FocusPane::Detail => FocusPane::Input,
        });
    }

    /// j/k (and ↑↓ in NORMAL) act on the focused pane only: move the Results
    /// selection, or scroll Detail one row. The input line is a single row,
    /// so while it's focused they do nothing (like j/k in a one-line Vim
    /// buffer) — they must not reach over and move Results.
    fn vim_line(&mut self, delta: i64) {
        match self.vim_focus {
            FocusPane::Input => {}
            FocusPane::Results => self.move_selection(delta),
            FocusPane::Detail => {
                self.detail_scroll = if delta > 0 {
                    self.detail_scroll.saturating_add(1)
                } else {
                    self.detail_scroll.saturating_sub(1)
                };
                self.detail_follow_related = false;
                self.detail_follow_image = false;
            }
        }
    }

    /// Ctrl-d/u (half page) and Ctrl-f/b (full page) on the focused pane.
    /// Results scrolls its viewport without moving the selection, like the
    /// mouse wheel; Detail scrolls its text; the (single-row) input pane has
    /// nothing to scroll, so they're no-ops while it's focused.
    fn vim_scroll(&mut self, dir: i64, full: bool) {
        if self.vim_focus == FocusPane::Input {
            return;
        }
        let (area, scroll) = if self.vim_focus == FocusPane::Detail {
            (self.detail_area, &mut self.detail_scroll)
        } else {
            (self.list_area, &mut self.results_scroll)
        };
        let page = area.height.saturating_sub(2).max(1);
        let step = if full { page } else { (page / 2).max(1) };
        *scroll = if dir > 0 {
            scroll.saturating_add(step)
        } else {
            scroll.saturating_sub(step)
        };
        if self.vim_focus == FocusPane::Detail {
            self.detail_follow_related = false;
            self.detail_follow_image = false;
        } else {
            self.scroll_follow_selection = false;
        }
    }

    /// gg / G: jump the focused pane to its top/bottom (first/last result,
    /// or the start/end of Detail — the draw pass clamps the overshoot).
    /// No-ops while the single-line input pane is focused, like j/k.
    fn vim_goto(&mut self, bottom: bool) {
        match self.vim_focus {
            FocusPane::Input => {}
            FocusPane::Detail => {
                self.detail_scroll = if bottom { u16::MAX } else { 0 };
                self.detail_follow_related = false;
                self.detail_follow_image = false;
            }
            FocusPane::Results => {
                if !self.results.is_empty() {
                    self.selected = Some(if bottom { self.results.len() - 1 } else { 0 });
                    self.detail_scroll = 0;
                    self.scroll_follow_selection = true;
                }
            }
        }
    }

    /// Switch keybinding schemes (config toggle or `/vim`), effective
    /// immediately. Entering Vim starts in INSERT with the input focused, so
    /// the status bar shows `-- INSERT --` the moment it flips and typing
    /// keeps working either way.
    fn set_key_mode(&mut self, mode: KeyMode) {
        self.cfg.keys = mode;
        self.vim_mode = VimMode::Insert;
        self.vim_pending = None;
        self.vim_focus = FocusPane::Input;
        self.pane_focus = PaneFocus::Results;
        self.related_selected = None;
        self.image_selected = None;
        self.detail_follow_image = false;
    }

    fn toggle_key_mode(&mut self) {
        self.set_key_mode(match self.cfg.keys {
            KeyMode::Normal => KeyMode::Vim,
            KeyMode::Vim => KeyMode::Normal,
        });
    }

    /// Handles keys while a `Help`/`Config` overlay is showing. Both screens
    /// intercept navigation/scroll keys — the arrow-key style and the Vim
    /// style are always accepted here, regardless of the active keybinding
    /// scheme, so they work the same either way. Everything else closes the
    /// overlay and re-dispatches through the normal path, so typing
    /// immediately continues as a new search.
    fn handle_overlay_key(&mut self, key: KeyEvent) {
        if self.overlay == Overlay::Help {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            match key.code {
                KeyCode::Esc => {
                    self.overlay = Overlay::None;
                    return;
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.help_scroll = self.help_scroll.saturating_sub(1);
                    return;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.help_scroll = self.help_scroll.saturating_add(1);
                    return;
                }
                KeyCode::PageUp => {
                    self.help_scroll = self.help_scroll.saturating_sub(DETAIL_SCROLL_STEP);
                    return;
                }
                KeyCode::PageDown => {
                    self.help_scroll = self.help_scroll.saturating_add(DETAIL_SCROLL_STEP);
                    return;
                }
                KeyCode::Char('u') | KeyCode::Char('b') if ctrl => {
                    self.help_scroll = self.help_scroll.saturating_sub(DETAIL_SCROLL_STEP);
                    return;
                }
                KeyCode::Char('d') | KeyCode::Char('f') if ctrl => {
                    self.help_scroll = self.help_scroll.saturating_add(DETAIL_SCROLL_STEP);
                    return;
                }
                _ => {}
            }
        } else if self.overlay == Overlay::Config {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            let n = self.config_fields().len();
            match key.code {
                KeyCode::Esc => {
                    self.overlay = Overlay::None;
                    return;
                }
                KeyCode::Char('u') if ctrl => {
                    self.config_scroll = self.config_scroll.saturating_sub(DETAIL_SCROLL_STEP);
                    return;
                }
                KeyCode::Char('d') if ctrl => {
                    self.config_scroll = self.config_scroll.saturating_add(DETAIL_SCROLL_STEP);
                    return;
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.config_cursor = (self.config_cursor + n - 1) % n;
                    return;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.config_cursor = (self.config_cursor + 1) % n;
                    return;
                }
                KeyCode::PageUp => {
                    self.config_scroll = self.config_scroll.saturating_sub(DETAIL_SCROLL_STEP);
                    return;
                }
                KeyCode::PageDown => {
                    self.config_scroll = self.config_scroll.saturating_add(DETAIL_SCROLL_STEP);
                    return;
                }
                KeyCode::Left | KeyCode::Char('h') => {
                    self.adjust_config_field(-1.0);
                    return;
                }
                KeyCode::Right | KeyCode::Char('l') => {
                    self.adjust_config_field(1.0);
                    return;
                }
                KeyCode::Enter | KeyCode::Char(' ') => {
                    self.activate_config_field();
                    return;
                }
                _ => {}
            }
        }

        self.overlay = Overlay::None;
        self.handle_key(key);
    }

    /// Enter/Space on the focused config field: Model/Offline cycle/toggle
    /// forward; a weight row resets to its default.
    fn activate_config_field(&mut self) {
        match self.focused_config_field() {
            ConfigField::Model => self.cycle_model(true),
            ConfigField::Offline => self.toggle_offline(),
            ConfigField::Keybindings => self.toggle_key_mode(),
            ConfigField::WeightBm25 => {
                self.cfg.weights.bm25 = CustomWeights::default().bm25;
            }
            ConfigField::WeightSmall => {
                self.cfg.weights.small = CustomWeights::default().small;
            }
            ConfigField::WeightLarge => {
                self.cfg.weights.large = CustomWeights::default().large;
            }
        }
    }

    /// ←/→ on the focused config field: Model/Offline step through their
    /// options; a weight row nudges its coefficient by ±STEP (live).
    fn adjust_config_field(&mut self, dir: f64) {
        match self.focused_config_field() {
            ConfigField::Model => self.cycle_model(dir > 0.0),
            ConfigField::Offline => self.toggle_offline(),
            ConfigField::Keybindings => self.toggle_key_mode(),
            ConfigField::WeightBm25 => bump_weight(&mut self.cfg.weights.bm25, dir),
            ConfigField::WeightSmall => bump_weight(&mut self.cfg.weights.small, dir),
            ConfigField::WeightLarge => bump_weight(&mut self.cfg.weights.large, dir),
        }
    }

    /// Cycle the semantic model. Order is small → large → max → none, with
    /// `custom` inserted before `none` only under `--debug`.
    fn cycle_model(&mut self, forward: bool) {
        let order: &[ModelSel] = if self.cfg.debug {
            &[
                ModelSel::Single(ModelSize::Small),
                ModelSel::Single(ModelSize::Large),
                ModelSel::Max,
                ModelSel::Custom,
                ModelSel::Off,
            ]
        } else {
            &[
                ModelSel::Single(ModelSize::Small),
                ModelSel::Single(ModelSize::Large),
                ModelSel::Max,
                ModelSel::Off,
            ]
        };
        let cur = order.iter().position(|&m| m == self.cfg.model).unwrap_or(0);
        let next = if forward {
            (cur + 1) % order.len()
        } else {
            (cur + order.len() - 1) % order.len()
        };
        self.reload_semantic(order[next]);
    }

    fn toggle_offline(&mut self) {
        self.cfg.offline = !self.cfg.offline;
        // Convenience retry: if we'd previously failed only because we were
        // offline, going back online should just work again.
        if !self.cfg.offline && matches!(self.sem_state, SemState::Failed { invariant: false }) {
            self.reload_semantic(self.cfg.model);
        }
    }

    /// Fuse the last-query snapshot with the current custom weights — the
    /// source for the `/config` live preview.
    fn custom_preview(&self) -> Vec<(u32, f64)> {
        hybrid_custom(&self.snap_bm25, &self.snap_semantic, &self.cfg.weights)
    }

    fn submit(&mut self) {
        // Submit: semantic + RRF (fires immediately, or as soon as the model
        // is ready). Re-arm even if this seq was already requested (e.g. the
        // response was stale or lost).
        self.force_semantic = true;
        self.last_requested_seq = self.seq.saturating_sub(1).min(self.last_requested_seq);
    }

    fn submit_or_run_command(&mut self) {
        let Some(cmd) = parse_command(&self.input) else {
            self.submit();
            return;
        };
        self.input.clear();
        self.cursor = 0;
        self.command_error = None;
        match cmd {
            ParsedCommand::Exit => self.should_quit = true,
            ParsedCommand::Help => {
                self.overlay = Overlay::Help;
                self.help_scroll = 0;
            }
            ParsedCommand::Config => {
                self.overlay = Overlay::Config;
                self.config_cursor = 0;
                self.config_scroll = 0;
            }
            ParsedCommand::Semantic(size) => self.reload_semantic(size),
            ParsedCommand::ToggleVim => self.toggle_key_mode(),
            ParsedCommand::Redraw => self.force_redraw = true,
            ParsedCommand::Unknown(s) => {
                self.command_error = Some(format!("unknown command: {s} (try /help)"));
            }
        }
        self.refresh_bm25();
    }

    fn move_selection(&mut self, delta: i64) {
        if self.results.is_empty() {
            return;
        }
        let cur = self.selected.unwrap_or(0) as i64;
        let next = (cur + delta).clamp(0, self.results.len() as i64 - 1) as usize;
        self.selected = Some(next);
        self.detail_scroll = 0;
        self.scroll_follow_selection = true;
    }

    fn toggle_related_focus(&mut self) {
        match self.pane_focus {
            PaneFocus::Results => {
                if self.current_related_count() > 0 {
                    self.pane_focus = PaneFocus::Related;
                    self.related_selected = Some(0);
                    self.detail_follow_related = true;
                    if self.cfg.keys == KeyMode::Vim {
                        self.vim_mode = VimMode::Normal;
                        self.vim_focus = FocusPane::Detail;
                    }
                } else if self.current_image_count() > 0 {
                    self.pane_focus = PaneFocus::Image;
                    self.image_selected = Some(0);
                    self.detail_follow_image = true;
                    if self.cfg.keys == KeyMode::Vim {
                        self.vim_mode = VimMode::Normal;
                        self.vim_focus = FocusPane::Detail;
                    }
                }
            }
            PaneFocus::Related => {
                if self.current_image_count() > 0 {
                    self.pane_focus = PaneFocus::Image;
                    self.related_selected = None;
                    self.image_selected = Some(0);
                    self.detail_follow_image = true;
                    if self.cfg.keys == KeyMode::Vim {
                        self.vim_focus = FocusPane::Detail;
                    }
                } else {
                    self.pane_focus = PaneFocus::Results;
                    self.related_selected = None;
                }
            }
            PaneFocus::Image => {
                self.pane_focus = PaneFocus::Results;
                self.image_selected = None;
                self.detail_follow_image = false;
            }
        }
    }

    /// Returns `true` if the key was consumed. `false` means "not a
    /// related-focus key" — the caller falls back to `Results` focus and
    /// normal key handling (e.g. typing to search).
    fn handle_related_focus_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc => {
                self.pane_focus = PaneFocus::Results;
                self.related_selected = None;
                true
            }
            // Tab keeps cycling (Related → Image → Results); it used to
            // return straight to Results, leaving the Image list unreachable
            // from the keyboard on any record that also has Related items.
            KeyCode::Tab => {
                self.toggle_related_focus();
                true
            }
            KeyCode::Up => {
                self.move_related_selection(-1);
                true
            }
            KeyCode::Down => {
                self.move_related_selection(1);
                true
            }
            KeyCode::Enter => {
                self.activate_related_selection();
                true
            }
            _ => {
                self.pane_focus = PaneFocus::Results;
                self.related_selected = None;
                false
            }
        }
    }

    fn move_related_selection(&mut self, delta: i64) {
        let len = self.current_related_count();
        if len == 0 {
            self.pane_focus = PaneFocus::Results;
            self.related_selected = None;
            return;
        }
        let cur = self.related_selected.unwrap_or(0) as i64;
        let next = (cur + delta).rem_euclid(len as i64) as usize;
        self.related_selected = Some(next);
        self.detail_follow_related = true;
    }

    fn activate_related_selection(&mut self) {
        let Some(i) = self.related_selected else {
            return;
        };
        let id = {
            let Some(data) = &self.data else { return };
            let Some(doc) = self.selected_doc() else {
                return;
            };
            let Some(id) = data.corpus.records[doc as usize].related.get(i).cloned() else {
                return;
            };
            id
        };
        self.jump_to_related(&id);
    }

    fn handle_image_focus_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc | KeyCode::Tab => {
                self.pane_focus = PaneFocus::Results;
                self.image_selected = None;
                self.detail_follow_image = false;
                true
            }
            KeyCode::Up => {
                self.move_image_selection(-1);
                true
            }
            KeyCode::Down => {
                self.move_image_selection(1);
                true
            }
            KeyCode::Enter | KeyCode::Char('o') => {
                self.activate_image_selection();
                true
            }
            _ => {
                self.pane_focus = PaneFocus::Results;
                self.image_selected = None;
                self.detail_follow_image = false;
                false
            }
        }
    }

    fn move_image_selection(&mut self, delta: i64) {
        let len = self.current_image_count();
        if len == 0 {
            self.pane_focus = PaneFocus::Results;
            self.image_selected = None;
            return;
        }
        let cur = self.image_selected.unwrap_or(0) as i64;
        let next = (cur + delta).rem_euclid(len as i64) as usize;
        self.image_selected = Some(next);
        self.detail_follow_image = true;
    }

    fn activate_image_selection(&mut self) {
        let Some(i) = self.image_selected else { return };
        let url = {
            let Some(data) = &self.data else { return };
            let Some(doc) = self.selected_doc() else {
                return;
            };
            let ans = &data.corpus.records[doc as usize].answer;
            let imgs = extract_images(ans);
            imgs.get(i).map(|(_, src)| src.clone()).unwrap_or_default()
        };
        if url.is_empty() {
            return;
        }
        self.open_url(&url);
    }

    fn open_url(&mut self, url: &str) {
        let full = resolve_image_url(url, |p| self.cfg.file_url(p));
        // `command_error` (not `warnings`) so the failure actually shows: the
        // status bar only ever displays the *first* warning, and Detail lists
        // warnings only while nothing is selected — never the case here.
        // The status-bar renderer adds its own "⚠ " prefix.
        match open::that_detached(&full) {
            Ok(()) => self.command_error = None,
            Err(e) => self.command_error = Some(format!("開けませんでした: {url} ({e})")),
        }
    }

    /// "Jump" to a related item by re-searching its first question — BM25's
    /// exact-question-match boost (+10, CLAUDE.md §6) reliably puts it at
    /// rank 0, so this reuses the whole existing search pipeline instead of
    /// needing a separate "pinned detail" state.
    fn jump_to_related(&mut self, target_id: &str) {
        let q = {
            let Some(data) = &self.data else { return };
            let Some(record) = data.corpus.records.iter().find(|r| r.id == target_id) else {
                self.command_error = Some(format!("related item {target_id} is not in the data"));
                return;
            };
            let Some(q) = record.questions.first().cloned() else {
                self.command_error = Some(format!("related item {target_id} has no question"));
                return;
            };
            q
        };
        self.input = q;
        self.cursor = self.input.chars().count();
        self.refresh_bm25();
        self.submit();
    }

    /// Switch the active semantic model at runtime, or turn it off entirely
    /// (`None`). Drops the old request sender (its worker thread's `recv()`
    /// then errors out and the thread exits) and, when switching to a model,
    /// hands `run_loop` a fresh channel to spawn a new worker for — tagged
    /// with a bumped generation so stale messages from the old worker are
    /// ignored (`handle_msg`'s `generation` checks).
    fn reload_semantic(&mut self, model: ModelSel) {
        self.cfg.model = model;
        self.sem_generation += 1;
        self.sem_error = None;
        if model.is_enabled() {
            let (tx, rx) = std_mpsc::channel();
            self.sem_tx = Some(tx);
            self.pending_sem_rx = Some(rx);
            self.sem_state = SemState::Init;
            self.phase = Some((
                format!("Switching to {} model…", model.label()),
                Instant::now(),
            ));
        } else {
            self.sem_tx = None;
            self.pending_sem_rx = None;
            self.sem_state = SemState::Disabled;
            self.phase = None;
            // Drop back to the BM25-only view immediately instead of
            // leaving a stale hybrid result set on screen.
            self.results = self.bm25_results.clone();
            self.results_mode = ResultsMode::Bm25;
            self.pending_sem = None;
            if self.selected.is_some_and(|i| i >= self.results.len()) {
                self.selected = (!self.results.is_empty()).then_some(0);
            }
        }
        // Leaving `custom` removes the weight rows from /config; keep the
        // cursor on a field that still exists.
        self.config_cursor = self.config_cursor.min(self.config_fields().len() - 1);
    }

    /// Bracketed paste into the query. Line breaks and tabs become spaces
    /// (pasting two lines must not glue their last/first words into one
    /// token); other control characters are dropped. A paste always means
    /// "search for this", so it also closes an open overlay.
    fn paste(&mut self, s: &str) {
        if !s.is_ascii() {
            self.force_redraw = true;
        }
        self.overlay = Overlay::None;
        for c in s.chars() {
            let c = if matches!(c, '\n' | '\r' | '\t') {
                ' '
            } else {
                c
            };
            if c.is_control() {
                continue;
            }
            let idx = byte_index(&self.input, self.cursor);
            self.input.insert(idx, c);
            self.cursor += 1;
        }
        self.refresh_bm25();
    }

    fn handle_mouse(&mut self, m: MouseEvent) {
        if self.overlay != Overlay::None {
            // Overlays scroll with the wheel; clicks are ignored (keyboard-driven).
            let scroll = match self.overlay {
                Overlay::Config => &mut self.config_scroll,
                Overlay::Help => &mut self.help_scroll,
                Overlay::None => unreachable!(),
            };
            match m.kind {
                MouseEventKind::ScrollUp => *scroll = scroll.saturating_sub(MOUSE_SCROLL_STEP),
                MouseEventKind::ScrollDown => *scroll = scroll.saturating_add(MOUSE_SCROLL_STEP),
                _ => {}
            }
            return;
        }
        let in_input = rect_contains(self.input_area, m.column, m.row);
        let in_list = rect_contains(self.list_area, m.column, m.row);
        let in_detail = rect_contains(self.detail_area, m.column, m.row);

        match m.kind {
            MouseEventKind::ScrollUp => {
                if in_list {
                    self.results_scroll = self.results_scroll.saturating_sub(MOUSE_SCROLL_STEP);
                    self.scroll_follow_selection = false;
                } else if in_detail {
                    self.detail_scroll = self.detail_scroll.saturating_sub(MOUSE_SCROLL_STEP);
                    self.detail_follow_related = false;
                    self.detail_follow_image = false;
                }
            }
            MouseEventKind::ScrollDown => {
                if in_list {
                    self.results_scroll = self.results_scroll.saturating_add(MOUSE_SCROLL_STEP);
                    self.scroll_follow_selection = false;
                } else if in_detail {
                    self.detail_scroll = self.detail_scroll.saturating_add(MOUSE_SCROLL_STEP);
                    self.detail_follow_related = false;
                    self.detail_follow_image = false;
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                // Under the Vim keymap a click also moves the pane focus,
                // matching what the highlighted border implies.
                if self.cfg.keys == KeyMode::Vim {
                    if in_input {
                        self.set_focus(FocusPane::Input);
                    } else if in_list {
                        self.set_focus(FocusPane::Results);
                    } else if in_detail {
                        self.set_focus(FocusPane::Detail);
                    }
                }
                if in_input {
                    // Place the cursor on the clicked character (either keymap).
                    let text_x = m
                        .column
                        .saturating_sub(self.input_area.x + 1 + INPUT_PROMPT.width() as u16)
                        .saturating_add(self.input_hscroll);
                    self.cursor = char_at_column(&self.input, text_x);
                } else if in_list {
                    let local_row = m.row.saturating_sub(self.list_area.y + 1);
                    let abs_row = (self.results_scroll + local_row) as usize;
                    if let Some(&item) = self.results_row_targets.get(abs_row) {
                        self.selected = Some(item);
                        self.detail_scroll = 0;
                        self.scroll_follow_selection = true;
                    }
                } else if in_detail {
                    let local_row = m.row.saturating_sub(self.detail_area.y + 1);
                    let abs_row = (self.detail_scroll + local_row) as usize;
                    // Image click has priority (separate vector)
                    if let Some(url) = self.image_row_targets.get(abs_row).cloned().flatten() {
                        self.open_url(&url);
                    } else if let Some(target_id) = self
                        .detail_row_targets
                        .get(abs_row)
                        .copied()
                        .flatten()
                        .and_then(|idx| {
                            self.data
                                .as_ref()
                                .and_then(|d| d.corpus.records.get(idx as usize))
                                .map(|r| r.id.clone())
                        })
                    {
                        self.jump_to_related(&target_id);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Nudge a custom RRF weight by ±`STEP`, rounded to one decimal (avoids float
/// drift like 1.9999) and clamped to `[MIN, MAX]`.
fn bump_weight(w: &mut f64, dir: f64) {
    let next = ((*w + dir * CustomWeights::STEP) * 10.0).round() / 10.0;
    *w = next.clamp(CustomWeights::MIN, CustomWeights::MAX);
}

/// A bordered pane block; the Vim keymap's focused pane gets a highlighted
/// border and title so Shift+HJKL focus is always visible.
fn pane_block(title: &str, focused: bool) -> Block<'static> {
    if focused {
        Block::bordered()
            .border_style(Style::default().fg(Color::Cyan))
            .title(Span::styled(
                title.to_string(),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ))
    } else {
        Block::bordered().title(title.to_string())
    }
}

fn rect_contains(rect: Rect, col: u16, row: u16) -> bool {
    col >= rect.x && col < rect.x + rect.width && row >= rect.y && row < rect.y + rect.height
}

fn byte_index(s: &str, char_offset: usize) -> usize {
    s.char_indices()
        .nth(char_offset)
        .map(|(i, _)| i)
        .unwrap_or(s.len())
}

/// Char offset in `s` whose rendered cell covers display column `x`
/// (0-based from the start of the text). Width-aware so a click on either
/// cell of a double-width CJK char lands on that char; past the end of the
/// text it clamps to the end (cursor after the last char).
fn char_at_column(s: &str, x: u16) -> usize {
    use unicode_width::UnicodeWidthChar;
    let mut w: u16 = 0;
    for (i, ch) in s.chars().enumerate() {
        let cw = ch.width().unwrap_or(0) as u16;
        if w + cw > x {
            return i;
        }
        w += cw;
    }
    s.chars().count()
}

/// Horizontal scroll for the query line: the smallest change from `current`
/// that keeps the cursor cell (`cursor_x`, display columns from the start of
/// `input`) inside a `width`-column viewport, snapped to a char boundary so a
/// double-width CJK char is never cut in half at the left edge. Also pulls the
/// view back when the text shrinks, so no blank space is left on the right.
fn input_hscroll(input: &str, cursor_x: u16, current: u16, width: u16) -> u16 {
    use unicode_width::UnicodeWidthChar;
    if width == 0 {
        return 0;
    }
    // Column at which each char starts (plus the end of the text).
    let mut starts: Vec<u16> = Vec::with_capacity(input.len() + 1);
    let mut col: u16 = 0;
    for ch in input.chars() {
        starts.push(col);
        col = col.saturating_add(ch.width().unwrap_or(0) as u16);
    }
    starts.push(col);
    let total = col;
    // Needed: scroll <= cursor_x and cursor_x < scroll + width; and no
    // scrolling past what the text (+1 cell for an end-of-line cursor) needs.
    let min_needed = (cursor_x + 1).saturating_sub(width);
    let max_useful = (total + 1).saturating_sub(width);
    let want = current.min(cursor_x).min(max_useful).max(min_needed);
    // Snap up to the next char start (never past the cursor, which is itself
    // at a char start).
    starts
        .into_iter()
        .find(|&s| s >= want)
        .unwrap_or(want)
        .min(cursor_x)
}

/// Rows `line` will occupy when wrapped to `width` columns. Delegates to
/// ratatui's own (CJK-aware) wrap algorithm via `Paragraph::line_count`
/// instead of hand-rolling word-wrap — critical because Japanese text has no
/// spaces, so a naive ASCII word-wrapper would never break it at all.
/// `line_count` sits behind ratatui's `unstable-rendered-line-info` feature
/// (Cargo.toml) — it's semver-exempt upstream, but it's the documented way
/// to get wrapped-row accounting, so this is the intended use, not a hack.
fn wrapped_row_count(line: &Line<'_>, width: u16) -> u16 {
    if width == 0 {
        return 1;
    }
    (Paragraph::new(line.clone())
        .wrap(Wrap { trim: false })
        .line_count(width) as u16)
        .max(1)
}

/// The semantic worker owns the `SemanticEngine` on its own thread; the
/// model loads (and on first run, downloads) behind the spinner while BM25
/// is already usable. All ranking logic lives in `engine` — this thread is
/// only channel plumbing. `generation` tags every outgoing message so `App` can
/// ignore messages from a worker generation it has since switched away from.
fn semantic_worker(
    cfg: Config,
    engine: Engine,
    generation: u64,
    req_rx: std_mpsc::Receiver<SemReq>,
    tx: std_mpsc::Sender<AppMsg>,
) {
    let mut sem = match SemanticEngine::load(&cfg, engine.corpus.clone()) {
        Ok(sem) => sem,
        Err(e) => {
            let invariant = matches!(e, SemanticError::Invariant(_));
            let _ = tx.send(AppMsg::SemanticDown {
                generation,
                error: e.to_string(),
                invariant,
            });
            return;
        }
    };
    let _ = tx.send(AppMsg::SemanticUp { generation });

    while let Ok(mut req) = req_rx.recv() {
        // Collapse a burst of requests down to the newest one.
        while let Ok(newer) = req_rx.try_recv() {
            req = newer;
        }
        let msg = match sem.rank(&req.q) {
            Ok(ranked) => AppMsg::SemanticRanked {
                generation,
                seq: req.seq,
                ranked,
            },
            Err(e) => AppMsg::SemanticQueryFailed {
                generation,
                seq: req.seq,
                invariant: matches!(e, SemanticError::Invariant(_)),
                error: e.to_string(),
            },
        };
        if tx.send(msg).is_err() {
            return;
        }
    }
}

pub fn run(cfg: Config) -> Result<()> {
    use std::io::IsTerminal;
    if !std::io::stdout().is_terminal() {
        bail!("stdout is not a terminal; use `physq search \"<query>\" --plain` for piped output");
    }

    let runtime = tokio::runtime::Runtime::new().context("failed to start async runtime")?;
    let (tx, rx) = std_mpsc::channel::<AppMsg>();

    {
        let cfg = cfg.clone();
        let tx_task = tx.clone();
        let tx_progress = tx.clone();
        runtime.spawn(async move {
            let progress = move |s: &str| {
                let _ = tx_progress.send(AppMsg::Progress(s.to_string()));
            };
            let result = Engine::load(&cfg, &progress).await;
            let _ = tx_task.send(AppMsg::Data(Box::new(result.map_err(|e| format!("{e:#}")))));
        });
    }

    let mut app = App::new(cfg);
    // ratatui::init()'s returned terminal writes straight to (blocking)
    // stdout; we only want its side effects (raw mode + alternate screen)
    // here and draw through our own FrameSink-backed terminal below, so a
    // slow terminal can never block this thread — see `spawn_terminal_writer`.
    let _ = ratatui::init();
    let (sink, committer) = frame_channel(spawn_terminal_writer());
    let mut terminal = ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(sink))
        .context("failed to create terminal")?;
    // Bracketed paste delivers a paste as one `Event::Paste` (see
    // `App::paste`). Without it the terminal types the clipboard key by key:
    // every char re-runs BM25, and a line break inside the pasted text
    // arrives as Enter and fires a submit/command mid-paste.
    let _ = execute!(std::io::stdout(), EnableMouseCapture, EnableBracketedPaste);
    let result = run_loop(&mut terminal, &mut app, rx, tx, &committer);

    // Teardown still writes straight to real (blocking) stdout — unlike the
    // interactive loop's draws, it isn't routed through `FrameSink`, since
    // `ratatui::restore()` owns that write internally. On a terminal that's
    // still not draining at all, that write can block same as it always
    // could; bound the wait so the process still exits promptly rather than
    // hanging on this one last (small, one-time) write. A timeout here just
    // means the alternate screen / raw mode may not get cleanly left — a
    // cosmetic problem the next terminal reset fixes — instead of a process
    // that won't quit.
    let (done_tx, done_rx) = std_mpsc::channel::<()>();
    std::thread::spawn(move || {
        let _ = execute!(
            std::io::stdout(),
            DisableBracketedPaste,
            DisableMouseCapture,
            SetCursorStyle::DefaultUserShape
        );
        ratatui::restore();
        let _ = done_tx.send(());
    });
    let _ = done_rx.recv_timeout(Duration::from_secs(2));

    result
}

/// What the hardware cursor should look like: a bar in INSERT, a block in
/// the Vim keymap's NORMAL/VISUAL modes (like Vim itself), the user's
/// default outside the Vim keymap. Tracked so the escape code is only
/// emitted on changes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CursorShape {
    Default,
    Bar,
    Block,
}

impl CursorShape {
    fn for_app(app: &App) -> Self {
        if app.cfg.keys != KeyMode::Vim {
            return CursorShape::Default;
        }
        match app.vim_mode {
            VimMode::Insert => CursorShape::Bar,
            VimMode::Normal | VimMode::Visual => CursorShape::Block,
        }
    }

    fn apply(self) {
        let style = match self {
            CursorShape::Default => SetCursorStyle::DefaultUserShape,
            CursorShape::Bar => SetCursorStyle::SteadyBar,
            CursorShape::Block => SetCursorStyle::SteadyBlock,
        };
        let _ = execute!(std::io::stdout(), style);
    }
}

/// Clear the whole screen and redraw every cell — used to recover from a screen
/// the terminal shifted/overwrote behind ratatui's back (see `HEAL_INTERVAL`).
///
/// Done **flash-free** by bracketing the whole thing in DECSET/DECRST 2026
/// (`BeginSynchronizedUpdate` / `EndSynchronizedUpdate`): a terminal that
/// supports it defers any visual repaint until the end marker arrives, so a
/// clear-then-redraw never shows as a blank frame no matter how the writes
/// land on the wire. That matters because a single `Backend::flush` is *not*
/// enough on its own — `queue!`'d content this size (a full screen of cells)
/// routinely exceeds one write(2)/pty-buffer's worth of bytes, so the flush
/// can leave the terminal mid-parse of a partially-applied clear. macOS
/// Terminal.app happens to swallow that without a visible flash; VTE-based
/// terminals (GNOME Terminal, xfce4-terminal — the Linux Mint default) do
/// not and show it as a flicker every `HEAL_INTERVAL`, hence this. On a
/// terminal with no 2026 support the begin/end markers are just ignored
/// (unknown CSI private-mode sequences are a documented no-op), so this is
/// safe everywhere and not only a fix for the terminals that need it.
///
/// `BeginSynchronizedUpdate` is `queue!`'d, not `execute!`'d, so it lands in
/// the *same* `FrameSink` frame as the clear + redrawn cells (they all go
/// out together on `terminal.draw()`'s own internal flush): a dropped frame
/// (see `FrameSink`) drops the whole bundle, never leaving unwrapped content
/// for a synchronized-update-aware terminal to render mid-transmission,
/// which would defeat the point of bracketing it at all.
fn full_repaint(terminal: &mut AppTerminal, app: &mut App) -> Result<()> {
    queue!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
    queue!(terminal.backend_mut(), Clear(ClearType::All))?;
    terminal.swap_buffers();
    terminal.draw(|frame| draw(frame, app))?;
    execute!(terminal.backend_mut(), EndSynchronizedUpdate)?;
    Ok(())
}

/// A `Write` sink that never touches the real terminal: it just accumulates
/// bytes in memory. `flush()` is a deliberate no-op — see `FrameCommitter`.
///
/// This (together with `FrameCommitter` and `spawn_terminal_writer`) is what
/// actually fixes the "Ctrl-C takes 20-30s" / "typed characters never
/// appear" bug, *and* avoids two regressions two earlier attempts at the
/// same fix introduced (tried and reverted — see git history):
///
/// 1. Setting stdout non-blocking to bound a stuck write turned out to make
///    **stdin** non-blocking too, since a real terminal session typically
///    has fd 0/1/2 share one open file description, and crossterm's reader
///    doesn't tolerate that — it silently stopped seeing *any* input,
///    confirmed with a synthetic pty (`event::poll` never returned true
///    again once the fd flags changed). Moving the actual (blocking,
///    ordinary) write to its own thread sidesteps this: stdin/stdout never
///    change blocking mode, so crossterm's reader is untouched.
/// 2. Dispatching a frame on every `Backend::flush()` call (rather than once
///    per full draw pass) tore frames apart: `Terminal::draw` flushes
///    *separately* for cell content vs. cursor repositioning
///    (`show_cursor`/`set_cursor_position` each call `execute!`, which
///    flushes immediately). Treating each as its own droppable unit meant
///    the cell-content frame could go through while the cursor-move frame
///    right after it got dropped (writer thread still busy) — leaving the
///    cursor wherever the last redrawn cell put it, i.e. near the bottom of
///    the screen after a full repaint, instead of at the input box. Making
///    `flush()` a no-op and only committing explicitly (`FrameCommitter`,
///    called once per `terminal.draw()` / `full_repaint()` from `run_loop`)
///    bundles an entire draw pass — cell diffs, show/hide cursor, cursor
///    repositioning, and (for `full_repaint`) the Begin/EndSynchronizedUpdate
///    bracket — into one atomic frame no matter how many times ratatui
///    flushes internally while producing it.
///
/// Either way, each committed frame is sent to the writer thread as one
/// atomic chunk — the whole thing goes through, or (if the writer thread is
/// still busy with a previous frame, i.e. the terminal is stalled) this one
/// is dropped outright, never partially written.
struct FrameSink {
    buf: Rc<RefCell<Vec<u8>>>,
}

impl std::io::Write for FrameSink {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.borrow_mut().extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Dispatches whatever the paired `FrameSink` accumulated since the last
/// commit, as one atomic frame, to the background terminal-writer thread
/// (see `spawn_terminal_writer`). See `FrameSink`'s doc comment for why this
/// has to be a separate, explicit, once-per-draw-pass step rather than
/// happening on every `Write::flush()`.
struct FrameCommitter {
    buf: Rc<RefCell<Vec<u8>>>,
    tx: std_mpsc::SyncSender<Vec<u8>>,
}

impl FrameCommitter {
    fn commit(&self) {
        let mut buf = self.buf.borrow_mut();
        if !buf.is_empty() {
            let frame = std::mem::take(&mut *buf);
            // Bounded channel (capacity 1) + try_send: if the writer thread
            // is still blocked flushing a previous frame to a stalled
            // terminal, drop this one rather than block the render loop or
            // let frames pile up — the next successful frame (this tick's
            // heal retry, or the next HEAL_INTERVAL) supersedes it anyway.
            let _ = self.tx.try_send(frame);
        }
    }
}

/// Builds a `FrameSink`/`FrameCommitter` pair sharing one accumulation
/// buffer: draws write into the sink (via the backend), `run_loop` commits
/// through the committer once each draw pass is complete.
fn frame_channel(tx: std_mpsc::SyncSender<Vec<u8>>) -> (FrameSink, FrameCommitter) {
    let buf = Rc::new(RefCell::new(Vec::new()));
    (
        FrameSink {
            buf: Rc::clone(&buf),
        },
        FrameCommitter { buf, tx },
    )
}

/// Owns the real stdout on its own thread and performs the actual
/// (ordinary, blocking) terminal writes there — see `FrameSink`. A stalled
/// terminal blocks this thread for as long as it takes, which is fine: nothing
/// else waits on it, so the render loop and Ctrl-C handling stay responsive.
fn spawn_terminal_writer() -> std_mpsc::SyncSender<Vec<u8>> {
    use std::io::Write as _;
    let (tx, rx) = std_mpsc::sync_channel::<Vec<u8>>(1);
    std::thread::spawn(move || {
        let mut stdout = std::io::stdout();
        while let Ok(frame) = rx.recv() {
            let _ = stdout.write_all(&frame);
            let _ = stdout.flush();
        }
    });
    tx
}

/// The TUI's terminal type: `DefaultTerminal` (`CrosstermBackend<Stdout>`)
/// with real stdout swapped for the in-memory `FrameSink` (see there).
type AppTerminal = ratatui::Terminal<ratatui::backend::CrosstermBackend<FrameSink>>;

fn run_loop(
    terminal: &mut AppTerminal,
    app: &mut App,
    rx: std_mpsc::Receiver<AppMsg>,
    tx: std_mpsc::Sender<AppMsg>,
    committer: &FrameCommitter,
) -> Result<()> {
    let mut cursor_shape = CursorShape::Default;
    let mut last_heal = Instant::now();
    loop {
        while let Ok(msg) = rx.try_recv() {
            app.handle_msg(msg);
        }
        // The semantic worker is (re)spawned lazily whenever a new request
        // channel shows up — on initial data load and on every `/semantic`
        // switch alike.
        if let Some(req_rx) = app.pending_sem_rx.take()
            && let Some(engine) = &app.data
        {
            let cfg = app.cfg.clone();
            let engine = engine.clone();
            let tx = tx.clone();
            let generation = app.sem_generation;
            std::thread::spawn(move || semantic_worker(cfg, engine, generation, req_rx, tx));
        }
        app.maybe_request_semantic();

        let desired = CursorShape::for_app(app);
        if desired != cursor_shape {
            desired.apply();
            cursor_shape = desired;
        }

        // Full-repaint this frame if something asked for it (Ctrl-L, /redraw,
        // an IME commit) or the periodic self-heal is due — otherwise a normal
        // diff draw. The heal is what survives macOS Terminal.app scrolling the
        // screen during IME composition, when we get no events to react to.
        if last_heal.elapsed() >= HEAL_INTERVAL {
            app.force_redraw = true;
        }
        if std::mem::take(&mut app.force_redraw) {
            full_repaint(terminal, app)?;
            last_heal = Instant::now();
        } else {
            terminal.draw(|frame| draw(frame, app))?;
        }
        // One atomic dispatch per draw pass, however many times ratatui
        // flushed internally while producing it — see `FrameSink`.
        committer.commit();

        if event::poll(Duration::from_millis(spinner::FRAME_MS))? {
            // Drain the whole burst before redrawing: an IME commit (or a
            // paste without bracketed paste) delivers one event per char,
            // and handling one event per frame would repaint per char. The
            // cap bounds a frame's latency under an endless event flood.
            for _ in 0..256 {
                match event::read()? {
                    Event::Key(key) => app.handle_key(key),
                    Event::Mouse(m) => app.handle_mouse(m),
                    Event::Paste(s) => app.paste(&s),
                    _ => {}
                }
                if app.should_quit || !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        }
        if app.should_quit {
            return Ok(());
        }
    }
}

fn draw(frame: &mut Frame, app: &mut App) {
    let [input_area, body, status_area] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    // ── input ──────────────────────────────────────────────────────────
    let vim = app.cfg.keys == KeyMode::Vim;
    app.input_area = input_area;
    let mut input_spans = vec![Span::styled(INPUT_PROMPT, Style::default().fg(Color::Cyan))];
    if vim && app.vim_mode == VimMode::Visual && !app.input.is_empty() {
        // Render the VISUAL selection inverted, like Vim's hl-Visual.
        let (start, end) = app.visual_range();
        let bs = byte_index(&app.input, start);
        let be = byte_index(&app.input, end);
        input_spans.push(Span::raw(app.input[..bs].to_string()));
        input_spans.push(Span::styled(
            app.input[bs..be].to_string(),
            Style::default().add_modifier(Modifier::REVERSED),
        ));
        input_spans.push(Span::raw(app.input[be..].to_string()));
    } else {
        input_spans.push(Span::raw(app.input.as_str()));
    }
    let prompt = input_spans.remove(0);
    let block = pane_block(" Physics Notes ", vim && app.vim_focus == FocusPane::Input);
    let inner = block.inner(input_area);
    frame.render_widget(block, input_area);
    let prefix_width = (INPUT_PROMPT.width() as u16).min(inner.width);
    let text_area = Rect {
        x: inner.x + prefix_width,
        width: inner.width - prefix_width,
        ..inner
    };
    let cursor_x = {
        let byte = byte_index(&app.input, app.cursor);
        app.input[..byte].width() as u16
    };
    app.input_hscroll = input_hscroll(&app.input, cursor_x, app.input_hscroll, text_area.width);
    frame.render_widget(
        Paragraph::new(Line::from(prompt)),
        Rect {
            width: prefix_width,
            ..inner
        },
    );
    frame.render_widget(
        Paragraph::new(Line::from(input_spans)).scroll((0, app.input_hscroll)),
        text_area,
    );
    if text_area.width > 0 && inner.height > 0 {
        frame.set_cursor_position(Position::new(
            text_area.x + cursor_x - app.input_hscroll,
            text_area.y,
        ));
    }

    if app.overlay != Overlay::None {
        draw_overlay(frame, app, body);
        render_status(frame, app, status_area);
        return;
    }

    // ── body ───────────────────────────────────────────────────────────
    let [list_area, detail_area] =
        Layout::horizontal([Constraint::Percentage(42), Constraint::Percentage(58)]).areas(body);
    app.list_area = list_area;
    app.detail_area = detail_area;

    draw_results(frame, app, list_area);
    draw_detail(frame, app, detail_area);

    // ── status ─────────────────────────────────────────────────────────
    render_status(frame, app, status_area);
}

/// Results is a hand-rolled listbox on top of one `Paragraph` (not
/// `List`/`ListState`): questions wrap naturally via ratatui's own wrap
/// algorithm (`Wrap{trim:false}`), and `wrapped_row_count` (same algorithm,
/// called per-line) gives us exact row accounting for scroll-into-view math
/// and mouse-click hit-testing, without duplicating ratatui's wrapping.
fn draw_results(frame: &mut Frame, app: &mut App, area: Rect) {
    let mode_label = match app.results_mode {
        ResultsMode::Bm25 => "BM25",
        ResultsMode::Hybrid => "Hybrid (BM25+semantic RRF)",
    };
    let title = format!(" Results · {} · {} ", mode_label, app.results.len());
    let block = pane_block(
        &title,
        app.cfg.keys == KeyMode::Vim && app.vim_focus == FocusPane::Results,
    );
    let inner = block.inner(area);
    let inner_width = inner.width.max(1);
    let inner_height = inner.height;

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut row_of_item: Vec<usize> = Vec::new();

    if let Some(data) = &app.data {
        for (i, &(doc, score)) in app.results.iter().enumerate() {
            let record = &data.corpus.records[doc as usize];
            let q = record
                .questions
                .first()
                .map(String::as_str)
                .unwrap_or("(no question)");
            let selected = app.selected == Some(i);
            let marker = if selected { "▌ " } else { "  " };
            let q_style = if selected {
                Style::default()
                    .add_modifier(Modifier::BOLD)
                    .fg(Color::White)
                    .bg(Color::Indexed(238))
            } else {
                Style::default()
            };
            let q_line = Line::from(vec![
                Span::raw(marker),
                Span::styled(q.to_string(), q_style),
            ]);
            let rows = wrapped_row_count(&q_line, inner_width);
            for _ in 0..rows {
                row_of_item.push(i);
            }
            lines.push(q_line);

            // The unselected score line is intentionally dim (DarkGray); once
            // selected it sits on the Indexed(238) highlight, where DarkGray
            // text would blend into the background — flip it to White (the
            // opposite end of the contrast range) so it stays readable
            // without changing the highlight color itself.
            let score_style = if selected {
                Style::default().fg(Color::White).bg(Color::Indexed(238))
            } else {
                Style::default().fg(Color::DarkGray)
            };
            let score_line = Line::styled(format!("    {score:.4}"), score_style);
            for _ in 0..wrapped_row_count(&score_line, inner_width) {
                row_of_item.push(i);
            }
            lines.push(score_line);
        }
    }

    let total_rows = row_of_item.len() as u16;
    if app.scroll_follow_selection
        && let Some(sel) = app.selected
    {
        let start = row_of_item.iter().position(|&x| x == sel);
        let end = row_of_item.iter().rposition(|&x| x == sel);
        if let (Some(start), Some(end)) = (start, end) {
            let (start, end) = (start as u16, end as u16);
            if start < app.results_scroll {
                app.results_scroll = start;
            }
            if inner_height > 0 && end >= app.results_scroll + inner_height {
                app.results_scroll = end + 1 - inner_height;
            }
        }
    }
    app.results_scroll = app
        .results_scroll
        .min(total_rows.saturating_sub(inner_height));
    app.results_row_targets = row_of_item;

    let paragraph = Paragraph::new(Text::from(lines))
        .block(block)
        .wrap(Wrap { trim: false })
        .scroll((app.results_scroll, 0));
    frame.render_widget(paragraph, area);
}

/// Owns the parallel `lines`/`targets` vectors while building Detail text so
/// every push keeps them aligned (`targets[i]` is the jump target, if any,
/// for `lines[i]`). `related_rows[k]` is the line index of the k-th Related
/// entry, for scroll-into-view while browsing Related.
#[derive(Default)]
struct LineBuilder {
    lines: Vec<Line<'static>>,
    targets: Vec<Option<u32>>,
    related_rows: Vec<usize>,
    image_rows: Vec<usize>,
    image_targets: Vec<Option<String>>,
}

impl LineBuilder {
    fn push(&mut self, line: Line<'static>) {
        self.lines.push(line);
        self.targets.push(None);
        self.image_targets.push(None);
    }

    fn push_related(&mut self, line: Line<'static>, target: Option<u32>) {
        self.related_rows.push(self.lines.len());
        self.lines.push(line);
        self.targets.push(target);
        self.image_targets.push(None);
    }

    fn push_image(&mut self, line: Line<'static>, url: String) {
        self.image_rows.push(self.lines.len());
        self.lines.push(line);
        self.targets.push(None);
        self.image_targets.push(Some(url));
    }

    fn finish(
        self,
    ) -> (
        Vec<Line<'static>>,
        Vec<Option<u32>>,
        Vec<usize>,
        Vec<Option<String>>,
        Vec<usize>,
    ) {
        (
            self.lines,
            self.targets,
            self.related_rows,
            self.image_targets,
            self.image_rows,
        )
    }
}

/// One display unit of an `answer` in the Detail pane: a text line, or the
/// selectable row for `refs[i]`.
#[derive(Debug, PartialEq)]
enum AnswerPiece {
    Text(String),
    Image(usize),
}

/// Lay out `answer` as text lines interleaved with image rows. Text keeps
/// `str::lines()` semantics (blank lines preserved, `\r\n` handled, no
/// phantom line after a final newline); the text immediately before/after an
/// image on the same line is kept only if it isn't blank, so
/// `"see: ![a](x.jpg) done"` becomes `"see: "`, the image row, `" done"`.
/// `refs` must be sorted and non-overlapping (as `image_refs` returns them).
fn answer_pieces(answer: &str, refs: &[ImageRef]) -> Vec<AnswerPiece> {
    fn push_segment(out: &mut Vec<AnswerPiece>, seg: &str, after_img: bool, before_img: bool) {
        if seg.is_empty() {
            return;
        }
        let mut parts: Vec<&str> = seg.split('\n').collect();
        // `lines()` doesn't yield an empty line after a trailing newline at
        // the very end of the text (an image follows otherwise).
        if !before_img && parts.len() > 1 && parts.last() == Some(&"") {
            parts.pop();
        }
        let n = parts.len();
        for (k, part) in parts.into_iter().enumerate() {
            let part = part.strip_suffix('\r').unwrap_or(part);
            let fragment = (k == 0 && after_img) || (k + 1 == n && before_img);
            if fragment && part.trim().is_empty() {
                continue;
            }
            out.push(AnswerPiece::Text(part.to_string()));
        }
    }

    let mut out = Vec::new();
    let mut cursor = 0;
    for (i, r) in refs.iter().enumerate() {
        if r.start < cursor || r.end > answer.len() {
            continue; // defensive: overlapping/out-of-range span
        }
        push_segment(&mut out, &answer[cursor..r.start], cursor > 0, true);
        out.push(AnswerPiece::Image(i));
        cursor = r.end;
    }
    push_segment(&mut out, &answer[cursor..], cursor > 0, false);
    out
}

fn detail_lines(
    app: &App,
) -> (
    Vec<Line<'static>>,
    Vec<Option<u32>>,
    Vec<usize>,
    Vec<Option<String>>,
    Vec<usize>,
) {
    let mut b = LineBuilder::default();

    if app.is_command_input() {
        let heading = Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD);

        // Typing `/semantic` opens a screen explaining each model, mirroring
        // how `/` alone lists the commands.
        let cmd_body = app.input.trim_start();
        let cmd_body = cmd_body.get(1..).unwrap_or("");
        if cmd_body.starts_with("semantic") {
            b.push(Line::styled("Semantic model  (/semantic <name>)", heading));
            b.push(Line::raw(""));
            for (name, desc) in MODEL_DESCRIPTIONS {
                b.push(Line::from(vec![
                    Span::styled(
                        format!("{name:<8}"),
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw((*desc).to_string()),
                ]));
            }
            b.push(Line::raw(""));
            b.push(Line::styled(
                "Enter to apply — e.g.  /semantic max",
                Style::default().fg(Color::DarkGray),
            ));
            if let Some(err) = &app.command_error {
                b.push(Line::raw(""));
                b.push(Line::styled(
                    format!("⚠ {err}"),
                    Style::default().fg(Color::Yellow),
                ));
            }
            return b.finish();
        }

        b.push(Line::styled("Commands", heading));
        b.push(Line::raw("/semantic                  switch the embedding"));
        b.push(Line::raw("/config                    settings"));
        b.push(Line::raw(
            "/vim                       toggle Vim keybindings",
        ));
        b.push(Line::raw("/help                      shortcut reference"));
        b.push(Line::raw("/exit (or /quit, /q)       quit"));
        if let Some(err) = &app.command_error {
            b.push(Line::raw(""));
            b.push(Line::styled(
                format!("⚠ {err}"),
                Style::default().fg(Color::Yellow),
            ));
        }
        return b.finish();
    }

    if let Some(err) = &app.data_error {
        b.push(Line::styled(
            "Failed to load data:",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
        b.push(Line::raw(err.clone()));
        return b.finish();
    }
    let Some(data) = &app.data else {
        return b.finish();
    };
    let Some(doc) = app.selected_doc() else {
        let hint = if app.cfg.model.is_enabled() {
            "Type to search (BM25), press Enter for semantic + RRF."
        } else {
            "Type to search (BM25-only; semantic is disabled)."
        };
        b.push(Line::raw(hint));
        if let Some(err) = &app.command_error {
            b.push(Line::raw(""));
            b.push(Line::styled(
                format!("⚠ {err}"),
                Style::default().fg(Color::Yellow),
            ));
        }
        if !app.warnings.is_empty() {
            b.push(Line::raw(""));
            for w in &app.warnings {
                b.push(Line::styled(
                    format!("⚠ {w}"),
                    Style::default().fg(Color::Yellow),
                ));
            }
        }
        return b.finish();
    };
    let record = &data.corpus.records[doc as usize];
    let dim = Style::default().fg(Color::DarkGray);
    let heading = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);

    b.push(Line::styled(
        record.questions.join(" / "),
        Style::default().add_modifier(Modifier::BOLD),
    ));
    b.push(Line::styled(
        format!(
            "{} · {} · priority {}",
            record.category.join(", "),
            record.difficulty,
            record.effective_priority()
        ),
        dim,
    ));
    b.push(Line::styled(
        format!("id {} · updated {}", record.id, record.updated_at),
        dim,
    ));
    b.push(Line::raw(""));
    if !record.description.is_empty() {
        for l in record.description.lines() {
            b.push(Line::raw(l.to_string()));
        }
        b.push(Line::raw(""));
    }
    b.push(Line::styled("Answer", heading));
    // Images are located over the *whole* answer (fence-aware, document
    // order) — the same list `current_image_count` / `activate_image_selection`
    // index into — so the i-th highlighted row is always the i-th image that
    // Enter opens, even with multi-line code fences or mixed <img>/![]().
    let refs = image_refs(&record.answer);
    for piece in answer_pieces(&record.answer, &refs) {
        let img_idx = match piece {
            AnswerPiece::Text(t) => {
                b.push(Line::raw(t));
                continue;
            }
            AnswerPiece::Image(i) => i,
        };
        let media = &refs[img_idx];
        let ImageRef { alt, src, .. } = media;
        // videos open in the browser / default player just like images
        let icon = if media.is_video() { "🎬 " } else { "🖼 " };
        let focused = app.pane_focus == PaneFocus::Image && app.image_selected == Some(img_idx);
        let marker = if focused { "▸ " } else { "  " };
        let style = if focused {
            Style::default().fg(Color::White).bg(Color::Cyan)
        } else {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::UNDERLINED)
        };
        let lic = record.image_licenses.get(src).or_else(|| {
            let bn = src.split('/').next_back().unwrap_or(src);
            record
                .image_licenses
                .get(&format!("qa_images/{}", bn))
                .or_else(|| record.image_licenses.get(bn))
        });
        let lic_text = lic
            .map(|lc| {
                let mut t = String::new();
                if let Some(a) = &lc.attribution {
                    t.push_str(a);
                }
                if !lc.license.is_empty() && lc.license != "Apache-2.0" {
                    if !t.is_empty() {
                        t.push_str(&format!(" ({})", lc.license));
                    } else {
                        t = lc.license.clone();
                    }
                } else if !lc.license.is_empty() && lc.attribution.is_none() && t.is_empty() {
                    t = lc.license.clone();
                }
                if let Some(url) = &lc.url {
                    if !t.is_empty() {
                        t.push(' ');
                    }
                    t.push_str(url);
                }
                t
            })
            .unwrap_or_default();
        let mut spans = vec![
            Span::raw(marker.to_string()),
            Span::styled(icon.to_string(), dim),
            Span::styled(alt.clone(), style),
            Span::raw(format!("  ({})", src)),
        ];
        if !lic_text.is_empty() {
            spans.push(Span::styled(format!("  {}", lic_text), dim));
        }
        b.push_image(Line::from(spans), src.clone());
    }
    if !record.keywords.is_empty() {
        b.push(Line::raw(""));
        b.push(Line::styled(
            format!("keywords: {}", record.keywords.join(", ")),
            dim,
        ));
    }
    if !record.synonyms.is_empty() {
        b.push(Line::styled(
            format!("synonyms: {}", record.synonyms.join(", ")),
            dim,
        ));
    }
    if !record.related.is_empty() {
        b.push(Line::raw(""));
        let browse_hint = if app.cfg.keys == KeyMode::Vim {
            "Related (Tab to browse, j/k pick, Enter to jump)"
        } else {
            "Related (Tab to browse, Enter to jump)"
        };
        b.push(Line::styled(browse_hint, heading));
        for (i, id) in record.related.iter().enumerate() {
            let target = data
                .corpus
                .records
                .iter()
                .position(|r| &r.id == id)
                .map(|idx| idx as u32);
            let label = target
                .and_then(|idx| data.corpus.records[idx as usize].questions.first().cloned())
                .unwrap_or_else(|| id.clone());
            let focused = app.pane_focus == PaneFocus::Related && app.related_selected == Some(i);
            let marker = if focused { "▸ " } else { "  " };
            let style = if focused {
                Style::default().fg(Color::White).bg(Color::Cyan)
            } else if target.is_some() {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::UNDERLINED)
            } else {
                dim
            };
            b.push_related(
                Line::from(vec![Span::raw(marker), Span::styled(label, style)]),
                target,
            );
        }
    }
    b.finish()
}

fn draw_detail(frame: &mut Frame, app: &mut App, area: Rect) {
    let block = pane_block(
        " Detail ",
        app.cfg.keys == KeyMode::Vim && app.vim_focus == FocusPane::Detail,
    );
    let inner = block.inner(area);
    let inner_width = inner.width.max(1);
    let inner_height = inner.height;

    let (lines, line_targets, related_rows, image_line_targets, image_rows) = detail_lines(app);

    let mut row_targets: Vec<Option<u32>> = Vec::new();
    let mut image_row_targets: Vec<Option<String>> = Vec::new();
    let mut line_start_rows: Vec<u16> = Vec::with_capacity(lines.len());
    for (line, target, img_target) in lines
        .iter()
        .zip(line_targets.iter())
        .zip(image_line_targets.iter())
        .map(|((a, b), c)| (a, b, c))
    {
        line_start_rows.push(row_targets.len() as u16);
        let rows = wrapped_row_count(line, inner_width);
        for _ in 0..rows {
            row_targets.push(*target);
            image_row_targets.push(img_target.clone());
        }
    }
    let total_rows = row_targets.len() as u16;

    // Keep the keyboard-selected Related entry visible (same follow logic as
    // the Results selection) — it lives at the bottom of the Detail text, so
    // browsing it from an unscrolled pane would otherwise act blindly.
    if app.pane_focus == PaneFocus::Related
        && app.detail_follow_related
        && let Some(i) = app.related_selected
        && let Some(&li) = related_rows.get(i)
    {
        let start = line_start_rows[li];
        let end = start + wrapped_row_count(&lines[li], inner_width) - 1;
        if start < app.detail_scroll {
            app.detail_scroll = start;
        }
        if inner_height > 0 && end >= app.detail_scroll + inner_height {
            app.detail_scroll = end + 1 - inner_height;
        }
    }
    if app.pane_focus == PaneFocus::Image
        && app.detail_follow_image
        && let Some(i) = app.image_selected
        && let Some(&li) = image_rows.get(i)
    {
        let start = line_start_rows[li];
        let end = start + wrapped_row_count(&lines[li], inner_width) - 1;
        if start < app.detail_scroll {
            app.detail_scroll = start;
        }
        if inner_height > 0 && end >= app.detail_scroll + inner_height {
            app.detail_scroll = end + 1 - inner_height;
        }
    }

    app.detail_scroll = app
        .detail_scroll
        .min(total_rows.saturating_sub(inner_height));
    app.detail_row_targets = row_targets;
    app.image_row_targets = image_row_targets;

    let paragraph = Paragraph::new(Text::from(lines))
        .block(block)
        .wrap(Wrap { trim: false })
        .scroll((app.detail_scroll, 0));
    frame.render_widget(paragraph, area);
}

fn draw_overlay(frame: &mut Frame, app: &mut App, area: Rect) {
    match app.overlay {
        Overlay::Help => draw_help(frame, app, area),
        Overlay::Config => draw_config(frame, app, area),
        Overlay::None => {}
    }
}

fn draw_help(frame: &mut Frame, app: &mut App, area: Rect) {
    let heading = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let dim = Style::default().fg(Color::DarkGray);
    let mut lines = if app.cfg.keys == KeyMode::Vim {
        vec![
            Line::styled(
                "Keyboard — Vim keybindings (switch in /config, or /vim)",
                heading,
            ),
            Line::raw(
                "  i a I A           enter INSERT mode (type to search; Enter = semantic + RRF)",
            ),
            Line::raw("  Esc               INSERT/VISUAL → NORMAL (never quits)"),
            Line::raw("  /                 new search (clears the query, enters INSERT)"),
            Line::raw("  :                 command line (like `/`): :q quits, :config …"),
            Line::raw("  Shift-H/K/L       focus the Results / Input / Detail pane"),
            Line::raw("  Shift-J           focus the next pane (Input → Results → Detail → Input)"),
            Line::raw(
                "  j k (↑ ↓)         on the focused pane: move the Results selection / scroll Detail",
            ),
            Line::raw(
                "  gg / G            focused pane: first/last result, or top/bottom of Detail",
            ),
            Line::raw("  Ctrl-d/u, Ctrl-f/b   half/full-page scroll of the focused pane"),
            Line::raw("  h l w b 0 ^ $     cursor motions on the query line"),
            Line::raw(
                "  dd                clear the query (dw/db/d$/d0 delete parts; c… = change)",
            ),
            Line::raw("  x X D C p P       delete char/to-end, paste the last deleted/yanked text"),
            Line::raw(
                "  v                 VISUAL selection over the query (d/x/y/c, o swaps ends)",
            ),
            Line::raw(
                "  Tab               browse Related → Image → Results (Tab cycle); j/k pick, Enter jumps/opens",
            ),
            Line::raw(
                "  Ctrl-L            repaint now (screen also self-heals; fixes IME glitches)",
            ),
            Line::raw("  Ctrl-C / Ctrl-Q   quit (also /exit, /quit, /q)"),
        ]
    } else {
        vec![
            Line::styled(
                "Keyboard — Normal keybindings (switch in /config, or /vim)",
                heading,
            ),
            Line::raw("  type              instant BM25 search"),
            Line::raw("  Enter             semantic + RRF fusion (or run a /command)"),
            Line::raw("  ↑ ↓ / Ctrl-P/N    move selection in Results"),
            Line::raw("  PgUp / PgDn       scroll Detail"),
            Line::raw(
                "  Tab               browse Related → Image → Results (Tab cycle); ↑↓ pick, Enter jumps/opens image",
            ),
            Line::raw("  Esc               close this screen / exit Related / clear the query"),
            Line::raw(
                "  Ctrl-L            repaint now (screen also self-heals; fixes IME glitches)",
            ),
            Line::raw("  Ctrl-C / Ctrl-Q   quit (also /exit, /quit, /q)"),
        ]
    };
    lines.extend([
        Line::raw(""),
        Line::styled("Mouse", heading),
        Line::raw("  wheel over Results     scroll the list (selection unchanged)"),
        Line::raw("  wheel over Detail      scroll the text"),
        Line::raw("  wheel over /help /config   scroll that screen"),
        Line::raw("  click a result         select it"),
        Line::raw("  click a Related item   jump to it"),
        Line::raw("  click the input line   place the cursor (Vim: also focuses the pane)"),
        Line::raw(""),
        Line::styled("Commands", heading),
        Line::raw("  /semantic                 switch the embedding (type it for details)"),
        Line::raw("  /config                   settings screen"),
        Line::raw("  /vim                      toggle Vim keybindings"),
        Line::raw("  /redraw                   repaint the screen (same as Ctrl-L)"),
        Line::raw("  /help                     this screen"),
        Line::raw("  /exit (or /quit, /q)      quit"),
        Line::raw(""),
        Line::styled(
            "scroll: j/k ↑↓ PgUp/PgDn Ctrl-d/u or the wheel · close: Esc (or any other key)",
            dim,
        ),
    ]);

    let block = Block::bordered().title(" Help ");
    let inner = block.inner(area);
    let total_rows: u16 = lines
        .iter()
        .map(|l| wrapped_row_count(l, inner.width.max(1)))
        .sum();
    app.help_scroll = app.help_scroll.min(total_rows.saturating_sub(inner.height));

    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false })
            .scroll((app.help_scroll, 0)),
        area,
    );
}

fn draw_config(frame: &mut Frame, app: &mut App, area: Rect) {
    let heading = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let dim = Style::default().fg(Color::DarkGray);
    let mut lines = vec![
        Line::styled(
            "Settings  (↑↓/j·k select · ←→/h·l/Enter change · PgUp·PgDn/Ctrl-d·u scroll · Esc close)",
            heading,
        ),
        Line::raw(""),
    ];

    let focused = app.focused_config_field();
    let field_row = |label: &str, value: String, is_focused: bool| -> Line<'static> {
        let marker = if is_focused { "▸ " } else { "  " };
        let style = if is_focused {
            Style::default().fg(Color::White).bg(Color::Cyan)
        } else {
            Style::default()
        };
        Line::from(vec![
            Span::raw(marker),
            Span::styled(format!("{label:<16}"), style),
            Span::raw("  "),
            Span::styled(value, style),
        ])
    };
    // The per-model descriptions live under "Semantic status" below, so the
    // model value here is just the current selection.
    lines.push(field_row(
        "Semantic model",
        app.cfg.model.label().to_string(),
        focused == ConfigField::Model,
    ));
    lines.push(field_row(
        "Offline mode",
        if app.cfg.offline { "on" } else { "off" }.to_string(),
        focused == ConfigField::Offline,
    ));
    // Applies the moment it's toggled — the status bar's mode indicator and
    // the whole keymap switch in real time, before the screen is closed.
    lines.push(field_row(
        "Keybindings",
        app.cfg.keys.label().to_string(),
        focused == ConfigField::Keybindings,
    ));

    // ── Model weights (custom mode only, --debug) ─ shown above Semantic status.
    if app.cfg.debug && app.cfg.model == ModelSel::Custom {
        lines.push(Line::raw(""));
        lines.push(Line::styled(
            "Model weights  (←/→ adjust · Enter reset)",
            heading,
        ));
        let weight_row = |label: &str, val: f64, is_focused: bool| -> Line<'static> {
            let marker = if is_focused { "▸ " } else { "  " };
            let style = if is_focused {
                Style::default().fg(Color::White).bg(Color::Cyan)
            } else {
                Style::default()
            };
            Line::from(vec![
                Span::raw(marker),
                Span::styled(format!("{label:<10}"), style),
                Span::raw("  "),
                Span::styled(format!("×{val:.1}"), style),
            ])
        };
        let w = app.cfg.weights;
        lines.push(weight_row(
            "BM25",
            w.bm25,
            focused == ConfigField::WeightBm25,
        ));
        lines.push(weight_row(
            "e5-small",
            w.small,
            focused == ConfigField::WeightSmall,
        ));
        lines.push(weight_row(
            "e5-large",
            w.large,
            focused == ConfigField::WeightLarge,
        ));

        // Live preview: re-fuse the last query's snapshot with the current
        // weights every frame, so ←/→ shows the re-ranking in real time.
        lines.push(Line::raw(""));
        if app.snap_query.is_empty() || app.snap_semantic.len() < 2 {
            lines.push(Line::styled(
                "  preview: run a search in max/custom mode to see live re-ranking",
                dim,
            ));
        } else {
            lines.push(Line::styled(
                format!("  Preview · top 5 for \"{}\"", app.snap_query),
                dim,
            ));
            let preview = app.custom_preview();
            if let Some(data) = &app.data {
                for (rank, &(doc, score)) in preview.iter().take(5).enumerate() {
                    let q = data
                        .corpus
                        .records
                        .get(doc as usize)
                        .and_then(|r| r.questions.first())
                        .map(String::as_str)
                        .unwrap_or("(no question)");
                    lines.push(Line::raw(format!("  {}. {q}  ({score:.4})", rank + 1)));
                }
            }
        }
    }

    lines.push(Line::raw(""));
    lines.push(Line::styled("Semantic status", heading));
    let sem_status = match &app.sem_state {
        SemState::Off => "not started".to_string(),
        SemState::Init => "loading…".to_string(),
        SemState::Ready => "ready".to_string(),
        SemState::Disabled => "disabled (BM25-only)".to_string(),
        SemState::Failed { invariant } => {
            let err = app.sem_error.clone().unwrap_or_default();
            if *invariant {
                format!("INVARIANT BROKEN: {err}")
            } else {
                format!("unavailable: {err}")
            }
        }
    };
    lines.push(Line::raw(format!("  {sem_status}")));
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        "  Models (/semantic <name> or ←→ to cycle)",
        dim,
    ));
    for (name, desc) in MODEL_DESCRIPTIONS {
        lines.push(Line::from(vec![
            Span::styled(format!("  {name:<7}"), Style::default().fg(Color::Cyan)),
            Span::styled((*desc).to_string(), dim),
        ]));
    }
    if app.cfg.debug {
        lines.push(Line::from(vec![
            Span::styled("  custom ", Style::default().fg(Color::Cyan)),
            Span::styled(
                "like max, but with tunable per-model weights (--debug)".to_string(),
                dim,
            ),
        ]));
    }

    lines.push(Line::raw(""));
    lines.push(Line::styled(
        "Read-only (set at launch via flags/env)",
        heading,
    ));
    lines.push(Line::styled(
        format!("  base URL     {}", app.cfg.base_url),
        dim,
    ));
    lines.push(Line::styled(
        format!("  cache dir    {}", app.cfg.cache_root.display()),
        dim,
    ));
    lines.push(Line::styled(
        format!("  tokenizer    {}", crate::config::TOKENIZER_TAG),
        dim,
    ));
    if !app.warnings.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::styled("Warnings", heading));
        for w in &app.warnings {
            lines.push(Line::styled(
                format!("  ⚠ {w}"),
                Style::default().fg(Color::Yellow),
            ));
        }
    }

    let block = Block::bordered().title(" Config ");
    let inner = block.inner(area);
    let total_rows: u16 = lines
        .iter()
        .map(|l| wrapped_row_count(l, inner.width.max(1)))
        .sum();
    app.config_scroll = app
        .config_scroll
        .min(total_rows.saturating_sub(inner.height));

    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false })
            .scroll((app.config_scroll, 0)),
        area,
    );
}

/// The fixed left of the status bar: the spinner/ready dot plus the semantic
/// state (`semantic: ready (small)` etc.). Everything to the *right* of this
/// scrolls as a marquee (see `render_status`), because it can outgrow a narrow
/// terminal and would otherwise be clipped.
fn status_left_spans(app: &App) -> Vec<Span<'static>> {
    let mut spans: Vec<Span> = Vec::new();

    // Spinner while anything is in flight (§11): phase text for slow steps,
    // whimsical verbs for short waits.
    if let Some((label, started)) = &app.phase {
        spans.push(Span::styled(
            spinner::line(started.elapsed(), Some(label.as_str()), 0),
            Style::default().fg(Color::Cyan),
        ));
    } else if let Some((seq, started)) = &app.pending_sem {
        spans.push(Span::styled(
            spinner::line(started.elapsed(), None, *seq),
            Style::default().fg(Color::Cyan),
        ));
    } else {
        spans.push(Span::styled("● ready", Style::default().fg(Color::Green)));
    }

    spans.push(Span::raw("  ·  "));
    let (sem_text, sem_style) = match &app.sem_state {
        // The worker only starts after data loads, so after a data failure
        // "loading" would spin forever.
        SemState::Off if app.data_error.is_some() => (
            "data: failed to load".to_string(),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
        SemState::Off | SemState::Init => (
            "semantic: loading".to_string(),
            Style::default().fg(Color::Yellow),
        ),
        SemState::Disabled => (
            "semantic: off (BM25-only)".to_string(),
            Style::default().fg(Color::DarkGray),
        ),
        SemState::Ready => (
            format!("semantic: ready ({})", app.cfg.model.label()),
            Style::default().fg(Color::Green),
        ),
        SemState::Failed { invariant } => {
            // Keep the fixed part short: a URL/long detail would defeat the
            // marquee. The full error stays in Detail and /config.
            let text = if *invariant {
                "SEMANTIC INVARIANT BROKEN".to_string()
            } else {
                "semantic: off (error)".to_string()
            };
            (
                text,
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            )
        }
    };
    spans.push(Span::styled(sem_text, sem_style));

    // Vim mode indicator: fixed next to the semantic status (never part of
    // the marquee). NORMAL is deliberately blank, like Vim itself; a pending
    // operator (`d`, `c`, `g`) is echoed showcmd-style.
    if app.cfg.keys == KeyMode::Vim {
        let vim_span = match app.vim_mode {
            VimMode::Insert => Some(Span::styled(
                "-- INSERT --",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )),
            VimMode::Visual => Some(Span::styled(
                "-- VISUAL --",
                Style::default()
                    .fg(Color::Magenta)
                    .add_modifier(Modifier::BOLD),
            )),
            VimMode::Normal => app
                .vim_pending
                .map(|op| Span::styled(op.to_string(), Style::default().fg(Color::DarkGray))),
        };
        if let Some(span) = vim_span {
            spans.push(Span::raw("  ·  "));
            spans.push(span);
        }
    }
    spans
}

/// The scrolling right of the status bar: an optional warning/error followed
/// by the keyboard-shortcut hint. URLs are stripped here (but not in Detail or
/// `/config`) so a fetch error can't blow the status bar out to an unreadable
/// length. Returns the text plus the style to render it in.
fn status_tail(app: &App) -> (String, Style) {
    let mut parts: Vec<String> = Vec::new();
    let mut warn = false;
    if let Some(err) = &app.command_error {
        parts.push(format!("⚠ {}", strip_urls(err)));
        warn = true;
    } else if let Some(w) = app.warnings.first() {
        parts.push(format!("⚠ {}", strip_urls(w)));
        warn = true;
    }
    let hint = if app.cfg.keys == KeyMode::Vim {
        match app.vim_mode {
            VimMode::Insert => {
                "Enter search · Esc normal mode · Tab related/media · /help · Ctrl-C quit"
            }
            VimMode::Normal => {
                "i insert · j/k move · Shift-HJKL panes · dd clear · gg/G · Ctrl-d/u scroll · Tab related/media · /help"
            }
            VimMode::Visual => {
                "h/l/w/b extend · o swap ends · d/x delete · y yank · c change · Esc cancel"
            }
        }
    } else {
        "Enter search · ↑↓ select · Tab related/media · PgUp/PgDn scroll · /help · Ctrl-C quit"
    };
    parts.push(hint.to_string());
    let style = if warn {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    (parts.join("  ·  "), style)
}

/// Render the status bar: fixed left, then the marqueed tail sized to whatever
/// width remains. If the tail already fits, it's shown static (no scrolling).
fn render_status(frame: &mut Frame, app: &App, area: Rect) {
    let mut spans = status_left_spans(app);
    let left_w: usize = spans.iter().map(|s| s.content.width()).sum();

    let sep = "  ·  ";
    let (tail, tail_style) = status_tail(app);
    let window = (area.width as usize).saturating_sub(left_w + sep.width());
    if window > 0 && !tail.is_empty() {
        let offset = (app.app_start.elapsed().as_millis() / MARQUEE_STEP_MS) as usize;
        spans.push(Span::raw(sep));
        spans.push(Span::styled(marquee(&tail, window, offset), tail_style));
    }

    frame.render_widget(Line::from(spans), area);
}

/// Replace any `http://…`/`https://…` token (up to the next whitespace or a
/// closing `)"'`) with `…`, so fetch-error messages stay short in the status
/// bar without losing the surrounding context.
fn strip_urls(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find("http") {
        let after = &rest[pos..];
        if after.starts_with("http://") || after.starts_with("https://") {
            out.push_str(&rest[..pos]);
            out.push('…');
            let end = after
                .find(|c: char| c.is_whitespace() || matches!(c, ')' | '"' | '\''))
                .unwrap_or(after.len());
            rest = &after[end..];
        } else {
            // "http" not part of a URL scheme — keep it and move past it.
            out.push_str(&rest[..pos + 4]);
            rest = &rest[pos + 4..];
        }
    }
    out.push_str(rest);
    out
}

/// A one-line horizontal marquee. If `text` fits in `window` columns it's
/// returned unchanged; otherwise it's looped (with `MARQUEE_GAP`) and a
/// `window`-wide slice starting `offset` characters in is returned, so callers
/// ticking `offset` over time get a scrolling "LED sign". Width-aware for CJK.
fn marquee(text: &str, window: usize, offset: usize) -> String {
    use unicode_width::UnicodeWidthChar;
    if window == 0 {
        return String::new();
    }
    if text.width() <= window {
        return text.to_string();
    }
    let full: Vec<char> = format!("{text}{MARQUEE_GAP}").chars().collect();
    let n = full.len();
    let start = offset % n;
    let mut out = String::new();
    let mut w = 0usize;
    let mut i = 0usize;
    // One revolution of `full` is wider than `window`, so `w` reaches `window`
    // before `i` wraps — the `i < n` bound just guarantees termination.
    while w < window && i < n {
        let ch = full[(start + i) % n];
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw > window {
            break;
        }
        out.push(ch);
        w += cw;
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pieces(answer: &str) -> Vec<AnswerPiece> {
        answer_pieces(answer, &image_refs(answer))
    }

    fn text(s: &str) -> AnswerPiece {
        AnswerPiece::Text(s.to_string())
    }

    #[test]
    fn answer_pieces_without_images_match_str_lines() {
        for a in ["", "a", "a\nb", "a\n\nb\n", "a\r\nb\r\n", "\n"] {
            let want: Vec<AnswerPiece> = a.lines().map(text).collect();
            assert_eq!(pieces(a), want, "answer {a:?}");
        }
    }

    #[test]
    fn answer_pieces_split_inline_images_out_of_their_line() {
        assert_eq!(
            pieces("intro\nsee: ![a](qa_images/a.jpg) done\n\nend"),
            vec![
                text("intro"),
                text("see: "),
                AnswerPiece::Image(0),
                text(" done"),
                text(""),
                text("end"),
            ]
        );
        // image alone on its line: no blank fragments around it
        assert_eq!(
            pieces("![a](qa_images/a.jpg)\n![b](qa_images/b.jpg)"),
            vec![AnswerPiece::Image(0), AnswerPiece::Image(1)]
        );
    }

    #[test]
    fn answer_pieces_render_a_multiline_video_element_as_one_row() {
        let a = "before\n<video controls title=\"振り子\">\n<source src=\"qa_images/v.mp4\">\n</video>\nafter";
        assert_eq!(
            pieces(a),
            vec![text("before"), AnswerPiece::Image(0), text("after")]
        );
        assert!(image_refs(a)[0].is_video());
    }

    #[test]
    fn answer_pieces_respect_multiline_code_fences() {
        // Regression: the Detail pane used to parse images line by line, so an
        // image inside a ``` fence got a selectable row (and shifted every
        // later row's index away from what Enter actually opened).
        let a = "```\n![no](qa_images/no.jpg)\n```\n![yes](qa_images/yes.jpg)";
        let p = pieces(a);
        assert_eq!(
            p.iter()
                .filter(|x| matches!(x, AnswerPiece::Image(_)))
                .count(),
            1
        );
        assert_eq!(p.last(), Some(&AnswerPiece::Image(0)));
        assert_eq!(image_refs(a)[0].src, "qa_images/yes.jpg");
    }

    fn test_app(vim: bool) -> App {
        let cfg = Config::resolve(
            Some("http://localhost/".to_string()),
            Some(std::path::PathBuf::from("/tmp/physq-test-cache")),
            ModelSel::Off,
            true,
            false,
            vim,
            None,
        )
        .unwrap();
        App::new(cfg)
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn type_str(app: &mut App, s: &str) {
        for c in s.chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
    }

    /// `app` with one loaded record (selected) that has a Related entry and
    /// two images.
    fn app_with_related_and_images(vim: bool) -> App {
        struct NoTok;
        impl crate::query::QueryTokenizer for NoTok {
            fn morphemes(&self, _: &str) -> Vec<String> {
                Vec::new()
            }
            fn tag(&self) -> &'static str {
                "none"
            }
        }
        let records: Vec<crate::model::Record> = serde_json::from_str(
            r#"[{"id":"a","questions":["q"],"related":["b"],
                 "answer":"![1](qa_images/1.jpg)\n<img src=\"qa_images/2.jpg\">"},
                {"id":"b","questions":["r"]}]"#,
        )
        .unwrap();
        let corpus = std::sync::Arc::new(crate::model::Corpus::new(records));
        let index = std::sync::Arc::new(crate::bm25::Bm25Index::build(&corpus, "t", "h"));
        let mut app = test_app(vim);
        app.data = Some(Engine {
            corpus,
            index,
            tokenizer: std::sync::Arc::new(NoTok),
            warnings: Vec::new(),
        });
        app.results = vec![(0, 1.0)];
        app.selected = Some(0);
        app
    }

    #[test]
    fn tab_cycles_results_related_image_results() {
        // Regression: Tab inside the Related list jumped straight back to
        // Results, so the Image list was unreachable whenever a record had
        // Related entries too.
        for vim in [false, true] {
            let mut app = app_with_related_and_images(vim);
            if vim {
                app.handle_key(key(KeyCode::Esc)); // INSERT → NORMAL
            }
            assert_eq!(app.pane_focus, PaneFocus::Results);
            app.handle_key(key(KeyCode::Tab));
            assert_eq!(app.pane_focus, PaneFocus::Related, "vim={vim}");
            app.handle_key(key(KeyCode::Tab));
            assert_eq!(app.pane_focus, PaneFocus::Image, "vim={vim}");
            assert_eq!(app.image_selected, Some(0));
            app.handle_key(key(KeyCode::Down));
            assert_eq!(app.image_selected, Some(1));
            app.handle_key(key(KeyCode::Tab));
            assert_eq!(app.pane_focus, PaneFocus::Results, "vim={vim}");
        }
    }

    #[test]
    fn esc_leaves_the_related_list() {
        let mut app = app_with_related_and_images(false);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.pane_focus, PaneFocus::Related);
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.pane_focus, PaneFocus::Results);
        assert_eq!(app.related_selected, None);
    }

    #[test]
    fn esc_clears_the_query_but_never_quits() {
        let mut app = test_app(false);
        type_str(&mut app, "abc");
        assert_eq!(app.input, "abc");
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.input, "");
        assert!(!app.should_quit);
        // The old behavior quit on Esc with an empty input; it must not.
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.should_quit);
    }

    #[test]
    fn ctrl_c_still_quits() {
        let mut app = test_app(false);
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.should_quit);
    }

    #[test]
    fn ctrl_l_forces_a_repaint_without_typing() {
        let mut app = test_app(false);
        app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL));
        assert!(app.force_redraw);
        assert_eq!(app.input, "");
        // Also consumed (not typed) with an overlay open and under Vim.
        let mut app = test_app(true);
        app.overlay = Overlay::Help;
        app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL));
        assert!(app.force_redraw);
        assert_eq!(app.overlay, Overlay::Help);
    }

    #[test]
    fn ime_committed_text_forces_a_repaint_ascii_does_not() {
        let mut app = test_app(false);
        type_str(&mut app, "abc");
        assert!(!app.force_redraw);
        type_str(&mut app, "電");
        assert!(app.force_redraw);
        assert_eq!(app.input, "abc電");
    }

    #[test]
    fn redraw_command_forces_a_repaint() {
        let mut app = test_app(false);
        type_str(&mut app, "/redraw");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.force_redraw);
        assert_eq!(app.input, "");
        assert_eq!(app.command_error, None);
    }

    #[test]
    fn vim_starts_in_insert_and_esc_goes_to_normal_without_clearing() {
        let mut app = test_app(true);
        assert_eq!(app.vim_mode, VimMode::Insert);
        type_str(&mut app, "abc");
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.vim_mode, VimMode::Normal);
        assert_eq!(app.input, "abc");
        assert!(!app.should_quit);
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.should_quit);
    }

    #[test]
    fn vim_dd_clears_the_query() {
        let mut app = test_app(true);
        type_str(&mut app, "電磁誘導");
        app.handle_key(key(KeyCode::Esc));
        app.handle_key(key(KeyCode::Char('d')));
        assert_eq!(app.vim_pending, Some('d'));
        app.handle_key(key(KeyCode::Char('d')));
        assert_eq!(app.input, "");
        assert_eq!(app.vim_register, "電磁誘導");
        assert_eq!(app.cursor, 0);
    }

    #[test]
    fn vim_normal_mode_does_not_type_and_i_reenters_insert() {
        let mut app = test_app(true);
        type_str(&mut app, "ab");
        app.handle_key(key(KeyCode::Esc));
        type_str(&mut app, "z"); // unmapped in NORMAL — must not insert
        assert_eq!(app.input, "ab");
        app.handle_key(key(KeyCode::Char('i')));
        assert_eq!(app.vim_mode, VimMode::Insert);
        type_str(&mut app, "z");
        assert_eq!(app.input, "abz");
    }

    #[test]
    fn vim_line_motions_move_the_cursor() {
        let mut app = test_app(true);
        type_str(&mut app, "abc def");
        app.handle_key(key(KeyCode::Esc));
        app.handle_key(key(KeyCode::Char('0')));
        assert_eq!(app.cursor, 0);
        app.handle_key(key(KeyCode::Char('w')));
        assert_eq!(app.cursor, 4);
        app.handle_key(key(KeyCode::Char('b')));
        assert_eq!(app.cursor, 0);
        app.handle_key(key(KeyCode::Char('$')));
        assert_eq!(app.cursor, 7);
        app.handle_key(key(KeyCode::Char('h')));
        assert_eq!(app.cursor, 6);
        app.handle_key(key(KeyCode::Char('l')));
        assert_eq!(app.cursor, 7);
    }

    #[test]
    fn vim_dw_deletes_a_word() {
        let mut app = test_app(true);
        type_str(&mut app, "abc def");
        app.handle_key(key(KeyCode::Esc));
        app.handle_key(key(KeyCode::Char('0')));
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('w')));
        assert_eq!(app.input, "def");
        assert_eq!(app.vim_register, "abc ");
    }

    #[test]
    fn vim_change_operator_enters_insert() {
        let mut app = test_app(true);
        type_str(&mut app, "abc");
        app.handle_key(key(KeyCode::Esc));
        app.handle_key(key(KeyCode::Char('c')));
        app.handle_key(key(KeyCode::Char('c')));
        assert_eq!(app.input, "");
        assert_eq!(app.vim_mode, VimMode::Insert);
    }

    #[test]
    fn vim_visual_select_delete_and_paste_round_trip() {
        let mut app = test_app(true);
        type_str(&mut app, "abc def");
        app.handle_key(key(KeyCode::Esc));
        app.handle_key(key(KeyCode::Char('0')));
        app.handle_key(key(KeyCode::Char('v')));
        assert_eq!(app.vim_mode, VimMode::Visual);
        app.handle_key(key(KeyCode::Char('l')));
        app.handle_key(key(KeyCode::Char('l')));
        assert_eq!(app.visual_range(), (0, 3));
        app.handle_key(key(KeyCode::Char('d')));
        assert_eq!(app.input, " def");
        assert_eq!(app.vim_register, "abc");
        assert_eq!(app.vim_mode, VimMode::Normal);
        app.handle_key(key(KeyCode::Char('P')));
        assert_eq!(app.input, "abc def");
    }

    #[test]
    fn vim_shift_home_row_switches_pane_focus() {
        let mut app = test_app(true);
        app.handle_key(key(KeyCode::Esc));
        assert!(app.vim_focus == FocusPane::Input);
        app.handle_key(key(KeyCode::Char('L')));
        assert!(app.vim_focus == FocusPane::Detail);
        app.handle_key(key(KeyCode::Char('H')));
        assert!(app.vim_focus == FocusPane::Results);
        app.handle_key(key(KeyCode::Char('K')));
        assert!(app.vim_focus == FocusPane::Input);
        // Focus keys never leak into the query.
        assert_eq!(app.input, "");
    }

    #[test]
    fn vim_shift_j_cycles_through_all_panes() {
        let mut app = test_app(true);
        app.handle_key(key(KeyCode::Esc));
        assert!(app.vim_focus == FocusPane::Input);
        // J is never a dead key: it cycles Input → Results → Detail → Input.
        app.handle_key(key(KeyCode::Char('J')));
        assert!(app.vim_focus == FocusPane::Results);
        app.handle_key(key(KeyCode::Char('J')));
        assert!(app.vim_focus == FocusPane::Detail);
        app.handle_key(key(KeyCode::Char('J')));
        assert!(app.vim_focus == FocusPane::Input);
        assert_eq!(app.input, "");
    }

    #[test]
    fn vim_vertical_nav_respects_input_pane_focus() {
        let mut app = test_app(true);
        // Fabricate a result list; vertical nav never touches the corpus.
        app.results = vec![(0, 2.0), (1, 1.0), (2, 0.5)];
        app.selected = Some(0);
        app.handle_key(key(KeyCode::Esc));
        assert!(app.vim_focus == FocusPane::Input);
        // With the input focused, j/k/↓/gg/G/Ctrl-d must NOT reach over and
        // move or scroll Results (the reported bug).
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.selected, Some(0));
        app.handle_key(key(KeyCode::Char('G')));
        assert_eq!(app.selected, Some(0));
        app.results_scroll = 1;
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert_eq!(app.results_scroll, 1);
        // Focus Results: the same keys work again.
        app.handle_key(key(KeyCode::Char('H')));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected, Some(1));
        app.handle_key(key(KeyCode::Char('G')));
        assert_eq!(app.selected, Some(2));
        // Ctrl-P/N stay explicit selection keys regardless of pane focus.
        app.handle_key(key(KeyCode::Char('K')));
        app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert_eq!(app.selected, Some(1));
    }

    #[test]
    fn help_scrolls_with_keys_and_wheel_and_closes_on_other_keys() {
        let mut app = test_app(false);
        app.overlay = Overlay::Help;
        // j / ↓ / PgDn scroll without closing, under either keybinding scheme.
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.help_scroll, 2);
        app.handle_key(key(KeyCode::PageDown));
        assert_eq!(app.help_scroll, 2 + DETAIL_SCROLL_STEP);
        app.handle_key(key(KeyCode::Char('k')));
        app.handle_key(key(KeyCode::PageUp));
        assert_eq!(app.help_scroll, 1);
        assert_eq!(app.overlay, Overlay::Help);
        // The mouse wheel scrolls it too.
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.help_scroll, 1 + MOUSE_SCROLL_STEP);
        assert_eq!(app.overlay, Overlay::Help);
        // Any non-scroll key still closes it and re-dispatches (types).
        app.handle_key(key(KeyCode::Char('x')));
        assert_eq!(app.overlay, Overlay::None);
        assert_eq!(app.input, "x");
    }

    #[test]
    fn help_esc_closes_without_side_effects() {
        let mut app = test_app(false);
        type_str(&mut app, "abc");
        app.overlay = Overlay::Help;
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.overlay, Overlay::None);
        // Esc only closed the overlay; it did not also clear the query.
        assert_eq!(app.input, "abc");
    }

    #[test]
    fn vim_click_on_input_focuses_it_and_places_the_cursor() {
        let mut app = test_app(true);
        type_str(&mut app, "abc def");
        app.handle_key(key(KeyCode::Esc));
        app.input_area = Rect::new(0, 0, 50, 3);
        app.handle_key(key(KeyCode::Char('L')));
        assert!(app.vim_focus == FocusPane::Detail);
        // Text starts after the border (1 col) + "» " prompt (2 cols) = col 3;
        // clicking col 7 lands on char offset 4 ("d" of "def").
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 7,
            row: 1,
            modifiers: KeyModifiers::NONE,
        });
        assert!(app.vim_focus == FocusPane::Input);
        assert_eq!(app.cursor, 4);
    }

    #[test]
    fn input_hscroll_keeps_the_cursor_visible() {
        // fits: no scroll
        assert_eq!(input_hscroll("abc", 3, 0, 10), 0);
        // cursor at the end of a long ASCII line: last `width` cells shown
        assert_eq!(input_hscroll("abcdefghij", 10, 0, 5), 6);
        // moving back left inside the view keeps the scroll
        assert_eq!(input_hscroll("abcdefghij", 8, 6, 5), 6);
        // moving left past the view scrolls back
        assert_eq!(input_hscroll("abcdefghij", 2, 6, 5), 2);
        // text shrank (e.g. cleared): scroll resets
        assert_eq!(input_hscroll("", 0, 6, 5), 0);
        // CJK: scroll snaps to a char boundary (even column)
        let s = "電磁誘導の法則";
        let x = s.width() as u16; // 14, cursor at end
        let h = input_hscroll(s, x, 0, 5);
        assert_eq!(h % 2, 0);
        assert!(x >= h && x < h + 5);
    }

    #[test]
    fn long_query_cursor_stays_inside_the_input_box() {
        use ratatui::backend::TestBackend;
        let mut app = test_app(false);
        type_str(&mut app, &"あ".repeat(60)); // 120 columns
        let mut term = ratatui::Terminal::new(TestBackend::new(40, 12)).unwrap();
        term.draw(|f| draw(f, &mut app)).unwrap();
        let pos = term.get_cursor_position().unwrap();
        assert!(pos.x < 40 - 1, "cursor x {} escaped the box", pos.x);
        assert_eq!(pos.y, 1);
        // a click at the left edge of the text lands on the first visible char
        let first_visible = (app.input_hscroll / 2) as usize;
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 1 + INPUT_PROMPT.width() as u16,
            row: 1,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.cursor, first_visible);
    }

    #[test]
    fn colon_input_is_a_command_line_not_a_search() {
        let mut app = app_with_related_and_images(true);
        app.handle_key(key(KeyCode::Esc));
        app.handle_key(key(KeyCode::Char(':')));
        type_str(&mut app, "conf");
        assert!(app.is_command_input());
        assert!(app.results.is_empty());
    }

    #[test]
    fn paste_turns_line_breaks_into_spaces_and_closes_overlays() {
        let mut app = test_app(false);
        app.overlay = Overlay::Help;
        app.paste("電磁\r\n誘導\tです\u{7}");
        assert_eq!(app.input, "電磁  誘導 です");
        assert_eq!(app.cursor, app.input.chars().count());
        assert_eq!(app.overlay, Overlay::None);
    }

    #[test]
    fn config_cursor_is_clamped_when_weight_rows_disappear() {
        let mut app = test_app(false);
        app.cfg.debug = true;
        app.cfg.model = ModelSel::Custom;
        app.config_cursor = app.config_fields().len() - 1; // a weight row
        app.reload_semantic(ModelSel::Off);
        assert!(app.config_cursor < app.config_fields().len());
    }

    #[test]
    fn data_failure_does_not_claim_semantic_is_loading() {
        let mut app = test_app(false);
        app.handle_msg(AppMsg::Data(Box::new(Err("boom".into()))));
        let text: String = status_left_spans(&app)
            .iter()
            .map(|s| s.content.to_string())
            .collect();
        assert!(!text.contains("loading"), "{text}");
    }

    #[test]
    fn char_at_column_is_cjk_width_aware() {
        assert_eq!(char_at_column("abc", 0), 0);
        assert_eq!(char_at_column("abc", 2), 2);
        assert_eq!(char_at_column("abc", 99), 3); // past the end → after last char
        // Double-width chars: either cell of 磁 (cols 2–3) selects char 1.
        assert_eq!(char_at_column("電磁誘導", 0), 0);
        assert_eq!(char_at_column("電磁誘導", 1), 0);
        assert_eq!(char_at_column("電磁誘導", 2), 1);
        assert_eq!(char_at_column("電磁誘導", 3), 1);
        assert_eq!(char_at_column("電磁誘導", 8), 4);
        assert_eq!(char_at_column("", 0), 0);
    }

    #[test]
    fn vim_insert_mode_types_capital_hjkl_normally() {
        let mut app = test_app(true);
        type_str(&mut app, "HJKL");
        assert_eq!(app.input, "HJKL");
        assert!(app.vim_focus == FocusPane::Input);
    }

    #[test]
    fn vim_colon_opens_a_command_line() {
        let mut app = test_app(true);
        app.handle_key(key(KeyCode::Esc));
        app.handle_key(key(KeyCode::Char(':')));
        assert_eq!(app.input, ":");
        assert_eq!(app.cursor, 1);
        assert_eq!(app.vim_mode, VimMode::Insert);
        type_str(&mut app, "q");
        assert_eq!(app.input, ":q");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.should_quit); // :q → exit
    }

    #[test]
    fn vim_slash_starts_a_fresh_search() {
        let mut app = test_app(true);
        type_str(&mut app, "old query");
        app.handle_key(key(KeyCode::Esc));
        app.handle_key(key(KeyCode::Char('/')));
        assert_eq!(app.input, "");
        assert_eq!(app.vim_mode, VimMode::Insert);
    }

    #[test]
    fn config_keybindings_field_toggles_in_real_time() {
        let mut app = test_app(false);
        app.overlay = Overlay::Config;
        // Move the cursor to the Keybindings row (Model, Offline, Keybindings).
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.cfg.keys, KeyMode::Vim);
        assert_eq!(app.vim_mode, VimMode::Insert); // visible immediately
        // Vim-style keys drive the same screen: `l` toggles it back.
        app.handle_key(key(KeyCode::Char('l')));
        assert_eq!(app.cfg.keys, KeyMode::Normal);
        assert_eq!(app.overlay, Overlay::Config); // still open
    }

    #[test]
    fn config_screen_accepts_vim_style_navigation() {
        let mut app = test_app(false);
        app.overlay = Overlay::Config;
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.config_cursor, 1);
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.config_cursor, 0);
        assert_eq!(app.overlay, Overlay::Config);
    }

    #[test]
    fn slash_vim_command_toggles_keybindings() {
        let mut app = test_app(false);
        type_str(&mut app, "/vim");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.cfg.keys, KeyMode::Vim);
        assert_eq!(app.input, "");
    }

    #[test]
    fn wrapped_row_count_fits_on_one_row_when_short() {
        let line = Line::raw("hello");
        assert_eq!(wrapped_row_count(&line, 20), 1);
    }

    #[test]
    fn wrapped_row_count_wraps_ascii_text() {
        let line = Line::raw("a b c d e f g h i j k l m n o p");
        assert!(wrapped_row_count(&line, 5) > 1);
    }

    #[test]
    fn wrapped_row_count_wraps_cjk_text_without_spaces() {
        // Japanese has no spaces; a naive ASCII word-wrapper would treat this
        // as one unbreakable "word" and never wrap it. ratatui's own wrap
        // must still break it across rows at a narrow width.
        let line = Line::raw("電磁誘導と静電気力についての詳しい説明をここに書きます");
        assert!(wrapped_row_count(&line, 10) > 1);
    }

    #[test]
    fn wrapped_row_count_never_reports_zero() {
        let line = Line::raw("");
        assert_eq!(wrapped_row_count(&line, 10), 1);
        assert_eq!(wrapped_row_count(&line, 0), 1);
    }

    #[test]
    fn strip_urls_replaces_url_tokens_but_keeps_context() {
        assert_eq!(
            strip_urls(
                "offline? (error sending request for url (https://raw.githubusercontent.com/legrs/physics_notes/x/version.json): connection refused); using cached data"
            ),
            "offline? (error sending request for url (…): connection refused); using cached data"
        );
        assert_eq!(
            strip_urls("plain http status text"),
            "plain http status text"
        );
        assert_eq!(strip_urls("see http://a.b/c now"), "see … now");
        assert_eq!(strip_urls("no urls here"), "no urls here");
    }

    #[test]
    fn marquee_returns_text_unchanged_when_it_fits() {
        assert_eq!(marquee("short", 20, 0), "short");
        assert_eq!(marquee("short", 20, 999), "short");
    }

    #[test]
    fn marquee_scrolls_and_wraps_when_too_long() {
        let text = "abcdefghij"; // width 10
        let w = 4;
        let a = marquee(text, w, 0);
        assert_eq!(a.width(), w);
        assert_eq!(a, "abcd");
        // Advancing the offset scrolls the window forward.
        assert_eq!(marquee(text, w, 1), "bcde");
        // Offset past the looped length wraps around without panicking.
        let wrapped = marquee(text, w, text.chars().count() + MARQUEE_GAP.chars().count());
        assert_eq!(wrapped, "abcd");
    }

    #[test]
    fn marquee_zero_window_is_empty() {
        assert_eq!(marquee("anything", 0, 0), "");
    }

    #[test]
    fn bump_weight_steps_and_clamps() {
        let mut w = 2.0;
        bump_weight(&mut w, 1.0);
        assert!((w - 2.1).abs() < 1e-9);
        bump_weight(&mut w, -1.0);
        assert!((w - 2.0).abs() < 1e-9);
        // Clamp at the bounds; no float drift below MIN or above MAX.
        w = CustomWeights::MIN;
        bump_weight(&mut w, -1.0);
        assert_eq!(w, CustomWeights::MIN);
        w = CustomWeights::MAX;
        bump_weight(&mut w, 1.0);
        assert_eq!(w, CustomWeights::MAX);
    }
}
